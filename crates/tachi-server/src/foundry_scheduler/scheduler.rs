use super::*;

/// Multi-DB foundry scheduler.
///
/// Created once at daemon startup via [`FoundryScheduler::start`]. The
/// returned handle owns the manifest-watcher task and per-DB worker tasks.
/// Drop the handle to shut everything down (workers receive cancellation
/// via their per-task `CancellationToken`).
pub struct FoundryScheduler {
    workers: Arc<Mutex<BTreeMap<PathBuf, WorkerHandle>>>,
    cancel_root: tokio_util::sync::CancellationToken,
    _manifest_task: tokio::task::JoinHandle<()>,
}

impl FoundryScheduler {
    /// Spawn the scheduler. `foundry_tx` is the same shared sender used by
    /// the existing in-process enrichment-driven enqueue path; the
    /// scheduler reuses it to feed re-discovered jobs to the existing
    /// worker. `own_global` and `own_project` identify which manifest paths
    /// are this daemon's own scopes (so the scheduler routes them via
    /// `DbScope::Global`/`DbScope::Project` instead of as named projects).
    pub fn start(
        manifest_path: PathBuf,
        foundry_tx: mpsc::Sender<FoundryMaintenanceItem>,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
    ) -> Self {
        Self::start_inner(manifest_path, foundry_tx, own_global, own_project, true)
    }

    /// Spawn a scheduler that only watches the daemon's own DB scope.
    ///
    /// Agent-global/no-project daemons are intentionally isolated from the
    /// machine-wide manifest so an embedded host such as OpenClaw does not try
    /// to open project DBs under Desktop/Volumes that belong to other agents.
    pub fn start_own_dbs(
        manifest_path: PathBuf,
        foundry_tx: mpsc::Sender<FoundryMaintenanceItem>,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
    ) -> Self {
        Self::start_inner(manifest_path, foundry_tx, own_global, own_project, false)
    }

    fn start_inner(
        manifest_path: PathBuf,
        foundry_tx: mpsc::Sender<FoundryMaintenanceItem>,
        own_global: PathBuf,
        own_project: Option<PathBuf>,
        include_manifest: bool,
    ) -> Self {
        let workers: Arc<Mutex<BTreeMap<PathBuf, WorkerHandle>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let cancel_root = tokio_util::sync::CancellationToken::new();

        // Manifest-watcher task: reconciles the worker set against
        // disk every MANIFEST_REFRESH_INTERVAL.
        let manifest_workers = workers.clone();
        let manifest_tx = foundry_tx.clone();
        let manifest_global = own_global.clone();
        let manifest_project = own_project.clone();
        let manifest_path_owned = manifest_path.clone();
        let manifest_cancel = cancel_root.clone();
        let manifest_task = tokio::spawn(async move {
            // Run an immediate reconcile before the first tick so workers
            // come up at startup, not 60 s later.
            reconcile_workers_with_scope(
                &manifest_path_owned,
                include_manifest,
                &manifest_workers,
                &manifest_tx,
                &manifest_global,
                manifest_project.as_deref(),
                &manifest_cancel,
            );

            let mut tick = interval(MANIFEST_REFRESH_INTERVAL);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            // First .tick() returns immediately; consume it.
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = manifest_cancel.cancelled() => break,
                    _ = tick.tick() => {
                        reconcile_workers_with_scope(
                            &manifest_path_owned,
                            include_manifest,
                            &manifest_workers,
                            &manifest_tx,
                            &manifest_global,
                            manifest_project.as_deref(),
                            &manifest_cancel,
                        );
                    }
                }
            }
        });

        Self {
            workers,
            cancel_root,
            _manifest_task: manifest_task,
        }
    }

    /// Cancel all workers and the manifest watcher. Idempotent.
    pub fn shutdown(&self) {
        self.cancel_root.cancel();
        let map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        for handle in map.values() {
            handle.cancel.cancel();
        }
    }
}

impl Drop for FoundryScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reconcile_workers_with_scope(
    manifest_path: &Path,
    include_manifest: bool,
    workers: &Arc<Mutex<BTreeMap<PathBuf, WorkerHandle>>>,
    foundry_tx: &mpsc::Sender<FoundryMaintenanceItem>,
    own_global: &Path,
    own_project: Option<&Path>,
    cancel_root: &tokio_util::sync::CancellationToken,
) {
    let by_path = worker_targets(manifest_path, include_manifest, own_global, own_project)
        .unwrap_or_else(|error| {
            tracing::warn!(path = %manifest_path.display(), %error, "foundry target discovery failed");
            BTreeMap::new()
        });
    reconcile_worker_targets(workers, foundry_tx, by_path, cancel_root);
}

