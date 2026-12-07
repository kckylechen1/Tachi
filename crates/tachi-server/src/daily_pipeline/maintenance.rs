use super::{DailyStageReport, ManifestDbTarget, TruthMaintenanceRoute};
use crate::server_methods::BackgroundRound;
use crate::server_state::{DbScope, MemoryServer};
use memcore::MemoryStore;
use serde_json::{json, Value};

struct TruthMaintenanceScope {
    runnable: Vec<ManifestDbTarget>,
    exclusions: Vec<TruthMaintenanceExclusion>,
}

struct TruthMaintenanceExclusion {
    target: String,
    label: String,
    path: std::path::PathBuf,
}

impl TruthMaintenanceExclusion {
    fn as_json(&self) -> Value {
        json!({
            "outcome": "expected_exclusion",
            "reason": "manifest_allow_write_false",
            "target": self.target,
            "label": self.label,
            "path": self.path,
        })
    }
}

impl TruthMaintenanceScope {
    fn examined(&self) -> usize {
        self.runnable.len() + self.exclusions.len()
    }

    fn exclusion_details(&self) -> Vec<Value> {
        self.exclusions
            .iter()
            .map(TruthMaintenanceExclusion::as_json)
            .collect()
    }
}

fn account_truth_maintenance_scope(targets: Vec<ManifestDbTarget>) -> TruthMaintenanceScope {
    let mut runnable = Vec::new();
    let mut exclusions = Vec::new();
    for target in targets {
        if target.allow_write {
            runnable.push(target);
        } else {
            exclusions.push(TruthMaintenanceExclusion {
                target: target.name,
                label: target.label,
                path: target.db.path().to_owned(),
            });
        }
    }
    TruthMaintenanceScope {
        runnable,
        exclusions,
    }
}

fn truth_maintenance_stage(
    status: &str,
    summary: String,
    examined: usize,
    progressed: Vec<Value>,
    exclusions: Vec<Value>,
    incomplete: Vec<Value>,
) -> DailyStageReport {
    DailyStageReport {
        status: status.to_string(),
        summary,
        details: json!({
            "scope_accounting": {
                "examined": examined,
                "progressed": progressed,
                "expected_exclusions": exclusions,
                "incomplete": incomplete,
            }
        }),
    }
}

pub(crate) async fn run_truth_maintenance_stage(
    server: &MemoryServer,
    app_home: &std::path::Path,
) -> DailyStageReport {
    let server = server.clone();
    let app_home = app_home.to_owned();
    tokio::task::spawn_blocking(move || run_truth_maintenance(&server, &app_home))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "truth maintenance worker failed");
            truth_maintenance_stage(
                "failed",
                format!("truth maintenance worker failed: {error}"),
                0,
                Vec::new(),
                Vec::new(),
                vec![json!({"outcome": "incomplete", "reason": "worker_join_failed", "error": error.to_string()})],
            )
        })
}

fn run_truth_maintenance(server: &MemoryServer, app_home: &std::path::Path) -> DailyStageReport {
    let (targets, round) = match BackgroundRound::load(&app_home.join("manifest.json"))
        .and_then(|round| Ok((super::health::targets_from_round(server, &round)?, round)))
    {
        Ok(pair) => pair,
        Err(error) => {
            return truth_maintenance_stage(
                "failed",
                format!("truth maintenance could not load manifest targets: {error}"),
                0,
                Vec::new(),
                Vec::new(),
                vec![json!({
                    "outcome": "incomplete",
                    "reason": "manifest_load_failed",
                    "error": error,
                })],
            );
        }
    };
    let scope = account_truth_maintenance_scope(targets);
    let examined = scope.examined();
    let exclusions = scope.exclusion_details();
    let excluded = exclusions.len();
    let mut progressed = Vec::new();
    let mut runnable = scope.runnable.into_iter();
    while let Some(target) = runnable.next() {
        let target_name = target.name.clone();
        let target_label = target.label.clone();
        let target_path = target.db.path().display().to_string();
        if let Err(error) = run_truth_maintenance_for_target(server, &round, target) {
            let mut incomplete = vec![json!({
                "outcome": "incomplete",
                "reason": "maintenance_error",
                "target": target_name,
                "label": target_label,
                "path": target_path,
                "error": error,
            })];
            incomplete.extend(runnable.map(|remaining| {
                json!({
                    "outcome": "incomplete",
                    "reason": "not_started_after_peer_error",
                    "target": remaining.name,
                    "label": remaining.label,
                    "path": remaining.db.path(),
                })
            }));
            return truth_maintenance_stage(
                "failed",
                "truth maintenance stopped after an incomplete target; see scope accounting"
                    .to_string(),
                examined,
                progressed,
                exclusions,
                incomplete,
            );
        }
        progressed.push(json!({
            "outcome": "progressed",
            "target": target_name,
            "label": target_label,
            "path": target_path,
        }));
    }
    truth_maintenance_stage(
        "completed",
        format!(
            "truth maintenance accounted for {examined} target(s): {} progressed, {excluded} expected exclusion(s)",
            progressed.len()
        ),
        examined,
        progressed,
        exclusions,
        Vec::new(),
    )
}

