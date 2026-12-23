//! Warning synthesis for `tachi status` / `tachi_memory action=alerts`: fold the
//! per-DB health, daemon state, and provider-key snapshot into the operator
//! warning lines, plus the small DbStatus predicates they key off. Extracted
//! from `status_ops::mod` (no behavior change); shared types come via the parent.

use super::{
    collect_snapshot, status_health, truncate, DaemonStatus, DbStatus, StatusSnapshot,
    EXPECTED_EMBEDDING_DIM,
};
use crate::foundry_runtime_ops::STUCK_THRESHOLD_SECS;
use serde_json::json;

/// Operator alerts and the score from the snapshot that produced them.
pub(crate) async fn collect_alert_health(server: &crate::MemoryServer) -> super::AgentHealthDigest {
    let global_db = server.global_db_path_buf();
    let project_db = server.project_db_path_buf();
    // #1096 leaf-2a: resolve the server-bound home BEFORE the blocking
    // closure so it reads the accessor (cheap, sync) instead of re-deriving
    // from env inside the spawned blocking task.
    let app_home = server.tachi_home_dir();
    let llm = server.llm.clone();
    tokio::task::spawn_blocking(move || {
        let snapshot = collect_snapshot(&app_home, &global_db, project_db.as_deref(), Some(&llm));
        let daemon_state = match &snapshot.daemon {
            DaemonStatus::Running { .. } => json!({ "running": true }),
            DaemonStatus::Foreign { reason, .. } => {
                json!({ "running": false, "foreign": true, "reason": reason })
            }
            DaemonStatus::StalePid { .. } => json!({ "running": false, "stale": true }),
            DaemonStatus::Unavailable { reason, .. } => json!({
                "running": null,
                "unavailable": true,
                "reason": reason,
            }),
            DaemonStatus::None => json!({ "running": false }),
        };
        let mut warnings = build_status_warnings(&snapshot, &daemon_state);
        push_unregistered_project_db_warning(&mut warnings, &app_home);
        super::AgentHealthDigest {
            health_score: snapshot.health_score,
            warnings,
        }
    })
    .await
    .unwrap_or_default()
}

/// #1040 tripwire: append an informational warning line if `<app_home>/projects/`
/// contains project directories with a `memory.db` the manifest never
/// registered. Read-only, does NOT touch the health score — `push_deduction`
/// / `calculate_health_deductions` (`status_health/scoring.rs`) never read
/// warning lines; the score is computed independently from `DbStatus`,
/// daemon, distill-marker, and API-key inputs, so this stays purely
/// advisory.
pub(crate) fn push_unregistered_project_db_warning(
    warnings: &mut Vec<String>,
    app_home: &std::path::Path,
) {
    let manifest = crate::manifest::Manifest::load_or_empty(&app_home.join("manifest.json"));
    let count = count_unregistered_project_dbs(&app_home.join("projects"), &manifest);
    if count > 0 {
        warnings.push(format!("unregistered project DBs: {count} (see #1040)"));
    }
}

/// How many `<projects_dir>/<name>/memory.db` files exist on disk but have no
/// matching entry (by canonicalized path) in `manifest`. A project directory
/// is expected to be registered via `tachi manifest refresh` / the
/// create-on-first-use bootstrap path; one that exists on disk but never made
/// it into the manifest is a silent split from the single source of truth the
/// rest of `status`/`doctor` assumes (#1040). A directory with no `memory.db`
/// yet (freshly `mkdir`'d, nothing written) is not counted — there is nothing
/// to register yet.
pub(crate) fn count_unregistered_project_dbs(
    projects_dir: &std::path::Path,
    manifest: &crate::manifest::Manifest,
) -> usize {
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return 0;
    };
    let registered: std::collections::HashSet<std::path::PathBuf> = manifest
        .dbs
        .iter()
        .map(|db| crate::manifest::canonicalize_db_path(std::path::Path::new(&db.path)))
        .collect();
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| {
            [
                memcore::MEMORY_DB_FILENAME,
                memcore::LEGACY_MEMORY_DB_FILENAME,
            ]
            .into_iter()
            .map(|name| entry.path().join(name))
            .any(|db_path| {
                db_path.is_file()
                    && !registered.contains(&crate::manifest::canonicalize_db_path(&db_path))
            })
        })
        .count()
}