fn worker_targets(
    manifest_path: &Path,
    include_manifest: bool,
    own_global: &Path,
    own_project: Option<&Path>,
) -> Result<BTreeMap<PathBuf, WorkerTarget>, Box<dyn std::error::Error>> {
    let manifest_path = crate::path_utils::absolute_configured_path(manifest_path)?;
    let app_home = manifest_path
        .parent()
        .ok_or("manifest path has no parent")?;
    let paths = BackgroundPaths::new(app_home)?;
    let configured_db = |path: &Path| -> Option<CheckedDb> {
        match paths.configured_db(path) {
            Ok(db) => Some(db),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "foundry skipped configured DB");
                None
            }
        }
    };
    let global = configured_db(own_global);
    let project = own_project.and_then(configured_db);
    let mut by_path = BTreeMap::new();
    let mut insert = |db: CheckedDb, label: String, route: Route| {
        by_path.insert(
            db.path.clone(),
            WorkerTarget {
                app_home: app_home.to_owned(),
                db,
                label,
                route,
            },
        );
    };
    if include_manifest {
        let manifest = Manifest::load(&paths.file(&manifest_path)?)?;
        for entry in &manifest.dbs {
            let db = match paths.manifest_db(entry) {
                Ok(db) => db,
                Err(error) => {
                    tracing::debug!(path = %entry.path, %error, "foundry skipped manifest DB");
                    continue;
                }
            };
            let label = manifest_label_for(&db.path, &entry.scope_hint);
            let route = classify_route_in_home(
                entry,
                &db.path,
                global.as_ref().map(|db| db.path.as_path()),
                project.as_ref().map(|db| db.path.as_path()),
                app_home,
            );
            insert(db, label, route);
        }
    } else {
        if let Some(db) = global {
            insert(db, "global".to_owned(), Route::Global);
        }
        if let Some(db) = project {
            insert(db, "project".to_owned(), Route::Project);
        }
    }
    Ok(by_path)
}

fn reconcile_worker_targets(
    workers: &Arc<Mutex<BTreeMap<PathBuf, WorkerHandle>>>,
    foundry_tx: &mpsc::Sender<FoundryMaintenanceItem>,
    by_path: BTreeMap<PathBuf, WorkerTarget>,
    cancel_root: &tokio_util::sync::CancellationToken,
) {
    let mut map = workers.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|path, handle| {
        if by_path
            .get(path)
            .is_some_and(|target| target.db.identity == handle.identity)
        {
            return true;
        }
        handle.cancel.cancel();
        handle.join.abort();
        false
    });
    for (path, target) in by_path {
        if map.contains_key(&path) {
            continue;
        }
        let cancel = cancel_root.child_token();
        let task_cancel = cancel.clone();
        let task_tx = foundry_tx.clone();
        let identity = target.db.identity.clone();
        let join = tokio::spawn(async move {
            run_db_worker(target, task_tx, task_cancel).await;
        });
        map.insert(
            path,
            WorkerHandle {
                identity,
                cancel,
                join,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_worker_targets_only_include_daemon_dbs() {
        let tmp = tempfile::tempdir().expect("tmp");
        let global = tmp.path().join("agent").join("memory.db");
        let project = tmp.path().join("project").join("memory.db");
        let unrelated = tmp.path().join("unrelated").join("memory.db");
        std::fs::create_dir_all(global.parent().unwrap()).expect("global parent");
        std::fs::create_dir_all(project.parent().unwrap()).expect("project parent");
        std::fs::create_dir_all(unrelated.parent().unwrap()).expect("unrelated parent");
        std::fs::write(&global, b"").expect("global db");
        std::fs::write(&project, b"").expect("project db");
        std::fs::write(&unrelated, b"").expect("unrelated db");

        let targets = worker_targets(
            &tmp.path().join("manifest.json"),
            false,
            &global,
            Some(&project),
        )
        .unwrap();
        let global = std::fs::canonicalize(global).unwrap();
        let project = std::fs::canonicalize(project).unwrap();

        assert_eq!(targets.len(), 2);
        assert!(matches!(
            targets.get(&global).map(|target| &target.route),
            Some(Route::Global)
        ));
        assert!(matches!(
            targets.get(&project).map(|target| &target.route),
            Some(Route::Project)
        ));
        assert!(!targets.contains_key(&unrelated));
    }
}
