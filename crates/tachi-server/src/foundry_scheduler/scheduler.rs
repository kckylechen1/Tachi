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
    manifest_task: tokio::task::JoinHandle<()>,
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
        let manifest_cancel = cancel_root.clone();
        let manifest_task = tokio::spawn(async move {
            let reconcile = || {
                reconcile_workers_with_scope(
                    &manifest_path,
                    include_manifest,
                    &manifest_workers,
                    &foundry_tx,
                    &own_global,
                    own_project.as_deref(),
                    &manifest_cancel,
                )
            };
            reconcile().await;
            let mut tick = interval(MANIFEST_REFRESH_INTERVAL);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            // First .tick() returns immediately; the initial discovery already ran.
            tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = manifest_cancel.cancelled() => break,
                    _ = tick.tick() => reconcile().await,
                }
            }
        });

        Self {
            workers,
            cancel_root,
            manifest_task,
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

    pub(crate) async fn shutdown_and_drain(mut self) {
        self.shutdown();
        self.manifest_task.abort();
        let _ = (&mut self.manifest_task).await;
        let workers = {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *map)
        };
        for handle in workers.values() {
            handle.join.abort();
        }
        for handle in workers.into_values() {
            let _ = handle.join.await;
        }
    }
}

impl Drop for FoundryScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn reconcile_workers_with_scope(
    manifest_path: &Path,
    include_manifest: bool,
    workers: &Arc<Mutex<BTreeMap<PathBuf, WorkerHandle>>>,
    foundry_tx: &mpsc::Sender<FoundryMaintenanceItem>,
    own_global: &Path,
    own_project: Option<&Path>,
    cancel_root: &tokio_util::sync::CancellationToken,
) {
    if cancel_root.is_cancelled() {
        return;
    }
    let file = manifest_path.to_owned();
    let global = own_global.to_owned();
    let project = own_project.map(Path::to_owned);
    let result = tokio::task::spawn_blocking(move || {
        worker_targets(&file, include_manifest, &global, project.as_deref())
            .map_err(|error| error.to_string())
    })
    .await;
    if cancel_root.is_cancelled() {
        return;
    }
    let by_path = result
        .map_err(|error| error.to_string())
        .flatten()
        .unwrap_or_else(|error| {
            tracing::warn!(path = %manifest_path.display(), %error, "foundry target discovery failed");
            // An incomplete scan cannot keep existing workers authorized.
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
    #[cfg(test)]
    {
        let hook = DISCOVERY_HOOKS.lock().unwrap().remove(manifest_path);
        if let Some(hook) = hook {
            hook();
        }
    }
    let round = BackgroundRound::load(manifest_path)?;
    let configured = |path: &Path| match round.configured(path) {
        Ok(binding) => Some(binding),
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "foundry skipped configured DB");
            None
        }
    };
    let global = configured(own_global);
    let project = own_project.and_then(configured);
    let mut by_path = BTreeMap::new();
    let mut identities = HashSet::new();
    let mut insert = |mut binding: BackgroundBinding, label: String, route: Route| {
        if !identities.insert(binding.db.identity.clone()) {
            return;
        }
        binding.global_pool = matches!(route, Route::Global);
        by_path.insert(
            binding.db.path.clone(),
            WorkerTarget {
                binding,
                label,
                route,
            },
        );
    };
    if include_manifest {
        if let Some(binding) = global.clone() {
            match binding.into_unlisted_global(&round) {
                Ok(binding) => insert(binding, "global".into(), Route::Global),
                Err(error) => tracing::debug!(%error, "foundry skipped global fallback"),
            }
        }
        for entry in round.policy.entries()? {
            if !entry.allow_write || entry.schema_kind != "tachi" {
                continue;
            }
            let resolved = round.manifest(entry).and_then(|mut binding| {
                let route = classify_route_in_home(
                    entry,
                    &mut binding,
                    global.as_ref(),
                    project.as_ref(),
                    &round,
                )?;
                Ok((binding, route))
            });
            match resolved {
                Ok((binding, route)) => {
                    let label = manifest_label_for(&binding.db.path, &entry.scope_hint);
                    insert(binding, label, route);
                }
                Err(error) => {
                    tracing::debug!(path = %entry.path, %error, "foundry skipped manifest DB")
                }
            }
        }
    } else {
        if let Some(binding) = global {
            insert(binding, "global".into(), Route::Global);
        }
        if let Some(binding) = project {
            insert(binding, "project".into(), Route::Project);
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
    if cancel_root.is_cancelled() {
        return;
    }
    map.retain(|path, handle| {
        if by_path.get(path) == Some(&handle.target) {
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
        let task_target = target.clone();
        let join = tokio::spawn(async move {
            run_db_worker(task_target, task_tx, task_cancel).await;
        });
        map.insert(
            path,
            WorkerHandle {
                target,
                cancel,
                join,
            },
        );
    }
}

#[cfg(test)]
type DiscoveryHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static DISCOVERY_HOOKS: Mutex<BTreeMap<PathBuf, DiscoveryHook>> = Mutex::new(BTreeMap::new());

#[cfg(test)]
impl FoundryScheduler {
    pub(crate) fn observe_next_discovery_for_test(
        manifest_path: PathBuf,
        hook: impl FnOnce() + Send + 'static,
    ) -> impl Drop {
        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                DISCOVERY_HOOKS.lock().unwrap().remove(&self.0);
            }
        }

        let previous = DISCOVERY_HOOKS
            .lock()
            .unwrap()
            .insert(manifest_path.clone(), Box::new(hook));
        assert!(previous.is_none(), "fixture already observes discovery");
        Guard(manifest_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_scope_keeps_unlisted_own_global_without_overriding_denial() {
        crate::test_support::assert_manifest_scheduler_scope(|file, global, bound| {
            let targets = worker_targets(file, true, global, Some(bound)).unwrap();
            if let Some(target) = targets.get(global) {
                assert_eq!(target.route, Route::Global);
            }
            targets.into_keys().collect()
        });
    }

    #[tokio::test]
    async fn reconcile_replaces_changed_binding_and_cancels_workers_on_unavailable_policy() {
        use crate::manifest::Manifest;
        use crate::test_support::background_manifest_entry;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let global = home.join("global.db");
        std::fs::write(&global, []).unwrap();
        let file = home.join("manifest.json");
        let workers = Arc::new(Mutex::new(BTreeMap::new()));
        let (tx, _rx) = mpsc::channel(1);
        let root = tokio_util::sync::CancellationToken::new();
        let reconcile =
            || reconcile_workers_with_scope(&file, true, &workers, &tx, &global, None, &root);
        reconcile().await;
        let previous = workers.lock().unwrap()[&global].cancel.clone();
        let unlisted = workers.lock().unwrap()[&global].target.binding.clone();
        let mut manifest = Manifest::empty();
        let mut entry = background_manifest_entry(&global, DbRole::Global, true);
        entry.scope_hint = "global".into();
        manifest.dbs.push(entry);
        manifest.save(&file).unwrap();
        assert!(unlisted.recheck().is_err());
        reconcile().await;
        assert!(previous.is_cancelled());
        let listed = workers.lock().unwrap()[&global].cancel.clone();
        reconcile().await;
        assert!(!listed.is_cancelled());

        std::fs::write(&file, b"{").unwrap();
        reconcile().await;
        assert!(listed.is_cancelled());
        assert!(workers.lock().unwrap().is_empty());
        manifest.save(&file).unwrap();
        reconcile().await;
        let restored = workers.lock().unwrap()[&global].cancel.clone();

        let _hook = FoundryScheduler::observe_next_discovery_for_test(file.clone(), || {
            panic!("simulate a failed blocking discovery task");
        });
        reconcile().await;
        assert!(restored.is_cancelled());
        assert!(workers.lock().unwrap().is_empty());
        reconcile().await;
        assert!(workers.lock().unwrap().contains_key(&global));
        root.cancel();
    }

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
