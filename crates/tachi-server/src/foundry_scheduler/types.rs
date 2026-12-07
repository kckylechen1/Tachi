use super::*;

/// How often each per-DB worker scans `foundry_jobs` for pending work the
/// in-process channel may have missed (cross-process writes, post-crash
/// running jobs, dark DBs).
pub const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// How often the scheduler re-reads the manifest to spawn workers for new
/// DBs and shut down workers for removed ones.
pub const MANIFEST_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Per-DB worker handle. The scheduler holds one per active manifest DB.
pub(super) struct WorkerHandle {
    pub(super) identity: String,
    pub(super) cancel: tokio_util::sync::CancellationToken,
    pub(super) join: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
pub(super) struct WorkerTarget {
    pub(super) app_home: PathBuf,
    pub(super) db: CheckedDb,
    pub(super) label: String,
    pub(super) route: Route,
}

impl WorkerTarget {
    /// Workers outlive discovery. Refresh the roots, identity and SQLite sidecars
    /// on the blocking thread immediately before each open.
    pub(super) fn checked_open_path(&self) -> Result<&str, String> {
        BackgroundPaths::new(&self.app_home)
            .and_then(|paths| paths.recheck(&self.db))
            .map_err(|error| format!("refusing {}: {error}", self.db.path.display()))?;
        self.db
            .path
            .to_str()
            .ok_or_else(|| format!("non-UTF8 db path: {}", self.db.path.display()))
    }
}