pub(super) fn resolve_truth_maintenance_route(
    round: &BackgroundRound,
    target: &ManifestDbTarget,
) -> Result<TruthMaintenanceRoute, String> {
    let expected = target.db.for_open(round.paths.app_home())?;
    let mut binding = match &target.source {
        super::types::DailySource::Configured(path) => round.configured(path)?,
        super::types::DailySource::Manifest(entry) => round.manifest(entry)?,
    };
    if binding.db != *expected {
        return Err("truth maintenance target changed".into());
    }
    let target_db = if target.role == "global" {
        DbScope::Global
    } else {
        DbScope::Project
    };
    if target_db == DbScope::Project {
        round.reverse_named(&mut binding)?;
    }
    Ok(TruthMaintenanceRoute { target_db, binding })
}

fn run_truth_maintenance_for_target(
    server: &MemoryServer,
    round: &BackgroundRound,
    target: ManifestDbTarget,
) -> Result<(), String> {
    let mut route = resolve_truth_maintenance_route(round, &target)?;
    if route.target_db == DbScope::Global {
        route.binding.global_pool = round
            .paths
            .configured_db(&server.global_db_path_buf())
            .is_ok_and(|global| global.identity == route.binding.db.identity);
    }
    route.binding.with_store(server, false, |store| {
        run_truth_maintenance_on_store(server, &target, &route, store)
    })
}

fn run_truth_maintenance_on_store(
    server: &MemoryServer,
    target: &ManifestDbTarget,
    route: &TruthMaintenanceRoute,
    store: &mut MemoryStore,
) -> Result<(), String> {
    let recall_config = memcore::RecallConfig::get();

    store
        .archive_stale_low_value_memories_with_config(recall_config)
        .map_err(|e| format!("truth maintenance prune {}: {e}", target.label))?;

    // ── Self-healing: promote raw → consolidated when DB health ratio is low ──
    let counts = store
        .tier_health_counts()
        .map_err(|e| format!("count tier health {}: {e}", target.label))?;
    let health_ratio = if counts.total_active > 0 {
        counts.consolidated as f64 / counts.total_active as f64
    } else {
        1.0
    };
    if health_ratio < 0.35 && counts.total_active > 0 {
        let promoted = store
            .promote_diversely_recalled_raw_memories(recall_config)
            .map_err(|e| format!("self-heal promote raw memories {}: {e}", target.label))?;
        if promoted > 0 {
            eprintln!(
                "[daily_pipeline] self-heal {}: promoted {promoted} raw → consolidated (ratio was {health_ratio:.2})",
                target.label
            );
        }
    }

    // ── Post-distillation embedding: enqueue non-raw entries without vectors ──
    let needs_embed = store
        .entries_missing_vectors(50)
        .map_err(|e| format!("scan embedding candidates {}: {e}", target.label))?;
    let queue_embedding = |entry: &memcore::MemoryEntry| {
        let mut item = crate::enrichment::build_enrichment_item(
            entry,
            true,
            false,
            route.target_db,
            None,
            Some(route.binding.db.path.clone()),
            None,
            None,
            entry.revision,
        );
        item.background = Some(route.binding.clone());
        let _ = server.enrichment_lock().enrich_tx.try_send(item);
    };
    for entry in &needs_embed {
        queue_embedding(entry);
    }

    // tachi#1446 lever 6. `promote_memory_to_durable` below is irreversible, so
    // what feeds its score must not be the system's own display action. Read
    // once outside the loop: the arm is a property of the configuration, not of
    // the candidate, and re-resolving it per entry would let a mid-run config
    // reload promote two candidates under two different rules.
    let promotion_candidates = store
        .promotion_candidate_entries_for_config(200, recall_config)
        .map_err(|e| format!("scan promotion candidates {}: {e}", target.label))?;
    for entry in &promotion_candidates {
        let access_days = store
            .distinct_promotion_days(&entry.id, recall_config)
            .map_err(|e| format!("count access days for {}: {e}", entry.id))?;
        if crate::pipeline_ops::calculate_promotion_score(entry, access_days) < 0.60 {
            continue;
        }
        store
            .promote_memory_to_durable(&entry.id)
            .map_err(|e| format!("promote memory {}: {e}", entry.id))?;
        queue_embedding(entry);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, allow_write: bool) -> ManifestDbTarget {
        ManifestDbTarget {
            source: super::super::types::DailySource::Configured(format!("/{name}.db").into()),
            name: name.to_string(),
            label: format!("{name}-label"),
            db: super::super::types::DailyTargetDb::Unavailable {
                path: std::path::PathBuf::from(format!("/{name}.db")),
                error: "fixture".to_string(),
            },
            role: "project".to_string(),
            owner: "tachi".to_string(),
            schema_kind: "tachi".to_string(),
            allow_write,
            last_classification: "healthy".to_string(),
        }
    }

    #[test]
    fn excluded_target_is_reported_while_writable_peer_remains_runnable() {
        let scope = account_truth_maintenance_scope(vec![
            target("read-only", false),
            target("writable", true),
        ]);

        assert_eq!(scope.examined(), 2);
        assert_eq!(scope.runnable.len(), 1);
        assert_eq!(scope.runnable[0].name, "writable");
        assert_eq!(scope.exclusions.len(), 1);
        assert_eq!(scope.exclusions[0].target, "read-only");
        assert_eq!(scope.exclusions[0].label, "read-only-label");
    }
}
