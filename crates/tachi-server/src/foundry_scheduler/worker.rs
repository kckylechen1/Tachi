use super::*;

/// Per-DB worker task. Wakes every [`POLL_INTERVAL`], opens the DB by
/// absolute path, scans `foundry_jobs` for queued or stale running
/// rows, and either re-injects them into the shared `foundry_tx` (for
/// routable DBs) or warns about them as orphans (for everything else).
pub(super) async fn run_db_worker(
    target: WorkerTarget,
    foundry_tx: mpsc::Sender<FoundryMaintenanceItem>,
    cancel: tokio_util::sync::CancellationToken,
) {
    // Stagger startup by a small jitter derived from the path so 30+
    // workers don't all tick at the same wall-clock instant. The jitter
    // is bounded to half the poll interval.
    let jitter_secs = (path_hash(&target.binding.db.path) % POLL_INTERVAL.as_secs()) as u64;
    tokio::time::sleep(Duration::from_secs(jitter_secs)).await;

    let mut tick = interval_at(Instant::now(), POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ledger = InjectionLedger::new(REINJECT_WINDOW);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tick.tick() => {
                run_one_poll(&target, &foundry_tx, &mut ledger).await;
            }
        }
    }
}

fn interval_at(start: Instant, period: Duration) -> tokio::time::Interval {
    tokio::time::interval_at(start, period)
}

/// How long a job this worker handed to `foundry_tx` is treated as in
/// flight. Within this window an unchanged pending row (same `status` and
/// `updated_at`) is not sent again: it is either still waiting in the channel
/// backlog or being leased right now. After it, the poll sends it once more,
/// as the safety net for an item that was lost. It is the same threshold after
/// which a `running` row counts as stuck.
const REINJECT_WINDOW: Duration =
    Duration::from_secs(crate::foundry_runtime_ops::STUCK_THRESHOLD_SECS.unsigned_abs());

/// Per-worker record of the pending rows this worker already sent to
/// `foundry_tx`, keyed by job id. In-memory only: after a restart every
/// pending row is sent again, which is the crash-recovery path.
#[derive(Clone)]
pub(super) struct InjectionLedger {
    window: Duration,
    sent: HashMap<String, (PendingFoundryJobMarker, Instant)>,
}

impl InjectionLedger {
    pub(super) fn new(window: Duration) -> Self {
        Self {
            window,
            sent: HashMap::new(),
        }
    }

    /// Whether `marker` was sent in this row state within the window.
    fn recently_sent(&self, marker: &PendingFoundryJobMarker, now: Instant) -> bool {
        self.sent.get(&marker.id).is_some_and(|(sent, at)| {
            sent == marker && now.saturating_duration_since(*at) < self.window
        })
    }

    fn record(&mut self, marker: PendingFoundryJobMarker, now: Instant) {
        self.sent.insert(marker.id.clone(), (marker, now));
    }

    /// Forget every job that is no longer pending, so the ledger stays bounded
    /// by the pending set.
    fn retain_pending(&mut self, pending: &[PendingFoundryJobMarker]) {
        let live: HashSet<&str> = pending.iter().map(|m| m.id.as_str()).collect();
        self.sent.retain(|id, _| live.contains(id.as_str()));
    }
}

/// Full polls can update retry state but never confer a role stamp. The named
/// resolver validates existing roles before this open; queued maintenance
/// carries its verified label into each subsequent store operation.
fn open_poll_store(path_str: &str) -> Result<MemoryStore, memcore::MemoryError> {
    MemoryStore::open_with_label(path_str, memcore::path_router::UNKNOWN_DB_LABEL)
}

