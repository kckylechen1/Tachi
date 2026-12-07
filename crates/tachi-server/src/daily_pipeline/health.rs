use crate::path_utils::{BackgroundPathError, CheckedDb};
use crate::server_state::MemoryServer;
use memcore::MemoryStore;
use std::path::Path;

use super::types::DailyTargetDb;

use super::{
    CategorySourceCount, DailyHealthPayload, DailyStageReport, DatabaseStats, DuplicateSummary,
    ManifestDbTarget,
};

pub(crate) async fn collect_health_stats(
    server: &MemoryServer,
    app_home: &std::path::Path,
    date: &str,
) -> Result<DailyStageReport, String> {
    let manifest_path = app_home.join("manifest.json");
    let targets = {
        let server = server.clone();
        let manifest_path = manifest_path.clone();
        tokio::task::spawn_blocking(move || load_manifest_targets(&server, &manifest_path))
            .await
            .map_err(|e| format!("health target discovery worker failed: {e}"))??
    };
    let databases = collect_database_stats_for_targets(targets, app_home).await?;
    let db_count = databases.len();
    let failed_count = databases.iter().filter(|db| db.error.is_some()).count();
    let payload = DailyHealthPayload {
        date: date.to_string(),
        generated_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        manifest_path: manifest_path.display().to_string(),
        databases,
    };
    let details = serde_json::to_value(payload)
        .map_err(|e| format!("serialize daily database statistics: {e}"))?;
    Ok(DailyStageReport {
        status: if failed_count == 0 {
            "collected"
        } else {
            "partial"
        }
        .to_string(),
        summary: format!("Database statistics: {db_count} target(s), {failed_count} read error(s)"),
        details,
    })
}

pub(crate) async fn collect_database_stats_for_targets(
    targets: Vec<ManifestDbTarget>,
    app_home: &Path,
) -> Result<Vec<DatabaseStats>, String> {
    let handles = targets
        .into_iter()
        .map(|target| {
            let home = app_home.to_owned();
            tokio::task::spawn_blocking(move || collect_database_stats(target, &home))
        })
        .collect::<Vec<_>>();
    let mut databases = Vec::with_capacity(handles.len());

    for handle in handles {
        let stats = handle
            .await
            .map_err(|e| format!("health stats worker join failed: {e}"))?;
        databases.push(stats);
    }

    Ok(databases)
}

pub(crate) fn load_manifest_targets(
    server: &MemoryServer,
    manifest_path: &std::path::Path,
) -> Result<Vec<ManifestDbTarget>, String> {
    let round = crate::server_methods::BackgroundRound::load(manifest_path)?;
    targets_from_round(server, &round)
}

pub(super) fn targets_from_round(
    server: &MemoryServer,
    round: &crate::server_methods::BackgroundRound,
) -> Result<Vec<ManifestDbTarget>, String> {
    let paths = &round.paths;
    let mut targets = Vec::new();
    let entries = round.policy.entries()?;
    if entries.is_empty() {
        let own = [
            ("global", Some(server.global_db_path_buf())),
            ("project", server.project_db_path_buf()),
        ];
        for (name, path) in own {
            let Some(path) = path else { continue };
            let Some(db) = daily_target_db(
                &path,
                crate::path_utils::absolute_configured_path(&path)
                    .and_then(|path| paths.inventory_db(&path)),
            ) else {
                continue;
            };
            let label = if name == "project" {
                path.parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    .unwrap_or(name)
            } else {
                name
            };
            targets.push(ManifestDbTarget {
                source: super::types::DailySource::Configured(path.clone()),
                name: name.to_string(),
                label: label.to_string(),
                db,
                role: name.to_string(),
                owner: "tachi".to_string(),
                schema_kind: "tachi".to_string(),
                allow_write: true,
                last_classification: "unknown".to_string(),
            });
        }
        return Ok(targets);
    }

    for entry in entries {
        let path = Path::new(&entry.path);
        let Some(db) = daily_target_db(path, paths.manifest_db(entry)) else {
            continue;
        };
        let denied = match &db {
            DailyTargetDb::Checked(checked) => round.policy.explicitly_denies(
                checked,
                path,
                crate::path_utils::canonical_project_scope_hint(&entry.scope_hint),
            ),
            // Keep resolution failures visible to maintenance and health.
            DailyTargetDb::Unavailable { .. } => false,
        };
        let name = manifest_db_name(entry, path);
        let label = manifest_db_label(entry, path);
        targets.push(ManifestDbTarget {
            source: super::types::DailySource::Manifest(entry.clone()),
            name,
            label,
            db,
            role: format!("{:?}", entry.role).to_ascii_lowercase(),
            owner: entry.owner.clone(),
            schema_kind: entry.schema_kind.clone(),
            allow_write: entry.allow_write && !denied,
            last_classification: entry.last_classification.clone(),
        });
    }

    Ok(targets)
}

