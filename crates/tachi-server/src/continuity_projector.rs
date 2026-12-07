use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::continuity_ops::{self, ContinuityEventTarget};
use crate::manifest::Manifest;
use crate::path_utils::{BackgroundPathError, BackgroundPaths, CheckedDb};
use crate::MemoryServer;

pub(crate) struct ContinuityProjectionScheduler {
    cancel_tx: tokio::sync::watch::Sender<()>,
    join: JoinHandle<()>,
}

impl ContinuityProjectionScheduler {
    pub(crate) fn start(
        manifest_path: PathBuf,
        server: MemoryServer,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
    ) -> Self {
        Self::start_inner(manifest_path, server, own_global, own_project, true)
    }

    pub(crate) fn start_own_dbs(
        manifest_path: PathBuf,
        server: MemoryServer,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
    ) -> Self {
        Self::start_inner(manifest_path, server, own_global, own_project, false)
    }

    fn start_inner(
        manifest_path: PathBuf,
        server: MemoryServer,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
        include_manifest: bool,
    ) -> Self {
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(());
        let join = tokio::spawn(async move {
            run_projection_pass(
                &server,
                &manifest_path,
                &own_global,
                own_project.as_deref(),
                include_manifest,
            );

            let mut tick = tokio::time::interval(projection_interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancel_rx.changed() => break,
                    _ = tick.tick() => {
                        run_projection_pass(
                            &server,
                            &manifest_path,
                            &own_global,
                            own_project.as_deref(),
                            include_manifest,
                        );
                    }
                }
            }
        });

        Self { cancel_tx, join }
    }
}

impl Drop for ContinuityProjectionScheduler {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(());
        self.join.abort();
    }
}

fn projection_interval() -> Duration {
    let secs = std::env::var("TACHI_CONTINUITY_PROJECTION_INTERVAL_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(30, 86_400);
    Duration::from_secs(secs)
}

fn projection_limit() -> usize {
    std::env::var("TACHI_CONTINUITY_PROJECTION_LIMIT")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(500)
        .clamp(1, 500)
}

fn run_projection_pass(
    server: &MemoryServer,
    manifest_path: &Path,
    own_global: &Path,
    own_project: Option<&Path>,
    include_manifest: bool,
) {
    let targets = match projection_targets(manifest_path, own_global, own_project, include_manifest)
    {
        Ok(targets) => targets,
        Err(error) => {
            tracing::warn!(target: "tachi::continuity_projector", %error, "continuity target discovery failed");
            return;
        }
    };
    for target in targets {
        match continuity_ops::project_auto_continuity_events_for_target(
            server,
            target,
            projection_limit(),
        ) {
            Ok(report) => {
                let projected = report
                    .get("projected_count")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let errors = report
                    .get("error_count")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                let promotion_candidates = report
                    .get("promotion_candidate_count")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                if projected > 0 || promotion_candidates > 0 || errors > 0 {
                    tracing::info!(
                        target: "tachi::continuity_projector",
                        projected,
                        promotion_candidates,
                        errors,
                        "continuity projection pass completed"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    target: "tachi::continuity_projector",
                    error = %error,
                    "continuity projection pass failed"
                );
            }
        }
    }
}

fn projection_targets(
    manifest_path: &Path,
    own_global: &Path,
    own_project: Option<&Path>,
    include_manifest: bool,
) -> Result<Vec<ContinuityEventTarget>, String> {
    let app_home = manifest_path
        .parent()
        .ok_or("manifest path has no parent")?;
    let paths = BackgroundPaths::new(app_home).map_err(|e| e.to_string())?;
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |result: Result<CheckedDb, BackgroundPathError>| match result {
        Ok(db) if seen.insert(db.path.clone()) => {
            targets.push(ContinuityEventTarget::for_background(db));
        }
        Ok(_) => {}
        Err(error) => {
            tracing::debug!(
                target: "tachi::continuity_projector", %error,
                "continuity projection skipped DB"
            );
        }
    };

    if include_manifest {
        let manifest_path = paths
            .configured_file(manifest_path)
            .map_err(|e| e.to_string())?;
        let manifest = Manifest::load(&manifest_path)
            .map_err(|e| format!("load {}: {e}", manifest_path.display()))?;
        for entry in &manifest.dbs {
            if entry.allow_write && entry.schema_kind == "tachi" {
                push(paths.manifest_db(entry));
            }
        }
    } else {
        push(paths.configured_db(own_global));
        if let Some(project) = own_project {
            push(paths.configured_db(project));
        }
    }

    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[tokio::test]
    async fn projection_pass_refuses_sidecar_added_after_target_selection() {
        let tmp = TempDir::new().expect("tmp");
        let home = tmp.path();
        let global = home.join("global.db");
        let server =
            MemoryServer::new_isolated_with_home_for_test(global.clone(), None, home.to_owned())
                .expect("isolated server");
        let target = projection_targets(&home.join("manifest.json"), &global, None, false)
            .expect("scoped discovery")
            .pop()
            .expect("global target");
        continuity_ops::project_auto_continuity_events_for_target(&server, target.clone(), 1)
            .expect("safe target opens");
        let sandbox = home.join("runs/poke_20261207T012345Z_cafebabe/sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let journal = sandbox.join("journal");
        std::fs::write(&journal, b"").unwrap();
        std::os::unix::fs::symlink(journal, home.join("global.db-journal")).unwrap();
        let error = continuity_ops::project_auto_continuity_events_for_target(&server, target, 1)
            .expect_err("unsafe sidecar must be refused before the next SQLite open");
        assert!(
            error.contains("sandbox") || error.contains("global.db-journal"),
            "{error}"
        );
    }

    #[test]
    fn projection_targets_scoped_mode_uses_only_daemon_dbs() {
        let tmp = TempDir::new().expect("tmp");
        let global = tmp.path().join("agent").join("memory.db");
        let project = tmp.path().join("project").join("memory.db");
        let unrelated = tmp.path().join("unrelated").join("memory.db");
        std::fs::create_dir_all(global.parent().unwrap()).expect("global parent");
        std::fs::create_dir_all(project.parent().unwrap()).expect("project parent");
        std::fs::create_dir_all(unrelated.parent().unwrap()).expect("unrelated parent");
        std::fs::write(&global, b"").expect("global");
        std::fs::write(&project, b"").expect("project");
        std::fs::write(&unrelated, b"").expect("unrelated");

        let targets = projection_targets(
            &tmp.path().join("missing.json"),
            &global,
            Some(&project),
            false,
        )
        .expect("targets");
        assert_eq!(targets.len(), 2);
    }
}