pub(crate) fn build_status_warnings(
    snapshot: &StatusSnapshot,
    daemon_state: &serde_json::Value,
) -> Vec<String> {
    let total_dbs = snapshot.dbs.len();
    let total_failed: usize = snapshot.dbs.iter().map(|d| d.failed).sum();
    let total_stuck: usize = snapshot.dbs.iter().map(|d| d.stuck_in_progress).sum();
    let low_coverage_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| low_vector_coverage(d))
        .map(|d| d.label.as_str())
        .collect();
    let low_coverage_count = low_coverage_dbs.len();
    let vector_dimension_mismatch_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| vector_dimension_mismatch(d))
        .map(|d| d.label.as_str())
        .collect();
    let vector_dimension_mismatch_count = vector_dimension_mismatch_dbs.len();
    let vector_orphan_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| has_vector_orphans(d))
        .map(|d| d.label.as_str())
        .collect();
    let vector_orphan_count: usize = snapshot.dbs.iter().map(|d| d.vector_orphans).sum();
    let enrichment_failed_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| has_enrichment_failures(d))
        .map(|d| d.label.as_str())
        .collect();
    let enrichment_failed_count: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.enrichment_failed_recent)
        .sum();
    let auth_failure_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| {
            d.latest_failed_job
                .as_ref()
                .and_then(|job| job.inferred_invalid_provider.as_ref())
                .is_some()
        })
        .map(|d| d.label.as_str())
        .collect();
    let auth_failures = auth_failure_dbs.len();

    let mut warnings: Vec<String> = Vec::new();
    if daemon_state["foreign"].as_bool().unwrap_or(false) {
        let reason = daemon_state["reason"].as_str().unwrap_or("scope mismatch");
        warnings.push(format!(
            "foreign daemon detected ({reason}); Tachi background tasks for this DB are paused"
        ));
    } else if daemon_state["running"].as_bool().is_none() {
        let reason = daemon_state["reason"]
            .as_str()
            .unwrap_or("liveness unknown");
        warnings.push(format!(
            "daemon status unavailable ({reason}); background task activity cannot be confirmed"
        ));
    } else if daemon_state["running"].as_bool() == Some(false) {
        warnings.push(
            "daemon not running — background tasks (enrichment, distill, GC) are paused"
                .to_string(),
        );
    }
    warnings.extend(snapshot.project_warnings.iter().cloned());
    for issue in &snapshot.plan_c_split_brain {
        warnings.push(issue.warning_message());
    }
    for issue in &snapshot.plan_c_alias_integrity {
        warnings.push(issue.warning_message());
    }
    if low_coverage_count > 0 {
        let mut details = snapshot
            .dbs
            .iter()
            .filter(|d| low_vector_coverage(d))
            .take(4)
            .map(|d| {
                format!(
                    "{} missing={} action={}",
                    d.label,
                    d.vector_missing,
                    status_health::format_backfill_command(d)
                )
            })
            .collect::<Vec<_>>();
        if low_coverage_count > details.len() {
            details.push(format!(
                "{} more db(s)",
                low_coverage_count.saturating_sub(details.len())
            ));
        }
        warnings.push(truncate(
            &format!(
                "WARNING: vector backfill needed below 99% coverage: {}",
                details.join("; ")
            ),
            240,
        ));
    }
    if vector_dimension_mismatch_count > 0 {
        warnings.push(format!(
            "{vector_dimension_mismatch_count} db(s) have vector dimension metadata that differs from expected {EXPECTED_EMBEDDING_DIM}: {}",
            vector_dimension_mismatch_dbs.join(", ")
        ));
    }
    if vector_orphan_count > 0 {
        warnings.push(format!(
            "{vector_orphan_count} orphan vector row(s) found in {}",
            vector_orphan_dbs.join(", ")
        ));
    }
    if enrichment_failed_count > 0 {
        warnings.push(format!(
            "{enrichment_failed_count} memory enrichment failure(s) remain in {}",
            enrichment_failed_dbs.join(", ")
        ));
    }
    let recall_cache_rows: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.namespace.recall_cache_rows)
        .sum();
    if recall_cache_rows > 0 {
        let affected: Vec<&str> = snapshot
            .dbs
            .iter()
            .filter(|d| d.namespace.recall_cache_rows > 0)
            .map(|d| d.label.as_str())
            .collect();
        warnings.push(format!(
            "{recall_cache_rows} recall-cache row(s) remain in durable memories across: {}",
            affected.join(", ")
        ));
    }
    let wiki_non_source_rows: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.namespace.wiki_non_source_rows)
        .sum();
    if wiki_non_source_rows > 0 {
        let affected: Vec<&str> = snapshot
            .dbs
            .iter()
            .filter(|d| d.namespace.wiki_non_source_rows > 0)
            .map(|d| d.label.as_str())
            .collect();
        warnings.push(format!(
            "{wiki_non_source_rows} untagged wiki row(s) (no domain, non-wiki source) in: {}",
            affected.join(", ")
        ));
    }
    let graph_orphan_edges: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.namespace.graph_orphan_edges)
        .sum();
    if graph_orphan_edges > 0 {
        let affected: Vec<&str> = snapshot
            .dbs
            .iter()
            .filter(|d| d.namespace.graph_orphan_edges > 0)
            .map(|d| d.label.as_str())
            .collect();
        warnings.push(format!(
            "{graph_orphan_edges} memory graph orphan edge(s) found in: {}",
            affected.join(", ")
        ));
    }
    // derived_items is populated by consolidation/distill, which most DBs never
    // run — so empty is normal for small/inactive DBs and flagging all of them
    // is pure noise. Only warn for substantial DBs where empty derivation is
    // genuinely surprising and worth investigating.
    const DERIVED_ITEMS_EXPECTED_MIN_ROWS: usize = 1000;
    let derived_empty_dbs: Vec<&str> = snapshot
        .dbs
        .iter()
        .filter(|d| {
            d.memory_total >= DERIVED_ITEMS_EXPECTED_MIN_ROWS && d.namespace.derived_items == 0
        })
        .map(|d| d.label.as_str())
        .collect();
    if !derived_empty_dbs.is_empty() {
        warnings.push(format!(
            "derived_items is empty in {} large active db(s) (>={DERIVED_ITEMS_EXPECTED_MIN_ROWS} rows): {}",
            derived_empty_dbs.len(),
            derived_empty_dbs.join(", ")
        ));
    }
    if total_failed > 0 {
        let failed_dbs: Vec<&str> = snapshot
            .dbs
            .iter()
            .filter(|d| d.failed > 0)
            .map(|d| d.label.as_str())
            .collect();
        let db_list = if failed_dbs.is_empty() {
            format!("across {total_dbs} db(s)")
        } else {
            format!("[{}] across {} db(s)", failed_dbs.join(", "), total_dbs)
        };
        warnings.push(format!("{total_failed} foundry job(s) failed {db_list}"));
    }
    if auth_failures > 0 {
        warnings.push(format!(
            "latest foundry failures include provider auth/API-key errors in: {}",
            auth_failure_dbs.join(", ")
        ));
    }
    if let Some(cache) = &snapshot.provider_probe_cache {
        if cache.is_stale() {
            warnings.push(format!(
                "provider key probe cache is older than {}h; run `tachi doctor --run-daily`",
                cache.ttl_seconds / 3600
            ));
        } else {
            for probe in cache.probes.iter().filter(|probe| probe.status != "ok") {
                let message = probe
                    .message
                    .as_deref()
                    .map(truncate_probe_warning)
                    .unwrap_or_else(|| "no detail".to_string());
                warnings.push(format!(
                    "provider probe {} is {} ({message})",
                    probe.name, probe.status
                ));
            }
            for group in &cache.rotation_groups {
                if group.auth_failed_keys > 0 {
                    let failed = group
                        .keys
                        .iter()
                        .filter(|key| key.status == "auth_failed")
                        .map(|key| key.name.as_str())
                        .collect::<Vec<_>>();
                    warnings.push(format!(
                        "provider rotation group {} has {} auth-failed key(s): {}",
                        group.logical_name,
                        group.auth_failed_keys,
                        failed.join(", ")
                    ));
                }
                if group.rate_limited_keys >= group.configured_keys && group.configured_keys > 0 {
                    warnings.push(format!(
                        "provider rotation group {} has all {} configured key(s) rate-limited",
                        group.logical_name, group.configured_keys
                    ));
                }
            }
        }
    }
    if total_stuck > 0 {
        let stuck_dbs: Vec<&str> = snapshot
            .dbs
            .iter()
            .filter(|d| d.stuck_in_progress > 0)
            .map(|d| d.label.as_str())
            .collect();
        let db_list = if stuck_dbs.is_empty() {
            String::new()
        } else {
            format!(" — affected: {}", stuck_dbs.join(", "))
        };
        warnings.push(format!(
            "{total_stuck} foundry job(s) stuck running for over {STUCK_THRESHOLD_SECS}s{db_list}"
        ));
    }
    match snapshot.distill_marker.as_ref() {
        Some(marker) if marker.is_stale && crate::foundry_runtime_ops::auto_distill_enabled() => {
            if let Some(reason) = &marker.error_reason {
                warnings.push(format!(
                    "daily distill failed {} ago: {reason}; run `tachi doctor --run-daily`",
                    marker.age
                ));
            } else {
                warnings.push(format!(
                    "daily distill marker is stale ({}); run `tachi doctor --run-daily`",
                    marker.age
                ));
            }
        }
        // A fresh failure marker (just failed, not yet stale) must still
        // surface — otherwise a distill error is invisible for 36h until
        // the marker ages past the stale threshold.
        Some(marker) if marker.error_reason.is_some() => {
            let reason = marker.error_reason.as_ref().unwrap();
            warnings.push(format!(
                "daily distill failed {} ago: {reason}; run `tachi doctor --run-daily`",
                marker.age
            ));
        }
        None if crate::foundry_runtime_ops::auto_distill_enabled() => {
            warnings.push(
                "daily distill has never run (marker missing); run `tachi doctor --run-daily`"
                    .to_string(),
            );
        }
        _ => {}
    }
    for key in &snapshot.api_keys {
        if key.missing_required() {
            warnings.push(format!(
                "required provider credential {} is unavailable for lane(s) {} (check provider pool health or configure an admitted credential)",
                key.name,
                if key.missing_required_for.is_empty() { "configuration unresolved".into() }
                else { key.missing_required_for.join(", ") }
            ));
        }
        if !key.unverified_required_for.is_empty() {
            warnings.push(format!(
                "provider credential {} is unverified for lane(s) {}; inventory does not prove runtime availability",
                key.name, key.unverified_required_for.join(", ")
            ));
        }
        if let Some(provider) = &key.inferred_invalid_provider {
            warnings.push(format!(
                "provider key {} appears invalid for provider {} based on latest failed jobs",
                key.name, provider
            ));
        }
    }
    warnings
}

fn truncate_probe_warning(message: &str) -> String {
    truncate(message, 120)
}

pub(crate) fn vector_dimension_mismatch(db: &DbStatus) -> bool {
    db.vector_count > 0 && db.vector_dimension != Some(EXPECTED_EMBEDDING_DIM)
}

/// Coverage threshold below which a populated DB is flagged as needing vector
/// backfill. This is intentionally stricter than a health-emergency threshold:
/// the operator should see the backfill action before the library is visibly ill.
pub(crate) const LOW_VECTOR_COVERAGE: f64 = 0.99;

pub(crate) fn low_vector_coverage(db: &DbStatus) -> bool {
    db.memory_total > 0 && db.vector_coverage < LOW_VECTOR_COVERAGE
}

pub(crate) fn has_vector_orphans(db: &DbStatus) -> bool {
    db.vector_orphans > 0
}

pub(crate) fn has_enrichment_failures(db: &DbStatus) -> bool {
    db.enrichment_failed_recent > 0
}