fn daily_target_db(
    path: &Path,
    result: Result<CheckedDb, BackgroundPathError>,
) -> Option<DailyTargetDb> {
    match result {
        Ok(db) => Some(DailyTargetDb::Checked(db)),
        Err(
            error @ (BackgroundPathError::Protected(_)
            | BackgroundPathError::Poke(_)
            | BackgroundPathError::Fixture(_)),
        ) => {
            tracing::debug!(path = %path.display(), %error, "daily pipeline skipped DB");
            None
        }
        Err(error) => Some(DailyTargetDb::Unavailable {
            path: path.to_owned(),
            error: error.to_string(),
        }),
    }
}

fn collect_database_stats(target: ManifestDbTarget, app_home: &Path) -> DatabaseStats {
    let mut stats = DatabaseStats {
        name: target.name.clone(),
        path: target.db.path().display().to_string(),
        role: target.role,
        owner: target.owner,
        schema_kind: target.schema_kind,
        allow_write: target.allow_write,
        last_classification: target.last_classification,
        total_entries: 0,
        new_today: 0,
        duplicate_count: 0,
        stale_days: 0,
        groups: Vec::new(),
        duplicate_summaries: Vec::new(),
        error: None,
    };

    let db = match target.db.for_open(app_home) {
        Ok(db) => db,
        Err(error) => {
            stats.error = Some(error);
            return stats;
        }
    };
    let Some(db_path) = db.path.to_str() else {
        stats.error = Some("DB path contains invalid UTF-8".to_string());
        return stats;
    };

    let store = match MemoryStore::open_read_only(db_path) {
        Ok(store) => store,
        Err(e) => {
            stats.error = Some(format!("open DB failed: {e}"));
            return stats;
        }
    };

    let result = (|| -> Result<(), String> {
        db.verify_handle(&store)?;
        let snapshot = store
            .collect_daily_health_snapshot()
            .map_err(|e| format!("collect daily health snapshot: {e}"))?;
        stats.total_entries = snapshot.total_entries;
        stats.new_today = snapshot.new_today;
        stats.stale_days = snapshot.stale_days;
        stats.groups = snapshot
            .groups
            .into_iter()
            .map(|group| CategorySourceCount {
                count: group.count,
                category: group.category,
                source: group.source,
            })
            .collect();
        stats.duplicate_summaries = snapshot
            .duplicate_summaries
            .into_iter()
            .map(|duplicate| DuplicateSummary {
                summary: duplicate.summary,
                count: duplicate.count,
            })
            .collect();
        for duplicate in &stats.duplicate_summaries {
            stats.duplicate_count += duplicate.count.saturating_sub(1);
        }
        Ok(())
    })();

    if let Err(e) = result {
        stats.error = Some(e);
    }
    stats
}

fn manifest_db_name(entry: &crate::manifest::DbEntry, path: &std::path::Path) -> String {
    if !entry.scope_hint.trim().is_empty() && entry.scope_hint != "unknown" {
        return entry.scope_hint.clone();
    }
    if !entry.owner.trim().is_empty() && entry.owner != "tachi" {
        return entry.owner.clone();
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("memory")
        .to_string()
}

fn manifest_db_label(entry: &crate::manifest::DbEntry, path: &std::path::Path) -> String {
    if matches!(entry.role, crate::manifest::DbRole::Global) {
        return "global".to_string();
    }
    if matches!(entry.role, crate::manifest::DbRole::Project) {
        return path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("project")
            .to_string();
    }
    let name = manifest_db_name(entry, path);
    name.split(':').next_back().unwrap_or(&name).to_string()
}