/// Read-only probe of one scheduler-poll store.
///
/// `MemoryStore::open_read_only` is the validated read door: it refuses a
/// legacy filename and a stamped private store, brackets the open with the
/// physical-identity check, and enforces the schema-version gate, the schema
/// integrity check and the trigger inventory. Its handle is
/// `SQLITE_OPEN_READ_ONLY`, so it never creates, migrates or stamps a DB, and
/// it takes no startup lock. A named binding supplies its verified role label.
fn probe_poll_store(
    db: &CheckedDb,
    label: Option<&str>,
    running_before: &str,
    now: jiff::Timestamp,
) -> Result<FoundryPendingProbe, String> {
    let path = db.path.to_str().ok_or("non-UTF8 foundry DB path")?;
    let store = MemoryStore::open_read_only_with_label(
        path,
        label.unwrap_or(memcore::path_router::UNKNOWN_DB_LABEL),
    )
    .map_err(|e| e.to_string())?;
    db.verify_handle(&store)?;
    probe_pending_foundry_jobs(store.connection(), running_before, now).map_err(|e| e.to_string())
}

/// What one poll did, for tests and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PollOutcome {
    /// The read-only probe found nothing new; no write-capable open.
    ProbeOnly,
    /// The poll took the full open and loaded pending jobs.
    FullOpen,
    /// The poll failed.
    Error,
}

enum PollRead {
    /// Probe succeeded and nothing needs the full open.
    Idle,
    /// Full open: a bounded payload batch and its complete pending snapshot.
    Loaded {
        jobs: Vec<PersistedFoundryJob>,
        markers: Vec<PendingFoundryJobMarker>,
    },
}

fn warn_orphan_pending(label: &str, reason: &str, count: usize) {
    if count > 0 {
        tracing::warn!(
            target: "tachi::foundry_scheduler", label, jobs = count as u64, reason,
            "pending foundry job(s) in non-routable DB; see tachi status"
        );
    }
}

pub(super) async fn run_one_poll(
    target: &WorkerTarget,
    foundry_tx: &mpsc::Sender<FoundryMaintenanceItem>,
    ledger: &mut InjectionLedger,
) -> PollOutcome {
    // The full open initializes the schema. Only a successful read probe
    // that finds work admits that second open.
    let label = &target.label;
    let route = &target.route;
    let probe_target = target.clone();
    let now = jiff::Timestamp::now();
    // Same bytes the previous chrono `to_rfc3339()` produced (AutoSi +00:00):
    // the cutof is compared against `foundry_jobs.created_at` rows.
    let running_cutoff = memcore::time_compat::rfc3339_compat(
        now - jiff::SignedDuration::from_secs(crate::foundry_runtime_ops::STUCK_THRESHOLD_SECS),
    );
    let probe_cutoff = running_cutoff.clone();
    let probe = tokio::task::spawn_blocking(move || {
        let path = probe_target.checked_open_path()?;
        probe_poll_store(
            &probe_target.binding.db,
            probe_target.binding.store_label(),
            &probe_cutoff,
            now,
        )
        .map_err(|error| format!("probe {path}: {error}"))
    })
    .await
    .unwrap_or_else(|e| Err(format!("poll join error: {e}")));

    let capacity = if matches!(route, Route::Orphan(_)) {
        0
    } else {
        foundry_tx.capacity()
    };
    let read = match probe {
        Err(e) => Err(e),
        Ok(probe) => {
            ledger.retain_pending(&probe.pending);
            let at = Instant::now();
            if !probe.retry_sweep_due {
                if let Route::Orphan(reason) = route {
                    warn_orphan_pending(label, reason, probe.pending.len());
                }
            }
            let has_work = probe.retry_sweep_due
                || (capacity > 0 && probe.pending.iter().any(|m| !ledger.recently_sent(m, at)));
            if has_work {
                load_pending_full(target, running_cutoff, capacity, ledger).await
            } else {
                Ok(PollRead::Idle)
            }
        }
    };

    let (jobs, markers) = match read {
        Ok(PollRead::Idle) => return PollOutcome::ProbeOnly,
        Ok(PollRead::Loaded { jobs, markers }) => (jobs, markers),
        Err(e) => {
            tracing::warn!(target: "tachi::foundry_scheduler", label = %label, error = %e, "foundry scheduler poll error");
            return PollOutcome::Error;
        }
    };

    ledger.retain_pending(&markers);

    if jobs.is_empty() && !matches!(route, Route::Orphan(_)) {
        return PollOutcome::FullOpen;
    }

    match route {
        Route::Global | Route::Project | Route::NamedProject(_) | Route::Path => {
            let at = Instant::now();
            let marker_by_id: HashMap<&str, &PendingFoundryJobMarker> =
                markers.iter().map(|m| (m.id.as_str(), m)).collect();
            let mut sent = 0u64;
            for job in jobs {
                // Payloads and markers share one SQLite read snapshot.
                let marker = marker_by_id.get(job.spec.id.as_str()).copied();
                if marker.is_some_and(|m| ledger.recently_sent(m, at)) {
                    continue;
                }
                let target_db = match route {
                    Route::Global => DbScope::Global,
                    Route::Project | Route::NamedProject(_) => DbScope::Project,
                    Route::Path => DbScope::Global,
                    Route::Orphan(_) => unreachable!(),
                };
                let named_project = match route {
                    Route::NamedProject(n) => Some(n.clone()),
                    Route::Path => None,
                    _ => job.named_project.clone(),
                };
                let item = FoundryMaintenanceItem {
                    job: job.spec,
                    target_db,
                    named_project,
                    db_path: Some(target.binding.db.path.clone()),
                    background: Some(target.binding.clone()),
                    path_prefix: job.path_prefix,
                    memory_ids: job.memory_ids,
                    counted_queue_slot: false,
                };
                // try_send is non-blocking; if the channel is full we
                // simply skip this tick — next poll will retry (nothing is
                // recorded for an unsent job). The dedup gate
                // (try_claim_event) makes a duplicate send safe.
                if foundry_tx.try_send(item).is_err() {
                    break;
                }
                sent += 1;
                if let Some(marker) = marker {
                    ledger.record(marker.clone(), at);
                }
            }
            if sent > 0 {
                tracing::info!(target: "tachi::foundry_scheduler", label = %label, jobs = sent, "re-injected pending foundry job(s)");
            }
        }
        Route::Orphan(reason) => {
            // Existing worker has no route to this DB path; warn with the
            // pending count. Execution is deferred to follow-up work that
            // adds DbScope::Path.
            warn_orphan_pending(label, reason, markers.len());
        }
    }
    PollOutcome::FullOpen
}

/// The full-open half of a poll: open write-capable, run
/// the normal retry sweep, then hydrate only jobs that can enter the channel.
async fn load_pending_full(
    target: &WorkerTarget,
    running_cutoff: String,
    capacity: usize,
    ledger: &InjectionLedger,
) -> Result<PollRead, String> {
    let target = target.clone();
    let ledger = ledger.clone();
    tokio::task::spawn_blocking(move || -> Result<PollRead, String> {
        let path = target.checked_open_path()?;
        let store = open_poll_store(path).map_err(|e| format!("open {path}: {e}"))?;
        target.binding.db.verify_handle(&store)?;
        let at = Instant::now();
        let batch = load_pending_foundry_jobs_batch(
            store.connection(),
            &running_cutoff,
            capacity,
            |marker| !ledger.recently_sent(marker, at),
        )
        .map_err(|e| format!("load pending: {e}"))?;
        Ok(PollRead::Loaded {
            jobs: batch.jobs,
            markers: batch.markers,
        })
    })
    .await
    .unwrap_or_else(|e| Err(format!("poll join error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_utils::BackgroundPaths;
    use rusqlite::OptionalExtension;

    fn marker_path(db: &Path) -> PathBuf {
        let mut s = db.as_os_str().to_owned();
        s.push(".migration-marker");
        PathBuf::from(s)
    }

    fn running_cutoff() -> String {
        memcore::time_compat::rfc3339_compat(
            jiff::Timestamp::now()
                - jiff::SignedDuration::from_secs(crate::foundry_runtime_ops::STUCK_THRESHOLD_SECS),
        )
    }

    /// An unstamped current store with an empty queue, closed, with the
    /// `.migration-marker` that every full open rewrites removed, so a test can
    /// tell whether a full open happened.
    fn empty_store(dir: &Path, name: &str) -> PathBuf {
        let db = dir.join(name);
        drop(MemoryStore::open(db.to_str().expect("utf8 db path")).expect("create fixture db"));
        std::fs::remove_file(marker_path(&db)).expect("remove migration marker");
        db
    }

    fn insert_job(db: &Path, id: &str, status: &str, updated_secs_ago: i64, metadata: &str) {
        let store = MemoryStore::open(db.to_str().expect("utf8 db path")).expect("open fixture");
        let created = memcore::time_compat::millis_z(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(updated_secs_ago + 1),
        );
        let updated = memcore::time_compat::millis_z(
            jiff::Timestamp::now() - jiff::SignedDuration::from_secs(updated_secs_ago),
        );
        store
            .connection()
            .execute(
                "INSERT INTO foundry_jobs (id, kind, lane, status, created_at, updated_at, metadata)
                 VALUES (?1, 'thesis_compaction', 'fast', ?2, ?3, ?4, ?5)",
                rusqlite::params![id, status, created, updated, metadata],
            )
            .expect("insert fixture job");
        drop(store);
        std::fs::remove_file(marker_path(db)).expect("remove migration marker");
    }

    fn status_of(db: &Path, id: &str) -> String {
        let conn = rusqlite::Connection::open(db).expect("open fixture db");
        conn.query_row(
            "SELECT status FROM foundry_jobs WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .expect("read job status")
    }

    fn drain(rx: &mut mpsc::Receiver<FoundryMaintenanceItem>) -> Vec<String> {
        let mut ids = Vec::new();
        while let Ok(item) = rx.try_recv() {
            ids.push(item.job.id);
        }
        ids
    }

    struct PollRig {
        _tmp: tempfile::TempDir,
        db: PathBuf,
        target: WorkerTarget,
        tx: mpsc::Sender<FoundryMaintenanceItem>,
        rx: mpsc::Receiver<FoundryMaintenanceItem>,
        ledger: InjectionLedger,
    }

    impl PollRig {
        fn new(window: Duration) -> Self {
            Self::with_capacity(window, 16)
        }

        fn with_capacity(window: Duration, capacity: usize) -> Self {
            let tmp = tempfile::tempdir().expect("tmp");
            let db = empty_store(tmp.path(), "poll.db");
            let (tx, rx) = mpsc::channel(capacity);
            let target = WorkerTarget {
                binding: BackgroundRound::load(&tmp.path().join("manifest.json"))
                    .unwrap()
                    .configured(&db)
                    .unwrap(),
                label: "test".into(),
                route: Route::Global,
            };
            Self {
                target,
                _tmp: tmp,
                db,
                tx,
                rx,
                ledger: InjectionLedger::new(window),
            }
        }

        async fn poll(&mut self) -> PollOutcome {
            run_one_poll(&self.target, &self.tx, &mut self.ledger).await
        }
    }

    fn role_stamp(path: &Path) -> Option<String> {
        let conn = rusqlite::Connection::open(path).expect("open fixture db");
        conn.query_row(
            "SELECT value_json FROM hard_state WHERE namespace = ?1 AND key = ?2",
            rusqlite::params![
                memcore::db::store_profile::STORE_IDENTITY_NAMESPACE,
                memcore::db::store_profile::STORE_ROLE_KEY
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .expect("read role stamp")
    }

    /// The poll open must confer no store identity: an unstamped DB stays
    /// unstamped. Red on the pre-fix code, where the scope_hint label
    /// (`project:<name>`) became the store's write-once role stamp.
    #[test]
    fn scheduler_poll_open_confers_no_store_role() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = tmp.path().join("poll-unstamped.db");
        let db_str = db.to_str().expect("utf8 db path");
        drop(MemoryStore::open(db_str).expect("create unstamped fixture db"));
        assert_eq!(role_stamp(&db), None, "fixture must start unstamped");

        drop(open_poll_store(db_str).expect("poll open must succeed"));

        assert_eq!(
            role_stamp(&db),
            None,
            "the scheduler poll must not stamp a store identity"
        );
    }

    /// A DB already carrying the legacy `project:<name>` stamp (stamped by
    /// the pre-fix poll) must keep opening for the poll: conferring nothing
    /// means the store's own stamp answers without conflict.
    #[test]
    fn scheduler_poll_open_reads_a_legacy_scope_stamped_db() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = tmp.path().join("poll-legacy-stamped.db");
        let db_str = db.to_str().expect("utf8 db path");
        drop(
            MemoryStore::open_with_label(db_str, "project:legacy-poll-proj")
                .expect("stamp fixture db the way the pre-fix poll did"),
        );
        assert!(
            role_stamp(&db).is_some_and(|stamp| stamp.contains("project:legacy-poll-proj")),
            "fixture must carry the legacy scope stamp"
        );

        drop(open_poll_store(db_str).expect("poll open must succeed"));

        assert!(
            role_stamp(&db).is_some_and(|stamp| stamp.contains("project:legacy-poll-proj")),
            "the poll must neither rewrite nor erase the existing stamp"
        );
    }

    /// The read-only probe confers no identity and writes nothing: no role
    /// stamp, no `.migration-marker` rewrite, and the main file is
    /// byte-identical afterwards.
    #[test]
    fn scheduler_poll_probe_confers_no_store_role_and_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = empty_store(tmp.path(), "probe-unstamped.db");
        assert_eq!(role_stamp(&db), None, "fixture must start unstamped");
        let before = std::fs::read(&db).expect("read db bytes");

        let probe = probe_poll_store(
            &BackgroundPaths::new(tmp.path()).unwrap().db(&db).unwrap(),
            None,
            &running_cutoff(),
            jiff::Timestamp::now(),
        )
        .expect("probe must succeed");

        assert_eq!(probe, FoundryPendingProbe::default());
        assert_eq!(
            role_stamp(&db),
            None,
            "the probe must not stamp a store identity"
        );
        assert!(
            !marker_path(&db).exists(),
            "the probe must not run schema init (which rewrites the marker)"
        );
        assert_eq!(std::fs::read(&db).expect("reread db bytes"), before);
    }

    /// Like the poll open, the probe reads a DB carrying the legacy
    /// `project:<name>` stamp without conflict and leaves the stamp alone.
    #[test]
    fn scheduler_poll_probe_reads_a_legacy_scope_stamped_db() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db = tmp.path().join("probe-legacy-stamped.db");
        let db_str = db.to_str().expect("utf8 db path");
        drop(
            MemoryStore::open_with_label(db_str, "project:legacy-poll-proj")
                .expect("stamp fixture db the way the pre-fix poll did"),
        );

        probe_poll_store(
            &BackgroundPaths::new(tmp.path()).unwrap().db(&db).unwrap(),
            None,
            &running_cutoff(),
            jiff::Timestamp::now(),
        )
        .expect("probe must succeed");

        assert!(
            role_stamp(&db).is_some_and(|stamp| stamp.contains("project:legacy-poll-proj")),
            "the probe must neither rewrite nor erase the existing stamp"
        );
    }

    /// Neither the probe nor the poll creates a DB that is not there.
    #[tokio::test]
    async fn scheduler_poll_never_creates_a_missing_db() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        let missing = rig.db.clone();
        std::fs::remove_file(&missing).expect("remove discovered fixture");

        assert!(probe_poll_store(
            &rig.target.binding.db,
            None,
            &running_cutoff(),
            jiff::Timestamp::now()
        )
        .is_err());
        assert!(!missing.exists(), "the probe must not create the DB");

        assert_eq!(rig.poll().await, PollOutcome::Error);
        assert!(!missing.exists(), "the poll must not create the DB");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn full_poll_rechecks_sidecars_after_discovery() {
        let rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "retry", "failed", 3600, "{}");
        let sandbox = rig
            ._tmp
            .path()
            .join("runs/poke_20261207T103055Z_deadbeef/sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let sidecar = rig.db.with_extension("db-journal");
        let protected_journal = sandbox.join("journal");
        std::fs::write(&protected_journal, b"").unwrap();
        std::os::unix::fs::symlink(&protected_journal, &sidecar).unwrap();

        let result = load_pending_full(&rig.target, running_cutoff(), 1, &rig.ledger).await;
        assert!(matches!(result, Err(error) if error.starts_with("refusing ")));
        assert!(!marker_path(&rig.db).exists());
        std::fs::remove_file(sidecar).unwrap();
        assert_eq!(status_of(&rig.db, "retry"), "failed");
    }

    #[tokio::test]
    async fn foundry_retry_sweep_rechecks_write_policy_before_full_open() {
        let rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "retry", "failed", 3600, "{}");
        let probe = probe_poll_store(
            &rig.target.binding.db,
            None,
            &running_cutoff(),
            jiff::Timestamp::now(),
        )
        .unwrap();
        assert!(probe.retry_sweep_due);

        let mut record = super::super::tests::entry(DbRole::Agent, "agent");
        record.path = rig.db.display().to_string();
        record.allow_write = false;
        let mut policy = crate::manifest::Manifest::empty();
        policy.dbs.push(record);
        policy.save(&rig._tmp.path().join("manifest.json")).unwrap();

        let result = load_pending_full(&rig.target, running_cutoff(), 1, &rig.ledger).await;
        assert!(result.is_err());
        assert!(
            !marker_path(&rig.db).exists(),
            "denial must precede the full open"
        );
        assert_eq!(status_of(&rig.db, "retry"), "failed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_foundry_queue_refuses_name_rebound_after_enqueue() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        let home = rig._tmp.path();
        let alias = home
            .join("projects/tasks")
            .join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&rig.db, &alias).unwrap();
        let replacement = empty_store(home, "replacement.db");
        insert_job(&rig.db, "queued", "queued", 0, "{}");
        insert_job(&replacement, "queued", "queued", 0, "{}");
        let server = crate::MemoryServer::new_isolated_with_home_for_test(
            home.join("global.db"),
            None,
            home.to_owned(),
        )
        .unwrap();
        rig.target.binding = BackgroundRound::load(&home.join("manifest.json"))
            .unwrap()
            .named("tasks")
            .unwrap()
            .unwrap();
        rig.target.route = Route::NamedProject("tasks".into());
        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        let item = rig.rx.try_recv().expect("scheduler queued original job");
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        let result = crate::foundry_runtime_ops::with_foundry_store(&server, &item, |store| {
            store
                .connection()
                .execute(
                    "UPDATE foundry_jobs SET status='running' WHERE id='queued'",
                    [],
                )
                .map_err(|e| e.to_string())
        });
        assert!(result.is_err(), "rebound source admitted a write");
        assert_eq!(status_of(&replacement, "queued"), "queued");
        assert_eq!(status_of(&rig.db, "queued"), "queued");
        assert!(
            !marker_path(&replacement).exists(),
            "refusal must precede write-open"
        );
    }

    /// An empty queue is answered by the probe alone: no full open, so no
    /// startup lock, no schema init and no marker rewrite.
    #[tokio::test]
    async fn empty_queue_poll_takes_no_full_open() {
        let mut rig = PollRig::new(REINJECT_WINDOW);

        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);

        assert!(!marker_path(&rig.db).exists(), "no full open may happen");
        assert!(drain(&mut rig.rx).is_empty());
    }

    /// A queued job is sent once, then not again while it is unchanged and
    /// inside the window. The later polls still count it as pending.
    #[tokio::test]
    async fn an_unchanged_queued_job_is_not_resent_within_the_window() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "q1", "queued", 0, "{}");

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["q1"]);

        std::fs::remove_file(marker_path(&rig.db)).expect("remove marker after full open");
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert!(drain(&mut rig.rx).is_empty(), "no duplicate sends");
        assert!(!marker_path(&rig.db).exists(), "no full open for sent jobs");
        // Re-anchored from the removed `last_pending_count` counter: the row
        // stays pending in the live DB; the poller only suppresses the resend.
        assert_eq!(status_of(&rig.db, "q1"), "queued");
    }

    #[tokio::test]
    async fn bounded_batches_advance_past_already_injected_pending_heads() {
        let mut rig = PollRig::with_capacity(REINJECT_WINDOW, 2);
        for index in 0..5 {
            insert_job(&rig.db, &format!("q{index}"), "queued", 100 - index, "{}");
        }

        for expected in [vec!["q0", "q1"], vec!["q2", "q3"], vec!["q4"]] {
            assert_eq!(rig.poll().await, PollOutcome::FullOpen);
            assert_eq!(
                drain(&mut rig.rx),
                expected,
                "FIFO after filtering sent rows"
            );
        }
        assert_eq!(
            rig.ledger.sent.len(),
            5,
            "unselected pending markers must survive"
        );
        for index in 0..5 {
            assert_eq!(status_of(&rig.db, &format!("q{index}")), "queued");
        }
        std::fs::remove_file(marker_path(&rig.db)).expect("remove marker after batches");
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert!(drain(&mut rig.rx).is_empty());
        assert!(!marker_path(&rig.db).exists());
    }

    #[tokio::test]
    async fn a_full_channel_skips_hydration_but_still_sweeps_due_retries() {
        let mut rig = PollRig::with_capacity(REINJECT_WINDOW, 2);
        insert_job(&rig.db, "q0", "queued", 60, "{}");
        insert_job(&rig.db, "q1", "queued", 50, "{}");
        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(rig.tx.capacity(), 0);

        insert_job(&rig.db, "tail", "queued", 40, "{}");
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert!(
            !marker_path(&rig.db).exists(),
            "full channel needs no full open"
        );

        insert_job(&rig.db, "retry", "failed", 3600, "{}");
        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(status_of(&rig.db, "retry"), "queued");
        assert_eq!(
            rig.ledger.sent.len(),
            2,
            "unsent retries must not enter the ledger"
        );
        assert_eq!(drain(&mut rig.rx), vec!["q0", "q1"]);

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["retry", "tail"]);
        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
    }

    /// The fallback poll stays a safety net: once the window has passed, a job
    /// that is still pending is sent again.
    #[tokio::test]
    async fn a_still_pending_job_is_resent_after_the_window() {
        let mut rig = PollRig::new(Duration::from_millis(20));
        insert_job(&rig.db, "q1", "queued", 0, "{}");

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["q1"]);
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["q1"]);
    }

    /// A pending row whose state moved (here `updated_at`, as a retry requeue
    /// or a cross-process write does) is new work and is sent at once.
    #[tokio::test]
    async fn a_changed_pending_row_is_resent_within_the_window() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "q1", "queued", 0, "{}");
        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["q1"]);

        let conn = rusqlite::Connection::open(&rig.db).expect("open fixture db");
        conn.execute(
            "UPDATE foundry_jobs SET updated_at = ?1 WHERE id = 'q1'",
            rusqlite::params![memcore::time_compat::micros_z(jiff::Timestamp::now())],
        )
        .expect("touch job");
        drop(conn);

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["q1"]);
    }

    /// A stale `running` row (left behind by a crash) is discovered by the
    /// poll and sent.
    #[tokio::test]
    async fn a_stale_running_job_is_sent() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        let stale = crate::foundry_runtime_ops::STUCK_THRESHOLD_SECS + 60;
        insert_job(&rig.db, "r1", "running", stale, "{}");
        insert_job(&rig.db, "r2", "running", 0, "{}");

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(drain(&mut rig.rx), vec!["r1"]);
    }

    /// A failed job whose backoff has elapsed needs the retry sweep, which
    /// writes, so the poll takes the full open; the sweep requeues the job and
    /// the poll sends it.
    #[tokio::test]
    async fn a_due_retry_sweep_takes_the_full_open() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "f1", "failed", 3600, "{}");

        assert_eq!(rig.poll().await, PollOutcome::FullOpen);
        assert_eq!(status_of(&rig.db, "f1"), "queued");
        assert_eq!(drain(&mut rig.rx), vec!["f1"]);
    }

    /// A failed job still in backoff needs nothing: probe only, no write.
    #[tokio::test]
    async fn a_failed_job_in_backoff_needs_no_full_open() {
        let mut rig = PollRig::new(REINJECT_WINDOW);
        insert_job(&rig.db, "f1", "failed", 0, "{}");

        assert_eq!(rig.poll().await, PollOutcome::ProbeOnly);
        assert_eq!(status_of(&rig.db, "f1"), "failed");
        assert!(!marker_path(&rig.db).exists());
    }
}
