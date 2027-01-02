//! Destination-local execution supervision and truthful lifecycle receipts
//! for v1 Git jobs and v2 workspace snapshots.

mod workspace;
pub(super) use workspace::spawn_admitted_workspace_run;

use super::admission::Connection;
use super::config::{open_verified_command_file, DestinationPolicy, GatewayConfig};
use super::profile::{GitJob, JobKind, StaticContext};
#[cfg(windows)]
use super::windows::{validate_recovery_run_root, JobChild as Child, Launch, Worker};
use crate::dispatch_ops::{run_remote_native_review, RemoteNativeReviewOutcome};
use crate::MemoryServer;
use memcore::db::a2a::{
    record_remote_task_cleanup, record_remote_task_started, record_remote_task_terminal,
    A2aTransitionActor, RemoteTask, RemoteTerminalOutcome,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(not(windows))]
use tokio::io::AsyncReadExt;
#[cfg(not(windows))]
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::{watch, OwnedRwLockReadGuard, RwLock};
use tokio::task::JoinHandle;

const LOG_TARGET: &str = "tachi::remote_a2a";
pub(super) const MAX_ADAPTER_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_VERIFY_ENTRYPOINT_BYTES: u64 = 64 * 1024 * 1024;
const MACOS_IPC_BROKERS: &str = r#"(deny appleevent-send)(deny mach-lookup)(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo") (global-name "com.apple.FSEvents") (global-name "com.apple.trustd.agent"))"#;
#[cfg(unix)]
const KILL_GRACE_MS: u64 = 300;
#[cfg(unix)]
const PGID_REAP_POLL_MS: u64 = 25;
#[cfg(not(windows))]
const PGID_REAP_TIMEOUT_MS: u64 = 2_000;
const WORKTREE_ADD_TIMEOUT_SECS: u32 = 15;
const STDOUT_DRAIN_TIMEOUT_SECS: u64 = 2;
const LEASE_SAFETY_MARGIN_SECS: i64 = 2;
const DEFAULT_EXECUTION_TIMEOUT_SECS: u32 = 300;

#[cfg(unix)]
type ProcessGroupId = libc::pid_t;
#[cfg(not(unix))]
type ProcessGroupId = i32;

/// Tracks active destination runs so `CancelTask` signals the live supervisor
/// immediately and gateway shutdown drains child process groups cleanly.
#[derive(Default)]
pub(super) struct RemoteRunRegistry {
    closed: AtomicBool,
    admission_gate: Arc<RwLock<()>>,
    active: Mutex<HashMap<String, watch::Sender<bool>>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl RemoteRunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn begin_admission(&self) -> Option<OwnedRwLockReadGuard<()>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.admission_gate.clone().read_owned().await;
        (!self.closed.load(Ordering::Acquire)).then_some(guard)
    }

    pub fn register(&self, envelope_id: &str) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.insert(envelope_id.to_string(), tx);
        rx
    }

    pub fn signal_cancel(&self, envelope_id: &str) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = active.get(envelope_id) {
            let _ = tx.send(true);
        }
    }

    fn unregister(&self, envelope_id: &str) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(envelope_id);
    }

    fn track(&self, handle: JoinHandle<()>) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let _admission = self.admission_gate.write().await;
        {
            let active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for tx in active.values() {
                let _ = tx.send(true);
            }
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

fn pgid_dir(config: &GatewayConfig) -> PathBuf {
    config.canonical_home.join("run-pgids")
}

fn pgid_file(config: &GatewayConfig, local_run_id: &str) -> PathBuf {
    pgid_dir(config).join(format!("{local_run_id}.json"))
}

fn write_pgid_marker(
    config: &GatewayConfig,
    local_run_id: &str,
    run_root: &Path,
    mut payload: Value,
) -> Result<(), String> {
    #[cfg(windows)]
    let root = run_root.to_str().ok_or("invalid execution root encoding")?;
    #[cfg(not(windows))]
    let root = run_root.to_string_lossy();
    payload["run_root"] = json!(root);
    let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        super::windows::write_marker(&config.canonical_home, local_run_id, &bytes)
    }
    #[cfg(not(windows))]
    {
        create_private_dir(&pgid_dir(config))?;
        crate::utils::write_owner_only_file_atomic(&pgid_file(config, local_run_id), &bytes)
    }
}

fn remove_pgid_marker(config: &GatewayConfig, local_run_id: &str) {
    let _ = std::fs::remove_file(pgid_file(config, local_run_id));
}

#[cfg(target_os = "macos")]
fn current_boot_id() -> Result<String, String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut boot: libc::timeval = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&boot);
    // SAFETY: mib and boot are valid buffers of the specified lengths.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            (&mut boot as *mut libc::timeval).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(format!(
            "cannot read kernel boot time: {}",
            std::io::Error::last_os_error()
        ));
    }
    if len != std::mem::size_of_val(&boot) {
        return Err("kernel boot time has an unexpected size".into());
    }
    Ok(format!("{}:{}", boot.tv_sec, boot.tv_usec))
}

#[cfg(target_os = "linux")]
fn current_boot_id() -> Result<String, String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|err| format!("cannot read kernel boot ID: {err}"))?;
    let boot = boot.trim();
    if boot.is_empty() {
        return Err("kernel boot ID is empty".into());
    }
    Ok(boot.to_owned())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn current_boot_id() -> Result<String, String> {
    Err("kernel boot identity is unavailable".into())
}

#[cfg(target_os = "macos")]
fn process_start_token(pid: libc::pid_t) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let len = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: info is a writable proc_bsdinfo buffer of length len.
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            len,
        )
    };
    (result == len).then(|| format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "linux")]
fn process_start_token(pid: libc::pid_t) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    Some(fields.split_whitespace().nth(19)?.to_owned())
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn process_start_token(_pid: libc::pid_t) -> Option<String> {
    None
}

#[cfg(not(windows))]
fn mark_spawning(
    config: &GatewayConfig,
    run_id: &str,
    run_root: &Path,
    boot_id: &str,
) -> Result<(), String> {
    write_pgid_marker(
        config,
        run_id,
        run_root,
        json!({"state": "spawning", "boot_id": boot_id}),
    )
}

#[cfg(not(windows))]
fn mark_running(
    config: &GatewayConfig,
    run_id: &str,
    run_root: &Path,
    pid: Option<u32>,
    boot_id: &str,
) -> Result<(), &'static str> {
    #[cfg(unix)]
    {
        let pgid = pid.ok_or("process_identity_unavailable")? as libc::pid_t;
        // macOS can stop reporting the start time as soon as the leader exits.
        // Keep the PGID so recovery can still check ESRCH without sending a signal.
        let token = process_start_token(pgid);
        write_pgid_marker(
            config,
            run_id,
            run_root,
            json!({"state": "running", "pgid": pgid, "boot_id": boot_id, "leader_start_token": token}),
        )
        .map_err(|_| "process_identity_unavailable")
    }
    #[cfg(not(unix))]
    {
        let _ = (config, run_id, run_root, pid, boot_id);
        Err("process_identity_unavailable")
    }
}

#[cfg(unix)]
fn process_group_is_gone(pgid: libc::pid_t) -> bool {
    // SAFETY: killpg(pgid, 0) checks whether any process remains in pgid.
    unsafe {
        libc::killpg(pgid, 0) != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(unix)]
fn kill_and_confirm_pgid_gone_blocking(pgid: libc::pid_t, leader_token: Option<&str>) -> bool {
    let my_pgid = unsafe { libc::getpgid(0) };
    if pgid <= 1 || pgid == my_pgid {
        return false;
    }
    if process_group_is_gone(pgid) {
        return true;
    }
    if !process_start_token(pgid).is_some_and(|token| leader_token == Some(token.as_str())) {
        return false;
    }
    // SAFETY: pgid is a dedicated worker process group distinct from our own.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(PGID_REAP_TIMEOUT_MS);
    while std::time::Instant::now() < deadline {
        if process_group_is_gone(pgid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(PGID_REAP_POLL_MS));
    }
    process_group_is_gone(pgid)
}

#[derive(serde::Deserialize)]
struct RunPgidMarker {
    state: String,
    run_root: Option<PathBuf>,
    #[cfg(windows)]
    job_name: Option<String>,
    #[cfg(windows)]
    pid: Option<u32>,
    #[cfg(windows)]
    creation_filetime: Option<u64>,
    #[cfg(not(windows))]
    pgid: Option<i32>,
    boot_id: Option<String>,
    #[cfg(unix)]
    leader_start_token: Option<String>,
}

#[cfg(not(windows))]
fn recover_process_group(marker: &RunPgidMarker, boot_id: &str) -> Result<(), String> {
    if marker
        .boot_id
        .as_deref()
        .is_some_and(|recorded| recorded != boot_id)
    {
        return Ok(());
    }
    let pgid = marker
        .pgid
        .filter(|pgid| *pgid > 1)
        .ok_or("crashed mid-spawn without a verifiable PGID")?;
    #[cfg(unix)]
    {
        if process_group_is_gone(pgid) {
            return Ok(());
        }
        if marker.boot_id.as_deref() != Some(boot_id) {
            return Err(format!(
                "process group {pgid} has no recorded boot identity"
            ));
        }
        if kill_and_confirm_pgid_gone_blocking(pgid, marker.leader_start_token.as_deref()) {
            return Ok(());
        }
    }
    Err(format!(
        "process group {pgid} could not be authenticated and confirmed gone"
    ))
}

#[cfg(not(windows))]
fn validate_recovery_run_root(
    config: &GatewayConfig,
    local_run_id: &str,
    run_root: &Path,
) -> Result<(), String> {
    let invalid = || format!("invalid recovery run_root for {local_run_id}");
    if !run_root.is_absolute()
        || run_root.file_name() != Some(OsStr::new(local_run_id))
        || run_root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid());
    }
    // A run can have crashed before its root was created or after it was removed.
    // Check the deepest existing ancestor and reject any intervening symlink.
    for ancestor in run_root.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                if ancestor.canonicalize().map_err(|_| invalid())? != ancestor {
                    return Err(invalid());
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(invalid()),
        }
    }
    let overlaps = |other: &Path| {
        !other.as_os_str().is_empty()
            && (run_root.starts_with(other) || other.starts_with(run_root))
    };
    if overlaps(&config.canonical_home)
        || overlaps(&config.canonical_private_key)
        || overlaps(&config.canonical_config_path)
        || config.canonical_origin_db.as_deref().is_some_and(overlaps)
        || config
            .destinations
            .iter()
            .any(|dest| overlaps(&dest.canonical_repo_root))
        || config
            .workspaces
            .iter()
            .any(|workspace| overlaps(&workspace.canonical_root))
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
fn recover_windows_job(run_id: &str, marker: &RunPgidMarker) -> Result<(), String> {
    if let Some(epoch) = marker.boot_id.as_deref() {
        let parsed = uuid::Uuid::parse_str(epoch).map_err(|_| "invalid Windows boot epoch")?;
        if parsed.is_nil() || parsed.to_string() != epoch {
            return Err("invalid Windows boot epoch".into());
        }
        if epoch != super::windows::boot_id().map_err(|e| e.to_string())? {
            return Ok(());
        }
    }
    if marker.state == "running" && (marker.pid.is_none() || marker.creation_filetime.is_none()) {
        return Err(format!("missing process identity for {run_id}"));
    }
    super::windows::recover_job(
        run_id,
        marker
            .job_name
            .as_deref()
            .ok_or("missing remote job name")?,
        marker.pid,
        marker.creation_filetime,
    )
    .map_err(|e| e.to_string())
}

#[cfg(windows)]
fn recovery_markers(
    server: &MemoryServer,
    config: &GatewayConfig,
) -> Result<std::collections::BTreeSet<String>, String> {
    if config.worker_runs_dir.is_some() && config.canonical_worker_runs_dir.is_none() {
        return Err("unverified Windows worker_runs_dir".into());
    }
    let ids = super::windows::marker_ids(&pgid_dir(config))?;
    // Include canceled runs and previous gateway identities. A missing marker
    // for any started run must never be mistaken for an admit-only request.
    server.with_global_store_read(|store| {
        let mut stmt = store.connection().prepare(
            "SELECT r.local_run_id FROM a2a_remote_runs r
             WHERE r.lifecycle_state='started'
                OR ((r.lifecycle_state IN ('admitted','cancel_requested') OR r.cleanup_state='pending')
                    AND (r.external_ref IS NOT NULL OR EXISTS(
                        SELECT 1 FROM a2a_delivery_receipts d
                        WHERE d.envelope_id=r.envelope_id AND d.state='remote_started'
                    )))"
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| e.to_string())?;
        for row in rows {
            let id = row.map_err(|e| e.to_string())?;
            if !ids.contains(&id) {
                return Err(format!("missing recovery marker for started run {id}"));
            }
        }
        Ok(())
    })?;
    Ok(ids)
}

/// On gateway startup, verify any previously spawned worker process group is
/// dead before failing non-terminal runs or sweeping pending workspace cleanups.
/// Never relaunches an orphaned run and never releases a slot while an old
/// worker process group is still alive.
pub(super) fn recover_orphaned_gateway_runs(
    server: &MemoryServer,
    config: &GatewayConfig,
    gateway_actor: &A2aTransitionActor,
) -> Result<(), String> {
    #[cfg(windows)]
    let ids = recovery_markers(server, config)?;
    #[cfg(windows)]
    if ids.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    let markers = Some(serde_json::to_string(&ids).map_err(|e| e.to_string())?);
    #[cfg(not(windows))]
    let markers: Option<String> = None;
    struct Orphan {
        envelope_id: String,
        local_run_id: String,
        repository: Option<String>,
        lifecycle_state: String,
        cleanup_state: String,
        workspace_id: Option<String>,
        enrollment_revision: Option<i64>,
        applying: bool,
        started: bool,
    }
    let candidates =
        server.with_global_store_read(|store| {
            let mut stmt = store
                .connection()
                .prepare(
                    "SELECT r.envelope_id, r.local_run_id, r.repository, r.lifecycle_state, r.cleanup_state,
                            r.workspace_id, r.enrollment_revision, r.apply_state IS 'applying',
                            EXISTS(SELECT 1 FROM a2a_delivery_receipts d WHERE d.envelope_id=r.envelope_id AND d.state='remote_started')
                     FROM a2a_remote_runs r
                     JOIN a2a_envelopes e ON e.envelope_id = r.envelope_id
                     WHERE e.recipient_agent_identity_id = ?1 AND e.kind IN ('tachi.remote_job/v1','tachi.remote_job/v2')
                       AND ((?2 IS NULL AND (r.lifecycle_state IN ('admitted', 'started', 'cancel_requested')
                            OR r.cleanup_state = 'pending'))
                            OR r.local_run_id IN (SELECT value FROM json_each(?2)))
                     ORDER BY r.admitted_at, r.envelope_id",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![gateway_actor.agent_identity_id, markers], |row| {
                    Ok(Orphan {
                        envelope_id: row.get(0)?, local_run_id: row.get(1)?, repository: row.get(2)?,
                        lifecycle_state: row.get(3)?, cleanup_state: row.get(4)?, workspace_id:row.get(5)?,
                        enrollment_revision:row.get(6)?, applying:row.get(7)?, started:row.get(8)?,
                    })
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            Ok(rows)
        })?;

    #[cfg(windows)]
    if candidates.len() != ids.len() {
        return Err("orphaned execution marker without matching gateway run".into());
    }
    for Orphan {
        envelope_id,
        local_run_id,
        repository,
        lifecycle_state,
        cleanup_state,
        workspace_id,
        enrollment_revision,
        applying,
        started,
    } in candidates
    {
        let marker_path = pgid_file(config, &local_run_id);
        #[cfg(windows)]
        let raw = super::windows::read_marker(&marker_path)?;
        #[cfg(not(windows))]
        let raw = match std::fs::read(&marker_path) {
            Ok(raw) => raw,
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && !started
                    && !applying
                    && lifecycle_state != "started" =>
            {
                continue
            }
            Err(err) => {
                return Err(format!(
                    "cannot read recovery marker for {lifecycle_state} run {local_run_id}: {err}"
                ))
            }
        };
        let run_root = {
            let marker: RunPgidMarker = serde_json::from_slice(&raw)
                .map_err(|_| format!("unreadable orphaned run pgid marker for {local_run_id}"))?;
            let run_root = marker
                .run_root
                .as_ref()
                .ok_or_else(|| format!("missing recovery run_root for {local_run_id}"))?;
            validate_recovery_run_root(config, &local_run_id, run_root)?;
            match marker.state.as_str() {
                "admitted_for_execution" if started || lifecycle_state == "started" => {
                    return Err(format!(
                        "started run {local_run_id} has no process identity"
                    ));
                }
                "admitted_for_execution" | "reaped" | "terminal_persist_failed" => {}
                "spawning" | "running" => {
                    #[cfg(windows)]
                    let result = recover_windows_job(&local_run_id, &marker);
                    #[cfg(not(windows))]
                    let result = current_boot_id()
                        .and_then(|boot_id| recover_process_group(&marker, &boot_id));
                    result.map_err(|err| {
                        format!("orphaned run {local_run_id}: {err}; refusing to free slot or delete worktree")
                    })?;
                    write_pgid_marker(config, &local_run_id, run_root, json!({"state": "reaped"}))?;
                }
                _ => return Err(format!("unknown recovery marker state for {local_run_id}")),
            }
            run_root.clone()
        };
        #[cfg(windows)]
        // Pin every ancestor through cleanup. The worker may have modified
        // its own tree while it was being terminated, so inspect it again.
        let _parent = validate_recovery_run_root(config, &local_run_id, &run_root)?;

        if matches!(
            lifecycle_state.as_str(),
            "admitted" | "started" | "cancel_requested"
        ) {
            if applying {
                let policy = config
                    .workspaces
                    .iter()
                    .find(|policy| {
                        Some(policy.workspace_id.as_str()) == workspace_id.as_deref()
                            && Some(policy.enrollment_revision as i64) == enrollment_revision
                    })
                    .ok_or("missing original workspace enrollment during apply recovery")?;
                workspace::rollback(policy, &run_root).map_err(|e| {
                    format!("cannot restore interrupted workspace run {local_run_id}: {e}")
                })?;
            }
            server.with_global_store(|store| {
                record_remote_task_terminal(
                    store.connection(),
                    gateway_actor,
                    &envelope_id,
                    RemoteTerminalOutcome::Failed,
                    None,
                    Some("gateway_restarted_run_orphaned"),
                    None,
                )
                .map_err(|e| e.to_string())
            })?;
        }

        if cleanup_state == "pending" {
            let dest = config
                .destinations
                .iter()
                .find(|d| Some(&d.repository) == repository.as_ref());
            let cleanup_err = cleanup_run_workspace(dest, &run_root).err();
            server.with_global_store(|store| {
                record_remote_task_cleanup(
                    store.connection(),
                    gateway_actor,
                    &envelope_id,
                    cleanup_err.is_none(),
                    cleanup_err,
                )
                .map_err(|e| e.to_string())
            })?;
        }
        remove_pgid_marker(config, &local_run_id);
    }
    Ok(())
}

struct AdmittedJobSnapshot {
    envelope_id: String,
    local_run_id: String,
    local_claim_id: String,
    repository: String,
    head_sha: String,
    job: JobKind,
    pull_request: Option<u32>,
    question: Option<String>,
    context: Option<StaticContext>,
    policy_profile: String,
}

pub(super) fn has_execution_marker(config: &GatewayConfig, local_run_id: &str) -> bool {
    // An unreadable marker cannot authorize reclaiming an admission.
    pgid_file(config, local_run_id).try_exists().unwrap_or(true)
}

pub(super) fn reconcile_unmarked_admitted_runs(
    conn: &rusqlite::Connection,
    config: &GatewayConfig,
    gateway_actor: &A2aTransitionActor,
) -> Result<(), memcore::MemoryError> {
    let mut stmt = conn.prepare(
        "SELECT r.envelope_id, r.local_run_id
         FROM a2a_remote_runs r
         JOIN a2a_envelopes e ON e.envelope_id = r.envelope_id
         WHERE e.recipient_agent_identity_id = ?1
           AND r.lifecycle_state IN ('admitted', 'cancel_requested')
         ORDER BY r.admitted_at, r.envelope_id",
    )?;
    let rows = stmt
        .query_map([&gateway_actor.agent_identity_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for (envelope_id, local_run_id) in rows {
        if !has_execution_marker(config, &local_run_id) {
            let _ = memcore::db::a2a::reconcile_remote_run_if_expired(
                conn,
                gateway_actor,
                &envelope_id,
            )?;
        }
    }
    Ok(())
}

pub(super) fn mark_admitted_for_execution(
    config: &GatewayConfig,
    task: &RemoteTask,
) -> Result<(), memcore::MemoryError> {
    let run = task.run.as_ref().ok_or_else(|| {
        memcore::MemoryError::Internal("admitted execution is missing its run".into())
    })?;
    write_pgid_marker(
        config,
        &run.local_run_id,
        &remote_run_root(config, &run.local_run_id),
        json!({"state": "admitted_for_execution"}),
    )
    .map_err(memcore::MemoryError::Internal)
}

pub(super) fn spawn_admitted_run(connection: &Connection, task: &RemoteTask, job: &GitJob) {
    let Some(run) = task.run.as_ref() else {
        return;
    };
    let Some(dest) = connection
        .config
        .destinations
        .iter()
        .find(|d| d.repository == job.repository && d.allowed_jobs.contains(&job.job))
        .cloned()
    else {
        return;
    };
    let snapshot = AdmittedJobSnapshot {
        envelope_id: task.envelope.envelope_id.clone(),
        local_run_id: run.local_run_id.clone(),
        local_claim_id: run.local_claim_id.clone(),
        repository: job.repository.clone(),
        head_sha: job.head_sha.clone(),
        job: job.job,
        pull_request: job.pull_request,
        question: job.question.clone(),
        context: job.context.clone(),
        policy_profile: run.policy_profile.clone(),
    };
    let cancel_rx = connection.run_registry.register(&snapshot.envelope_id);
    let server = connection.server.clone();
    let config = connection.config.clone();
    let gateway_actor = connection.gateway_actor.clone();
    let registry = connection.run_registry.clone();
    let handle = tokio::spawn(async move {
        let envelope_id = snapshot.envelope_id.clone();
        execute_supervised_run(server, config, gateway_actor, dest, snapshot, cancel_rx).await;
        registry.unregister(&envelope_id);
    });
    connection.run_registry.track(handle);
}

fn remote_run_root(config: &GatewayConfig, local_run_id: &str) -> PathBuf {
    config
        .canonical_worker_runs_dir
        .as_deref()
        .unwrap_or(&config.canonical_home)
        .join(local_run_id)
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("create dir {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod 0700 {}: {e}", path.display()))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct ExecutionDeadline {
    monotonic: tokio::time::Instant,
    wall_deadline: jiff::Timestamp,
}

impl ExecutionDeadline {
    fn effective_deadline(lease: jiff::Timestamp, configured_secs: u32) -> Self {
        let start = tokio::time::Instant::now();
        let now = jiff::Timestamp::now();
        let wall_deadline = (lease - jiff::SignedDuration::from_secs(LEASE_SAFETY_MARGIN_SECS))
            .min(now + jiff::SignedDuration::from_secs(i64::from(configured_secs)));
        Self {
            monotonic: start
                + Duration::try_from(now.duration_until(wall_deadline)).unwrap_or_default(),
            wall_deadline,
        }
    }

    fn cap(self, seconds: u32) -> Self {
        Self {
            monotonic: self
                .monotonic
                .min(tokio::time::Instant::now() + Duration::from_secs(u64::from(seconds))),
            wall_deadline: self
                .wall_deadline
                .min(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(i64::from(seconds))),
        }
    }

    fn expired(self) -> bool {
        jiff::Timestamp::now() >= self.wall_deadline
            || tokio::time::Instant::now() >= self.monotonic
    }

    // Monotonic clocks can pause across suspend. Never wait longer than one
    // awake second before checking the absolute lease and runtime again.
    async fn wait(self) {
        loop {
            let now = tokio::time::Instant::now();
            let wall_left =
                Duration::try_from(jiff::Timestamp::now().duration_until(self.wall_deadline))
                    .unwrap_or_default();
            if wall_left.is_zero() || now >= self.monotonic {
                return;
            }
            tokio::time::sleep_until(
                self.monotonic
                    .min(now + wall_left.min(Duration::from_secs(1))),
            )
            .await;
        }
    }
}

struct Workspace {
    worktree: PathBuf,
    runtime_dir: PathBuf,
    #[cfg(windows)]
    worker: Worker,
}

fn prepare_run_dirs(
    run_root: &Path,
    writable_worktree: bool,
) -> Result<Workspace, (&'static str, bool)> {
    const PREPARE_FAILED: (&str, bool) = ("workspace_prepare_failed", true);
    #[cfg(not(windows))]
    let _ = writable_worktree;
    #[cfg(windows)]
    let worker = Worker::prepare(run_root, writable_worktree).map_err(|_| PREPARE_FAILED)?;
    #[cfg(not(windows))]
    if let Some(parent) = run_root.parent() {
        create_private_dir(parent).map_err(|_| PREPARE_FAILED)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(run_root)
            .map_err(|_| PREPARE_FAILED)?;
    }
    let runtime_dir = run_root.join("runtime");
    #[cfg(not(windows))]
    create_private_dir(&runtime_dir).map_err(|_| PREPARE_FAILED)?;
    for sub in [
        "home",
        "tmp",
        "config",
        "cache",
        "data",
        #[cfg(windows)]
        "appdata",
        #[cfg(windows)]
        "localappdata",
    ] {
        create_private_dir(&runtime_dir.join(sub)).map_err(|_| PREPARE_FAILED)?;
    }
    let worktree = run_root.join("worktree");
    Ok(Workspace {
        worktree,
        runtime_dir,
        #[cfg(windows)]
        worker,
    })
}

async fn prepare_isolated_worktree(
    config: &GatewayConfig,
    run_id: &str,
    dest: &DestinationPolicy,
    run_root: &Path,
    head_sha: &str,
    deadline: ExecutionDeadline,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<Workspace, (&'static str, bool)> {
    const PREPARE_FAILED: (&str, bool) = ("workspace_prepare_failed", true);
    let Workspace {
        worktree,
        runtime_dir,
        #[cfg(windows)]
        worker,
    } = prepare_run_dirs(run_root, false)?;
    let (canonical_root, canonical_git_dir) =
        super::config::resolve_pinned_git_dir(&dest.repo_root).map_err(|_| PREPARE_FAILED)?;
    if canonical_root != dest.canonical_repo_root || canonical_git_dir != dest.canonical_git_dir {
        return Err(PREPARE_FAILED);
    }

    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", sanitized_worker_path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .arg("--git-dir")
        .arg(&canonical_git_dir)
        .arg("--work-tree")
        .arg(&canonical_root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.allow=never",
            "-c",
            "submodule.recurse=false",
            "-c",
            "advice.detachedHead=false",
            "worktree",
            "add",
            "--detach",
        ])
        .arg(&worktree)
        .arg(head_sha)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(parent) = canonical_root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    #[cfg(unix)]
    cmd.process_group(0);

    let git_deadline = deadline.cap(WORKTREE_ADD_TIMEOUT_SECS);
    let (mut child, pgid) = spawn_marked(
        config,
        run_id,
        run_root,
        &mut cmd,
        git_deadline,
        cancel_rx,
        #[cfg(windows)]
        Launch::Preparation,
    )
    .await
    .map_err(|(reason, reaped)| {
        (
            match reason {
                "spawn_failed" => "workspace_prepare_failed",
                "execution_timeout" => "workspace_prepare_timeout",
                other => other,
            },
            reaped,
        )
    })?;
    let (exit, reaped) = supervise_child(&mut child, pgid, git_deadline, cancel_rx).await;
    if !reaped {
        return Err(("process_group_still_alive", false));
    }
    write_pgid_marker(config, run_id, run_root, json!({"state": "reaped"}))
        .map_err(|_| PREPARE_FAILED)?;
    match exit {
        Err("execution_timeout") => return Err(("workspace_prepare_timeout", true)),
        Err("canceled") => return Err(("canceled_before_spawn", true)),
        Ok(status) if status.success() => {}
        _ => return Err(PREPARE_FAILED),
    }
    #[cfg(windows)]
    use super::windows::checked_dir_path as checked_path;
    #[cfg(not(windows))]
    use std::fs::canonicalize as checked_path;
    Ok(Workspace {
        worktree: checked_path(&worktree).map_err(|_| PREPARE_FAILED)?,
        runtime_dir: checked_path(&runtime_dir).map_err(|_| PREPARE_FAILED)?,
        #[cfg(windows)]
        worker,
    })
}

fn cleanup_run_workspace(
    dest: Option<&DestinationPolicy>,
    run_root: &Path,
) -> Result<(), &'static str> {
    let worktree = run_root.join("worktree");
    if worktree.exists() {
        #[cfg(windows)]
        let worktree =
            super::windows::checked_dir_path(&worktree).map_err(|_| "workspace_cleanup_failed")?;
        if let Some(dest) = dest {
            if let Some(mut git) = super::rpc::pinned_git_command(dest) {
                let _ = super::rpc::git_output(
                    git.env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .args([
                            "-c",
                            "core.hooksPath=/dev/null",
                            "worktree",
                            "remove",
                            "--force",
                        ])
                        .arg(&worktree),
                );
            }
            if let Some(mut git) = super::rpc::pinned_git_command(dest) {
                let _ = super::rpc::git_output(
                    git.env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .args(["-c", "core.hooksPath=/dev/null", "worktree", "prune"]),
                );
            }
        }
    }
    if run_root.exists() {
        std::fs::remove_dir_all(run_root).map_err(|_| "workspace_cleanup_failed")?;
    }
    Ok(())
}

/// Checks start-window expiry, non-revoked sender mTLS admission, and exact
/// local WorkClaim holder/version/project/lease before creating any worktree
/// or spawning any worker. Returns the active local claim's `lease_expires_at`.
fn precheck_launch_authority(
    server: &MemoryServer,
    gateway_actor: &A2aTransitionActor,
    envelope_id: &str,
) -> Result<jiff::Timestamp, &'static str> {
    struct LaunchAuthorityRow {
        issuer_id: String,
        recipient_id: String,
        admission_id: String,
        trust_domain: String,
        state: String,
        expires_at: String,
        claim_id: String,
        claim_version: i64,
        canonical_project: String,
    }
    const UNAUTHORIZED: &str = "launch_authority_expired_or_revoked";
    let result = server.with_global_store_read(|store| {
        let conn = store.connection();
        if !memcore::db::a2a::a2a_actor_is_current(conn, gateway_actor)
            .map_err(|e| e.to_string())?
        {
            return Ok(Err(UNAUTHORIZED));
        }
        let row = conn
            .query_row(
                "SELECT e.issuer_agent_identity_id, e.issuer_admission_id, e.issuer_trust_domain,
                        e.current_state, e.expires_at, r.local_claim_id, r.local_claim_version,
                        r.canonical_project, e.recipient_agent_identity_id
                 FROM a2a_envelopes e
                 JOIN a2a_remote_runs r ON r.envelope_id = e.envelope_id
                 WHERE e.envelope_id = ?1 AND e.kind IN ('tachi.remote_job/v1','tachi.remote_job/v2')",
                [envelope_id],
                |row| {
                    Ok(LaunchAuthorityRow {
                        issuer_id: row.get(0)?,
                        admission_id: row.get(1)?,
                        trust_domain: row.get(2)?,
                        state: row.get(3)?,
                        expires_at: row.get(4)?,
                        claim_id: row.get(5)?,
                        claim_version: row.get(6)?,
                        canonical_project: row.get(7)?,
                        recipient_id: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(LaunchAuthorityRow {
            issuer_id,
            recipient_id,
            admission_id,
            trust_domain,
            state,
            expires_at,
            claim_id,
            claim_version,
            canonical_project,
        }) = row
        else {
            return Ok(Err(UNAUTHORIZED));
        };
        if recipient_id != gateway_actor.agent_identity_id {
            return Ok(Err(UNAUTHORIZED));
        }
        match state.as_str() {
            "remote_admitted" => {}
            "remote_cancel_requested" => return Ok(Err("canceled_before_spawn")),
            _ => return Ok(Err(UNAUTHORIZED)),
        }
        let now = jiff::Timestamp::now();
        if expires_at
            .parse::<jiff::Timestamp>()
            .map_or(true, |exp| exp <= now)
        {
            return Ok(Err(UNAUTHORIZED));
        }
        let Some(receipt) = memcore::get_verified_admission_receipt(conn, &admission_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(Err(UNAUTHORIZED));
        };
        if receipt.current_state != "verified"
            || receipt.agent_identity_id != issuer_id
            || receipt.trust_domain != trust_domain
            || receipt.verification_method != memcore::VERIFIED_ADMISSION_MTLS_METHOD
            || receipt
                .evidence_expires_at
                .parse::<jiff::Timestamp>()
                .map_or(true, |exp| exp <= now)
            || memcore::verified_mtls_key_is_revoked(
                conn,
                &receipt.issuer_id,
                &receipt.evidence_ref,
            )
            .map_err(|e| e.to_string())?
        {
            return Ok(Err(UNAUTHORIZED));
        }
        let Some(claim) = memcore::get_claim(conn, &claim_id).map_err(|e| e.to_string())? else {
            return Ok(Err(UNAUTHORIZED));
        };
        let claim_project: Option<String> = conn
            .query_row(
                "SELECT canonical_project FROM session_claims WHERE claim_id = ?1",
                [&claim_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if claim.state != memcore::ClaimState::Active
            || claim.transition_version != claim_version
            || claim.agent_identity_id.as_deref() != Some(gateway_actor.agent_identity_id.as_str())
            || claim_project.as_deref() != Some(canonical_project.as_str())
        {
            return Ok(Err(UNAUTHORIZED));
        }
        let Some(lease_exp) = claim
            .lease_expires_at
            .as_deref()
            .and_then(|ts| ts.parse::<jiff::Timestamp>().ok())
        else {
            return Ok(Err(UNAUTHORIZED));
        };
        if lease_exp <= now + jiff::SignedDuration::from_secs(LEASE_SAFETY_MARGIN_SECS + 1) {
            return Ok(Err(UNAUTHORIZED));
        }
        Ok(Ok(lease_exp))
    });
    result.map_err(|_| UNAUTHORIZED)?
}

fn sbpl_escape(path: &Path) -> Result<String, &'static str> {
    let text = path.to_str().ok_or("sandbox_unavailable")?;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' | '\r' | '\0' => return Err("sandbox_unavailable"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

fn gateway_authority_files(config: &GatewayConfig) -> Vec<PathBuf> {
    let mut files = vec![
        config.canonical_private_key.clone(),
        config.canonical_config_path.clone(),
    ];
    if let Some(origin_db) = &config.canonical_origin_db {
        files.push(origin_db.clone());
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = origin_db.as_os_str().to_os_string();
            sidecar.push(suffix);
            files.push(sidecar.into());
        }
    }
    files.retain(|path| !path.as_os_str().is_empty());
    files
}

/// Wraps a remote worker invocation in the
/// host kernel sandbox. Windows installs the per-run DACLs before checkout
/// and supplies the restricted primary token at spawn.
fn build_sandboxed_worker_command(
    config: &GatewayConfig,
    program: &OsStr,
    args: &[OsString],
    worktree: &Path,
    runtime_dir: &Path,
    verified_bin_dir: Option<&Path>,
    workspace_write: Option<bool>,
) -> Result<Command, &'static str> {
    if !cfg!(windows) && !tachi_dispatch::native_sandbox_available() {
        return Err("sandbox_unavailable");
    }
    let worker_runs_dir = config
        .canonical_worker_runs_dir
        .as_deref()
        .ok_or("sandbox_unavailable")?;
    let home = runtime_dir.join("home");
    let tmp = runtime_dir.join("tmp");
    let xdg_config = runtime_dir.join("config");
    let xdg_cache = runtime_dir.join("cache");
    let xdg_data = runtime_dir.join("data");

    let mut operator_paths = config
        .worker_credential_paths()
        .map_err(|_| "sandbox_unavailable")?;
    let authority_files = gateway_authority_files(config);
    let writable_worktree = workspace_write == Some(true);
    for policy in &config.workspaces {
        operator_paths.insert(policy.canonical_root.clone(), true);
    }
    if workspace_write.is_some() {
        for dest in &config.destinations {
            operator_paths.insert(dest.canonical_repo_root.clone(), true);
            operator_paths.insert(dest.canonical_git_dir.clone(), true);
        }
    }
    let mut cmd = match std::env::consts::OS {
        #[cfg(windows)]
        "windows" => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            cmd
        }
        "macos" => {
            let mut operator_clauses = String::new();
            for (path, is_dir) in operator_paths {
                let filter = if is_dir { "subpath" } else { "literal" };
                operator_clauses.push_str(&format!(" ({filter} {})", sbpl_escape(&path)?));
            }
            let operator_denial = if operator_clauses.is_empty() {
                String::new()
            } else {
                format!("(deny file-read* file-write*{operator_clauses})")
            };
            let mut authority_clauses =
                format!("(subpath {})", sbpl_escape(&config.canonical_home)?);
            for path in authority_files {
                authority_clauses.push_str(&format!(" (literal {})", sbpl_escape(&path)?));
            }
            // Seatbelt applies the final matching rule.
            let runtime_scope = sbpl_escape(runtime_dir)?;
            let worker_runs_scope = sbpl_escape(worker_runs_dir)?;
            let worktree_access = if writable_worktree {
                "file-read* file-write*"
            } else {
                "file-read*"
            };
            let mut read_scopes = format!("(subpath {})", sbpl_escape(worktree)?);
            if let Some(dir) = verified_bin_dir {
                read_scopes.push_str(&format!(" (subpath {})", sbpl_escape(dir)?));
            }
            let policy = format!(
                r#"(version 1)(allow default)(deny file-write*)(deny process-info-setcontrol)
                 (allow file-write* (literal "/dev/null") (literal "/dev/zero") (literal "/dev/stdout") (literal "/dev/stderr") (subpath "/dev/fd") (literal "/dev/dtracehelper"))
                 {MACOS_IPC_BROKERS}
                 (deny network-outbound (remote unix-socket))
                 (allow network-outbound (literal "/private/var/run/mDNSResponder") (literal "/var/run/mDNSResponder") (subpath {runtime_scope}))
                 (deny file-read* (subpath {worker_runs_scope}))
                 (allow {worktree_access} {read_scopes})
                 (allow file-read* file-write* (subpath {runtime_scope}))
                 {operator_denial}(deny file-read* file-write* {authority_clauses})"#,
            );
            let mut c = Command::new("/usr/bin/sandbox-exec");
            c.arg("-p").arg(policy).arg(program).args(args);
            c
        }
        "linux" => {
            let mut c = Command::new("/usr/bin/bwrap");
            c.args([
                "--unshare-user",
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--disable-userns",
                "--cap-drop",
                "ALL",
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
            ]);
            operator_paths.insert(config.canonical_home.clone(), true);
            operator_paths.extend(authority_files.into_iter().map(|path| (path, false)));
            // Mask Linux host socket brokers (`/run/user`, Docker sockets, tmux sockets)
            // when they exist and do not enclose the granted run paths.
            let mut host_socket_paths = vec![
                PathBuf::from("/run/user"),
                PathBuf::from("/run/docker.sock"),
                PathBuf::from("/var/run/docker.sock"),
            ];
            #[cfg(unix)]
            {
                let uid = unsafe { libc::geteuid() };
                host_socket_paths.push(PathBuf::from(format!("/tmp/tmux-{uid}")));
            }
            for sock_path in host_socket_paths {
                let encloses_run = worktree.starts_with(&sock_path)
                    || runtime_dir.starts_with(&sock_path)
                    || verified_bin_dir.is_some_and(|dir| dir.starts_with(&sock_path));
                if !encloses_run {
                    operator_paths.entry(sock_path).or_insert(false);
                }
            }
            let mut masks = std::collections::BTreeMap::new();
            for path in operator_paths.into_keys() {
                let canonical = match path.canonicalize() {
                    Ok(path) => path,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return Err("sandbox_unavailable"),
                };
                let metadata = std::fs::metadata(&canonical).map_err(|_| "sandbox_unavailable")?;
                #[cfg(unix)]
                let maskable = {
                    use std::os::unix::fs::FileTypeExt;
                    metadata.is_dir() || metadata.is_file() || metadata.file_type().is_socket()
                };
                #[cfg(not(unix))]
                let maskable = metadata.is_dir() || metadata.is_file();
                if maskable {
                    masks.insert(canonical, metadata.is_dir());
                }
            }
            let mut masked_dirs: Vec<PathBuf> = Vec::new();
            for (path, is_dir) in masks {
                if masked_dirs.iter().any(|dir| path.starts_with(dir)) {
                    continue;
                }
                if is_dir {
                    c.arg("--tmpfs").arg(&path);
                    masked_dirs.push(path);
                } else {
                    c.args(["--ro-bind", "/dev/null"]).arg(path);
                }
            }
            c.arg("--tmpfs").arg(worker_runs_dir);
            c.arg("--bind")
                .arg(runtime_dir)
                .arg(runtime_dir)
                .arg(if writable_worktree {
                    "--bind"
                } else {
                    "--ro-bind"
                })
                .arg(worktree)
                .arg(worktree);
            if let Some(dir) = verified_bin_dir {
                c.arg("--ro-bind").arg(dir).arg(dir);
            }
            c.arg("--chdir")
                .arg(worktree)
                .arg("--")
                .arg(program)
                .args(args);
            c
        }
        _ => return Err("sandbox_unavailable"),
    };

    cmd.current_dir(worktree)
        .env_clear()
        .env("PATH", sanitized_worker_path())
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_CACHE_HOME", &xdg_cache)
        .env("XDG_DATA_HOME", &xdg_data)
        .env("LANG", "C.UTF-8")
        .env("NO_COLOR", "1");
    #[cfg(windows)]
    cmd.env("USERPROFILE", &home)
        .env("TEMP", &tmp)
        .env("TMP", &tmp)
        .env("APPDATA", runtime_dir.join("appdata"))
        .env("LOCALAPPDATA", runtime_dir.join("localappdata"));
    for key in [
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    #[cfg(target_os = "macos")]
    if std::env::var_os("SSL_CERT_FILE").is_none() && Path::new("/etc/ssl/cert.pem").is_file() {
        cmd.env("SSL_CERT_FILE", "/etc/ssl/cert.pem");
    }
    Ok(cmd)
}

enum TerminalSummary {
    Review(String),
    Workspace(
        memcore::db::a2a::RemoteWorkspaceOutcome,
        memcore::db::a2a::RemoteWorkspaceOutput,
    ),
    VerifyDigest(String),
}

struct TerminalVerdict {
    outcome: RemoteTerminalOutcome,
    summary: Option<TerminalSummary>,
    error_class: Option<&'static str>,
    external_ref: Option<String>,
    reaped: bool,
}

async fn execute_supervised_run(
    server: MemoryServer,
    config: Arc<GatewayConfig>,
    gateway_actor: A2aTransitionActor,
    dest: DestinationPolicy,
    job: AdmittedJobSnapshot,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let run_root = remote_run_root(&config, &job.local_run_id);

    let verdict = if *cancel_rx.borrow() {
        TerminalVerdict {
            outcome: RemoteTerminalOutcome::Canceled,
            summary: None,
            error_class: None,
            external_ref: None,
            reaped: true,
        }
    } else {
        match precheck_launch_authority(&server, &gateway_actor, &job.envelope_id) {
            Err("canceled_before_spawn") => TerminalVerdict {
                outcome: RemoteTerminalOutcome::Canceled,
                summary: None,
                error_class: None,
                external_ref: None,
                reaped: true,
            },
            Err(err_class) => TerminalVerdict {
                outcome: RemoteTerminalOutcome::Failed,
                summary: None,
                error_class: Some(err_class),
                external_ref: None,
                reaped: true,
            },
            Ok(lease_expires_at) => {
                let configured_secs = match job.job {
                    JobKind::ReviewRevision => dest
                        .review_timeout_secs
                        .unwrap_or(dest.lease_ttl_secs.min(DEFAULT_EXECUTION_TIMEOUT_SECS)),
                    JobKind::VerifyPr => dest
                        .verify_timeout_secs
                        .unwrap_or(dest.lease_ttl_secs.min(DEFAULT_EXECUTION_TIMEOUT_SECS)),
                };
                let deadline =
                    ExecutionDeadline::effective_deadline(lease_expires_at, configured_secs);

                match prepare_isolated_worktree(
                    &config,
                    &job.local_run_id,
                    &dest,
                    &run_root,
                    &job.head_sha,
                    deadline,
                    &mut cancel_rx,
                )
                .await
                {
                    Err(("canceled_before_spawn", reaped)) => TerminalVerdict {
                        outcome: RemoteTerminalOutcome::Canceled,
                        summary: None,
                        error_class: None,
                        external_ref: None,
                        reaped,
                    },
                    Err((err_class, reaped)) => TerminalVerdict {
                        outcome: RemoteTerminalOutcome::Failed,
                        summary: None,
                        error_class: Some(err_class),
                        external_ref: None,
                        reaped,
                    },
                    Ok(workspace) => {
                        if *cancel_rx.borrow() {
                            TerminalVerdict {
                                outcome: RemoteTerminalOutcome::Canceled,
                                summary: None,
                                error_class: None,
                                external_ref: None,
                                reaped: true,
                            }
                        } else {
                            match job.job {
                                JobKind::ReviewRevision => {
                                    run_native_turn(
                                        &server,
                                        &config,
                                        &gateway_actor,
                                        NativeTurn::Review(&job),
                                        (&run_root, &workspace),
                                        deadline,
                                        &mut cancel_rx,
                                    )
                                    .await
                                }
                                JobKind::VerifyPr => {
                                    run_verify_pr(
                                        &server,
                                        &config,
                                        &gateway_actor,
                                        &dest,
                                        &job,
                                        &run_root,
                                        &workspace,
                                        deadline,
                                        &mut cancel_rx,
                                    )
                                    .await
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    finish_run(
        server,
        config,
        gateway_actor,
        Some(dest),
        job.envelope_id,
        job.local_run_id,
        verdict,
    )
    .await;
}

async fn finish_run(
    server: MemoryServer,
    config: Arc<GatewayConfig>,
    gateway_actor: A2aTransitionActor,
    dest: Option<DestinationPolicy>,
    envelope_id: String,
    local_run_id: String,
    verdict: TerminalVerdict,
) {
    let run_root = remote_run_root(&config, &local_run_id);
    if !verdict.reaped {
        tracing::error!(
            target: LOG_TARGET,
            run_id = %local_run_id,
            error_class = ?verdict.error_class,
            "remote run process group was not confirmed reaped"
        );
        return;
    }
    if let Err(error) = write_pgid_marker(
        &config,
        &local_run_id,
        &run_root,
        json!({"state": "reaped"}),
    ) {
        tracing::error!(target: LOG_TARGET, run_id = %local_run_id, %error, "cannot persist process reaping marker");
    }

    let id = envelope_id.clone();
    let actor_clone = gateway_actor.clone();
    let server_clone = server.clone();
    let terminal = tokio::task::spawn_blocking(move || {
        let mut backoffs = [50, 100, 200, 400, 800].into_iter();
        loop {
            let result = server_clone.with_global_store(|store| {
                Ok(match &verdict.summary {
                    Some(TerminalSummary::Workspace(outcome, output)) =>
                        memcore::db::a2a::complete_remote_workspace_task(store.connection(), &actor_clone, &envelope_id, *outcome, output),
                    Some(TerminalSummary::Review(text)) => memcore::db::a2a::record_completed_remote_review(
                        store.connection(), &actor_clone, &envelope_id, text,
                        verdict.external_ref.as_deref(),
                    ),
                    summary => record_remote_task_terminal(
                        store.connection(), &actor_clone, &envelope_id, verdict.outcome,
                        match summary {
                            Some(TerminalSummary::VerifyDigest(digest)) => Some(digest.as_str()),
                            _ => None,
                        },
                        verdict.error_class, verdict.external_ref.as_deref(),
                    ),
                })
            });
            let error = match result {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(error)) => error,
                Err(error) => return Err(error),
            };
            let transient = matches!(
                &error,
                memcore::MemoryError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
                    if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) || matches!(&error, memcore::MemoryError::WorkClaimConflict(_));
            match backoffs.next().filter(|_| transient) {
                Some(delay) => std::thread::sleep(Duration::from_millis(delay)),
                None => return Err(error.to_string()),
            }
        }
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result);

    if let Err(error) = terminal {
        tracing::error!(target: LOG_TARGET, run_id = %local_run_id, %error, "remote terminal receipt could not be persisted");
        if let Err(error) = write_pgid_marker(
            &config,
            &local_run_id,
            &run_root,
            json!({"state": "terminal_persist_failed"}),
        ) {
            tracing::error!(target: LOG_TARGET, run_id = %local_run_id, %error, "cannot update terminal failure marker");
        }
        return;
    }

    let cleanup = tokio::task::spawn_blocking(move || {
        let cleanup_err = cleanup_run_workspace(dest.as_ref(), &run_root).err();
        server.with_global_store(|store| {
            record_remote_task_cleanup(
                store.connection(),
                &gateway_actor,
                &id,
                cleanup_err.is_none(),
                cleanup_err,
            )
            .map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result);
    match cleanup {
        Ok(run) => remove_pgid_marker(&config, &run.local_run_id),
        Err(error) => {
            tracing::error!(target: LOG_TARGET, %error, "remote cleanup receipt could not be persisted")
        }
    }
}

fn sanitized_worker_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())
}

fn build_review_prompt(job: &AdmittedJobSnapshot) -> String {
    let mut prompt = format!(
        "Read-only remote code review.\nRepository: {}\nCommit: {}\n",
        job.repository, job.head_sha
    );
    if let Some(question) = &job.question {
        prompt.push_str("\nReview Question:\n");
        prompt.push_str(question);
        prompt.push('\n');
    }
    if let Some(ctx) = &job.context {
        prompt.push_str(&format!(
            "\nStatic Context (source_ref={}, source_revision={}, sha256={}):\n{}\n",
            ctx.source_ref, ctx.source_revision, ctx.sha256, ctx.text
        ));
    }
    prompt
}

async fn spawn_marked(
    config: &GatewayConfig,
    run_id: &str,
    run_root: &Path,
    cmd: &mut Command,
    deadline: ExecutionDeadline,
    cancel_rx: &watch::Receiver<bool>,
    #[cfg(windows)] launch: Launch<'_>,
) -> Result<(Child, Option<ProcessGroupId>), (&'static str, bool)> {
    let check = || {
        if *cancel_rx.borrow() {
            Err("canceled_before_spawn")
        } else if deadline.expired() {
            Err("execution_timeout")
        } else {
            Ok(())
        }
    };
    check().map_err(|reason| (reason, true))?;
    #[cfg(windows)]
    {
        let boot_id = super::windows::boot_id().map_err(|_| ("spawn_failed", true))?;
        let (job, name) =
            super::windows::Job::create(run_id).map_err(|_| ("spawn_failed", true))?;
        write_pgid_marker(
            config,
            run_id,
            run_root,
            json!({"state":"spawning","job_name":name,"boot_id":boot_id}),
        )
        .map_err(|_| ("spawn_failed", true))?;
        let child = job
            .spawn_suspended(cmd.as_std(), launch)
            .map_err(|_| ("spawn_failed", true))?;
        // No user code can run until a durable identity is available for restart.
        let start = (|| {
            let creation = child
                .creation_time()
                .map_err(|_| "process_identity_unavailable")?;
            write_pgid_marker(config, run_id, run_root, json!({
                "state":"running", "job_name":name, "boot_id":boot_id, "pid":child.pid, "creation_filetime":creation
            })).map_err(|_| "process_identity_unavailable")?;
            check()?;
            child.resume().map_err(|_| "spawn_failed")
        })();
        if let Err(reason) = start {
            return Err((reason, child.reap().await.is_ok()));
        }
        Ok((child, None))
    }
    #[cfg(not(windows))]
    {
        let boot_id = current_boot_id().map_err(|_| ("spawn_failed", true))?;
        mark_spawning(config, run_id, run_root, &boot_id).map_err(|_| ("spawn_failed", true))?;
        check().map_err(|reason| (reason, true))?;
        let mut child = cmd.spawn().map_err(|_| ("spawn_failed", true))?;
        let pgid = child.id().map(|pid| pid as ProcessGroupId);
        if let Err(reason) = mark_running(config, run_id, run_root, child.id(), &boot_id) {
            return Err((reason, terminate_and_reap(&mut child, pgid).await));
        }
        Ok((child, pgid))
    }
}

// The leader exiting never proves the rest of the tree has drained.
async fn supervise_child(
    child: &mut Child,
    pgid: Option<ProcessGroupId>,
    deadline: ExecutionDeadline,
    cancel_rx: &mut watch::Receiver<bool>,
) -> (Result<std::process::ExitStatus, &'static str>, bool) {
    let observed = tokio::select! {
        biased;
        () = deadline.wait() => Err("execution_timeout"),
        changed = cancel_rx.changed() => {
            if changed.is_ok() && *cancel_rx.borrow() {
                Err("canceled")
            } else {
                Err("execution_interrupted")
            }
        }
        result = wait_for_run_leader(child, pgid, deadline.monotonic) => match result {
            Ok(true) if !deadline.expired() => Ok(()),
            Ok(_) => Err("execution_timeout"),
            Err(_) => Err("verify_command_failed"),
        }
    };
    let reaped = terminate_and_reap(child, pgid).await;
    let exit = match observed {
        Err(reason) => Err(reason),
        Ok(()) if reaped => child.wait().await.map_err(|_| "verify_command_failed"),
        Ok(()) => Err("process_group_still_alive"),
    };
    (exit, reaped)
}

async fn wait_for_run_leader(
    child: &mut Child,
    pgid: Option<ProcessGroupId>,
    deadline: tokio::time::Instant,
) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        let _ = child;
        let pid = pgid.ok_or_else(|| std::io::Error::other("process group is unavailable"))?;
        crate::dispatch_ops::subprocess::wait_for_owned_root_exit(
            Some(pid as u32),
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(result) => result.map(|_| true),
            Err(_) => Ok(false),
        }
    }
}

#[cfg(windows)]
async fn terminate_and_reap(child: &mut Child, _: Option<ProcessGroupId>) -> bool {
    child.reap().await.is_ok()
}

/// Signals the group while the child still reserves its PID, then proves ESRCH.
#[cfg(not(windows))]
async fn terminate_and_reap(child: &mut Child, pgid: Option<ProcessGroupId>) -> bool {
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        if child.id().is_some() && !process_group_is_gone(pgid) {
            // SAFETY: this still-owned child was spawned with process_group(0).
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let grace_deadline = tokio::time::Instant::now() + Duration::from_millis(KILL_GRACE_MS);
            let _ = wait_for_run_leader(child, Some(pgid), grace_deadline).await;
            if !process_group_is_gone(pgid) {
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = child.start_kill();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(PGID_REAP_TIMEOUT_MS);
    if !tokio::time::timeout_at(deadline, child.wait())
        .await
        .is_ok_and(|result| result.is_ok())
    {
        return false;
    }
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        while tokio::time::Instant::now() < deadline {
            if process_group_is_gone(pgid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(PGID_REAP_POLL_MS)).await;
        }
        return process_group_is_gone(pgid);
    }
    #[cfg(not(unix))]
    let _ = pgid;
    cfg!(not(unix))
}

async fn record_spawned_worker_start(
    server: &MemoryServer,
    gateway_actor: &A2aTransitionActor,
    envelope_id: &str,
    external_ref: Option<String>,
) -> Result<(), &'static str> {
    let server = server.clone();
    let gateway_actor = gateway_actor.clone();
    let envelope_id = envelope_id.to_owned();
    tokio::task::spawn_blocking(move || {
        server.with_global_store(|store| {
            record_remote_task_started(
                store.connection(),
                &gateway_actor,
                &envelope_id,
                external_ref.as_deref(),
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|_| "start_boundary_rejected")?
    .map_err(|_| "start_boundary_rejected")
}

async fn authorize_worker_start(
    server: &MemoryServer,
    gateway_actor: &A2aTransitionActor,
    envelope_id: &str,
) -> Result<(), &'static str> {
    let server = server.clone();
    let gateway_actor = gateway_actor.clone();
    let envelope_id = envelope_id.to_owned();
    tokio::task::spawn_blocking(move || {
        precheck_launch_authority(&server, &gateway_actor, &envelope_id).map(|_| ())
    })
    .await
    .map_err(|_| "start_boundary_rejected")?
}

impl TerminalVerdict {
    fn failed(reason: &'static str) -> Self {
        Self {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some(reason),
            external_ref: None,
            reaped: true,
        }
    }
}

enum NativeTurn<'a> {
    Review(&'a AdmittedJobSnapshot),
    Workspace(&'a workspace::Run),
}

async fn run_native_turn(
    server: &MemoryServer,
    config: &Arc<GatewayConfig>,
    gateway_actor: &A2aTransitionActor,
    turn: NativeTurn<'_>,
    run_env: (&Path, &Workspace),
    deadline: ExecutionDeadline,
    cancel_rx: &mut watch::Receiver<bool>,
) -> TerminalVerdict {
    let (run_root, workspace) = run_env;
    let (profile_name, local_run_id, envelope_id, workspace_write) = match &turn {
        NativeTurn::Review(job) => (
            &job.policy_profile,
            &job.local_run_id,
            &job.envelope_id,
            None,
        ),
        NativeTurn::Workspace(job) => (
            &job.policy.adapter_profile,
            &job.local_run_id,
            &job.envelope_id,
            Some(job.writable()),
        ),
    };
    let Some(profile) =
        tachi_dispatch::native_session_profile(profile_name).filter(|p| match workspace_write {
            None => !p.writable,
            Some(write) => !write || p.writable,
        })
    else {
        return TerminalVerdict::failed(if workspace_write.is_some() {
            "invalid_workspace_profile"
        } else {
            "invalid_review_profile"
        });
    };
    let Ok(mut invocation) = tachi_dispatch::native_session_command(profile_name) else {
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("adapter_unavailable"),
            external_ref: None,
            reaped: true,
        };
    };
    let program = invocation.remove(0);
    let args: Vec<OsString> = invocation.into_iter().map(OsString::from).collect();
    let mut cmd = match build_sandboxed_worker_command(
        config,
        OsStr::new(&program),
        &args,
        &workspace.worktree,
        &workspace.runtime_dir,
        None,
        workspace_write,
    ) {
        Ok(cmd) => cmd,
        Err(err_class) => {
            return TerminalVerdict {
                outcome: RemoteTerminalOutcome::Failed,
                summary: None,
                error_class: Some(err_class),
                external_ref: None,
                reaped: true,
            };
        }
    };
    cmd.env("TACHI_REMOTE_LOCAL_RUN_ID", local_run_id);
    let prompt = match &turn {
        NativeTurn::Review(job) => {
            cmd.env("TACHI_REMOTE_JOB", "review_revision")
                .env("TACHI_REMOTE_REPOSITORY", &job.repository)
                .env("TACHI_REMOTE_HEAD_SHA", &job.head_sha);
            build_review_prompt(job)
        }
        NativeTurn::Workspace(job) => job.configure(&mut cmd),
    };

    let ext_ref = format!("native:{}:{}", profile.backend, local_run_id);
    let spawn_ext_ref = ext_ref.as_str();
    let spawn_cancel = cancel_rx.clone();
    let outcome = run_remote_native_review(
        profile_name,
        workspace_write,
        cmd,
        &workspace.worktree,
        run_root,
        &workspace.runtime_dir,
        local_run_id,
        prompt,
        deadline.wait(),
        deadline.wall_deadline,
        cancel_rx,
        |mut command| async move {
            authorize_worker_start(server, gateway_actor, envelope_id)
                .await
                .map_err(|e| (e, true))?;
            spawn_marked(
                config,
                local_run_id,
                run_root,
                &mut command,
                deadline,
                &spawn_cancel,
                #[cfg(windows)]
                Launch::Review(&workspace.worker),
            )
            .await
            .map(|(child, _)| child)
        },
        || async move {
            record_spawned_worker_start(
                server,
                gateway_actor,
                envelope_id,
                Some(spawn_ext_ref.to_owned()),
            )
            .await
        },
    )
    .await;

    match outcome {
        RemoteNativeReviewOutcome::Completed { output, reaped } => {
            if workspace_write.is_some() {
                return TerminalVerdict {
                    outcome: RemoteTerminalOutcome::Completed,
                    summary: Some(TerminalSummary::Workspace(
                        memcore::db::a2a::RemoteWorkspaceOutcome::Completed,
                        memcore::db::a2a::RemoteWorkspaceOutput::new(output, None, vec![]),
                    )),
                    error_class: None,
                    external_ref: Some(ext_ref),
                    reaped,
                };
            }
            let error = if output.len() > memcore::db::a2a::MAX_REMOTE_REVIEW_BYTES {
                Some("review_output_too_large")
            } else if !super::profile::safe_text(&output) {
                Some("review_output_withheld")
            } else {
                None
            };
            if error.is_some() {
                return TerminalVerdict {
                    outcome: RemoteTerminalOutcome::Failed,
                    summary: None,
                    error_class: error,
                    external_ref: Some(ext_ref),
                    reaped,
                };
            }
            TerminalVerdict {
                outcome: RemoteTerminalOutcome::Completed,
                summary: Some(TerminalSummary::Review(output)),
                error_class: None,
                external_ref: Some(ext_ref),
                reaped,
            }
        }
        RemoteNativeReviewOutcome::Canceled { reaped } => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Canceled,
            summary: None,
            error_class: None,
            external_ref: Some(ext_ref),
            reaped,
        },
        RemoteNativeReviewOutcome::Failed {
            error_class: "canceled_before_spawn",
            reaped,
        } => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Canceled,
            summary: None,
            error_class: None,
            external_ref: None,
            reaped,
        },
        RemoteNativeReviewOutcome::Failed {
            error_class,
            reaped,
        } => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some(error_class),
            external_ref: if matches!(
                error_class,
                "provider_auth_unavailable" | "spawn_failed" | "start_boundary_rejected"
            ) {
                None
            } else {
                Some(ext_ref)
            },
            reaped,
        },
    }
}

fn is_valid_github_numeric_id(digits: &str) -> bool {
    !digits.is_empty()
        && digits.len() <= 24
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0')
}

fn is_valid_github_receipt_fragment(fragment: &str) -> bool {
    for prefix in ["issuecomment-", "pullrequestreview-", "discussion_r"] {
        if let Some(digits) = fragment.strip_prefix(prefix) {
            return is_valid_github_numeric_id(digits);
        }
    }
    false
}

fn is_valid_github_check_query(query: &str) -> bool {
    query
        .strip_prefix("check_run_id=")
        .is_some_and(is_valid_github_numeric_id)
}

fn is_valid_github_actions_job_path(path: &str, repository: &str) -> bool {
    let prefix = format!("/{repository}/actions/runs/");
    let Some(rest) = path.strip_prefix(&prefix) else {
        return false;
    };
    let Some((run_id, job_id)) = rest.split_once("/job/") else {
        return false;
    };
    is_valid_github_numeric_id(run_id) && is_valid_github_numeric_id(job_id)
}

/// Validates the external `verify_pr` acceptance lifecycle receipt.
/// GitHub carries the authoritative acceptance record; a worker's exit 0
/// without an exact-head GitHub PR comment/check receipt URL and exact
/// repository binding is never promoted to `completed`.
pub(super) fn validate_verify_pr_receipt(
    stdout: &[u8],
    repository: &str,
    pull_request: u32,
    head_sha: &str,
) -> Result<(RemoteTerminalOutcome, String, String), &'static str> {
    let parsed: Value = serde_json::from_slice(stdout).map_err(|_| "invalid_external_receipt")?;
    let Some(obj) = parsed.as_object() else {
        return Err("invalid_external_receipt");
    };
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .ok_or("invalid_external_receipt")?;
    let outcome = match status {
        "completed" => RemoteTerminalOutcome::Completed,
        "failed" => RemoteTerminalOutcome::Failed,
        _ => return Err("invalid_external_receipt"),
    };
    if obj.get("repository").and_then(Value::as_str) != Some(repository) {
        return Err("invalid_external_receipt");
    }
    if obj.get("head_sha").and_then(Value::as_str) != Some(head_sha) {
        return Err("invalid_external_receipt");
    }
    if obj.get("pull_request").and_then(Value::as_u64) != Some(u64::from(pull_request)) {
        return Err("invalid_external_receipt");
    }
    let receipt_url = obj
        .get("receipt_url")
        .and_then(Value::as_str)
        .ok_or("invalid_external_receipt")?;
    if receipt_url.len() > 512
        || receipt_url.chars().any(char::is_whitespace)
        || tachi_runtime_core::secret_scan::contains_secret_like(receipt_url)
    {
        return Err("invalid_external_receipt");
    }
    let parsed_url = url::Url::parse(receipt_url).map_err(|_| "invalid_external_receipt")?;
    let expected_pr_path = format!("/{repository}/pull/{pull_request}");
    let expected_checks_path = format!("{expected_pr_path}/checks");
    if parsed_url.scheme() != "https"
        || parsed_url.host_str() != Some("github.com")
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
        || parsed_url.port().is_some()
        || !receipt_url.starts_with("https://github.com/")
    {
        return Err("invalid_external_receipt");
    }
    let valid_comment = parsed_url.path() == expected_pr_path
        && parsed_url.query().is_none()
        && parsed_url
            .fragment()
            .is_some_and(is_valid_github_receipt_fragment);
    let valid_check_run = parsed_url.path() == expected_checks_path
        && parsed_url.fragment().is_none()
        && parsed_url.query().is_some_and(is_valid_github_check_query);
    let valid_actions_job = parsed_url.query().is_none()
        && parsed_url.fragment().is_none()
        && is_valid_github_actions_job_path(parsed_url.path(), repository);
    if !(valid_comment || valid_check_run || valid_actions_job) {
        return Err("invalid_external_receipt");
    }
    let digest = format!("{:x}", Sha256::digest(stdout));
    Ok((outcome, receipt_url.to_string(), digest))
}

fn stage_verify_entrypoint(
    mut pinned_exe_file: std::fs::File,
    run_root: &Path,
) -> std::io::Result<PathBuf> {
    let verified_bin = run_root.join("verified-bin");
    #[cfg(not(windows))]
    let mut dir = std::fs::DirBuilder::new();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        options.mode(0o500).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(windows))]
    dir.create(&verified_bin)?;
    let entrypoint = verified_bin.join("verify-entrypoint");
    #[cfg(windows)]
    let entrypoint = {
        let path = super::windows::git_path(&pinned_exe_file)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        entrypoint.with_extension(
            path.extension()
                .ok_or_else(|| std::io::Error::other("missing executable extension"))?,
        )
    };
    let mut destination = options.open(&entrypoint)?;
    std::io::copy(
        &mut (&mut pinned_exe_file).take(MAX_VERIFY_ENTRYPOINT_BYTES),
        &mut destination,
    )?;
    if pinned_exe_file.read(&mut [0])? != 0 {
        return Err(std::io::Error::other("verify entrypoint exceeds 64 MiB"));
    }
    destination.sync_all()?;
    drop(destination);
    Ok(entrypoint)
}

#[allow(clippy::too_many_arguments)]
async fn run_verify_pr(
    server: &MemoryServer,
    config: &Arc<GatewayConfig>,
    gateway_actor: &A2aTransitionActor,
    dest: &DestinationPolicy,
    job: &AdmittedJobSnapshot,
    run_root: &Path,
    workspace: &Workspace,
    deadline: ExecutionDeadline,
    cancel_rx: &mut watch::Receiver<bool>,
) -> TerminalVerdict {
    let Some(verify_cmd) = dest.verify_command.as_deref() else {
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("verify_command_unconfigured"),
            external_ref: None,
            reaped: true,
        };
    };
    let Some(pr) = job.pull_request else {
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("invalid_verify_pr_request"),
            external_ref: None,
            reaped: true,
        };
    };
    let (pinned_exe_file, current_id) = match open_verified_command_file(verify_cmd) {
        Ok(pair) => pair,
        Err(_) => {
            return TerminalVerdict {
                outcome: RemoteTerminalOutcome::Failed,
                summary: None,
                error_class: Some("verify_command_changed"),
                external_ref: None,
                reaped: true,
            };
        }
    };
    if current_id != dest.verify_command_identity {
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("verify_command_changed"),
            external_ref: None,
            reaped: true,
        };
    }

    let Ok(entrypoint) = stage_verify_entrypoint(pinned_exe_file, run_root) else {
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("verify_entrypoint_unavailable"),
            external_ref: None,
            reaped: true,
        };
    };

    let args: Vec<OsString> = verify_cmd[1..].iter().map(OsString::from).collect();
    let mut cmd = match build_sandboxed_worker_command(
        config,
        entrypoint.as_os_str(),
        &args,
        &workspace.worktree,
        &workspace.runtime_dir,
        entrypoint.parent(),
        None,
    ) {
        Ok(cmd) => cmd,
        Err(err_class) => {
            return TerminalVerdict {
                outcome: RemoteTerminalOutcome::Failed,
                summary: None,
                error_class: Some(err_class),
                external_ref: None,
                reaped: true,
            };
        }
    };
    cmd.env("TACHI_REMOTE_JOB", "verify_pr")
        .env("TACHI_REMOTE_REPOSITORY", &job.repository)
        .env("TACHI_REMOTE_PULL_REQUEST", pr.to_string())
        .env("TACHI_REMOTE_HEAD_SHA", &job.head_sha)
        .env("TACHI_REMOTE_LOCAL_RUN_ID", &job.local_run_id)
        .env("TACHI_REMOTE_LOCAL_CLAIM_ID", &job.local_claim_id)
        .env("TACHI_REMOTE_VERIFY_POLICY", &job.policy_profile)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    #[cfg(unix)]
    {
        cmd.process_group(0);
        unsafe {
            cmd.pre_exec(tachi_dispatch::mark_native_inherited_fds_cloexec);
        }
    }

    if let Err(error_class) = authorize_worker_start(server, gateway_actor, &job.envelope_id).await
    {
        let canceled = error_class == "canceled_before_spawn" || *cancel_rx.borrow();
        return TerminalVerdict {
            outcome: if canceled {
                RemoteTerminalOutcome::Canceled
            } else {
                RemoteTerminalOutcome::Failed
            },
            summary: None,
            error_class: (!canceled).then_some(error_class),
            external_ref: None,
            reaped: true,
        };
    }

    let (mut child, pgid) = match spawn_marked(
        config,
        &job.local_run_id,
        run_root,
        &mut cmd,
        deadline,
        cancel_rx,
        #[cfg(windows)]
        Launch::Verify(&workspace.worker),
    )
    .await
    {
        Ok(pair) => pair,
        Err((error_class, reaped)) => {
            let canceled = error_class == "canceled_before_spawn";
            return TerminalVerdict {
                outcome: if canceled {
                    RemoteTerminalOutcome::Canceled
                } else {
                    RemoteTerminalOutcome::Failed
                },
                summary: None,
                error_class: (!canceled).then_some(error_class),
                external_ref: None,
                reaped,
            };
        }
    };
    let started = tokio::select! {
        biased;
        () = deadline.wait() => Err("execution_timeout"),
        _ = cancel_rx.changed() => Err("execution_interrupted"),
        result = record_spawned_worker_start(server, gateway_actor, &job.envelope_id, None) => result,
    };
    if let Err(error_class) = started {
        let reaped = terminate_and_reap(&mut child, pgid).await;
        let canceled = *cancel_rx.borrow();
        return TerminalVerdict {
            outcome: if canceled {
                RemoteTerminalOutcome::Canceled
            } else {
                RemoteTerminalOutcome::Failed
            },
            summary: None,
            error_class: (!canceled).then_some(error_class),
            external_ref: None,
            reaped,
        };
    }

    #[cfg(not(windows))]
    let mut stdout_reader = child.stdout.take();
    #[cfg(not(windows))]
    let mut read_stdout = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(reader) = stdout_reader.take() {
            reader
                .take((MAX_ADAPTER_OUTPUT_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .await?;
        }
        Ok::<_, std::io::Error>(buf)
    });

    let (exit, reaped) = supervise_child(&mut child, pgid, deadline, cancel_rx).await;
    #[cfg(windows)]
    let mut read_stdout = child.stdout.expect("verify_pr captures stdout");
    let exit_status = match exit {
        Ok(status) => status,
        Err(reason) => {
            read_stdout.abort();
            let canceled = reason == "canceled";
            return TerminalVerdict {
                outcome: if canceled {
                    RemoteTerminalOutcome::Canceled
                } else {
                    RemoteTerminalOutcome::Failed
                },
                summary: None,
                error_class: (!canceled).then_some(reason),
                external_ref: None,
                reaped,
            };
        }
    };
    let stdout = match tokio::time::timeout(
        Duration::from_secs(STDOUT_DRAIN_TIMEOUT_SECS),
        &mut read_stdout,
    )
    .await
    {
        Ok(Ok(Ok(buf))) => buf,
        _ => {
            read_stdout.abort();
            return TerminalVerdict {
                outcome: RemoteTerminalOutcome::Failed,
                summary: None,
                error_class: Some("adapter_io_error"),
                external_ref: None,
                reaped,
            };
        }
    };

    if stdout.len() > MAX_ADAPTER_OUTPUT_BYTES {
        tracing::warn!(target: LOG_TARGET, "verify_pr stdout exceeded 64 KiB bound");
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("invalid_external_receipt"),
            external_ref: None,
            reaped,
        };
    }
    if !exit_status.success() {
        #[cfg(windows)]
        let stderr_note = tokio::time::timeout(
            Duration::from_secs(STDOUT_DRAIN_TIMEOUT_SECS),
            &mut child._stderr,
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(Result::ok)
        .map(|buf| {
            let preview = String::from_utf8_lossy(&buf[..buf.len().min(512)]).into_owned();
            if tachi_runtime_core::secret_scan::contains_secret_like(&preview) {
                "<redacted>".to_owned()
            } else {
                preview
            }
        });
        #[cfg(windows)]
        tracing::warn!(
            target: LOG_TARGET,
            code = ?exit_status.code(),
            stderr = ?stderr_note,
            "verify_pr command exited non-zero"
        );
        return TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some("verify_command_failed"),
            external_ref: None,
            reaped,
        };
    }

    match validate_verify_pr_receipt(&stdout, &job.repository, pr, &job.head_sha) {
        Ok((RemoteTerminalOutcome::Completed, receipt_url, digest)) => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Completed,
            summary: Some(TerminalSummary::VerifyDigest(digest)),
            error_class: None,
            external_ref: Some(receipt_url),
            reaped,
        },
        Ok((_, receipt_url, digest)) => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: Some(TerminalSummary::VerifyDigest(digest)),
            error_class: Some("verify_command_failed"),
            external_ref: Some(receipt_url),
            reaped,
        },
        Err(err_class) => TerminalVerdict {
            outcome: RemoteTerminalOutcome::Failed,
            summary: None,
            error_class: Some(err_class),
            external_ref: None,
            reaped,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn wall_clock_expiry_wins_even_when_monotonic_time_is_paused() {
        let now = jiff::Timestamp::now();
        let lease = now + jiff::SignedDuration::from_secs(30);
        let mut deadline = ExecutionDeadline::effective_deadline(lease, 60);
        assert_eq!(
            deadline.wall_deadline,
            lease - jiff::SignedDuration::from_secs(LEASE_SAFETY_MARGIN_SECS)
        );
        assert!(!deadline.expired());
        assert!(
            ExecutionDeadline::effective_deadline(lease, 5).wall_deadline < deadline.wall_deadline
        );
        // Simulate waking after the wall budget was consumed during suspend.
        deadline.wall_deadline = now;
        assert!(deadline.expired());
        let before = tokio::time::Instant::now();
        deadline.wait().await;
        assert_eq!(tokio::time::Instant::now(), before);
        assert!(before < deadline.monotonic);
    }

    #[tokio::test]
    async fn shutdown_drains_a_run_registered_by_an_in_flight_admission() {
        let registry = RemoteRunRegistry::new();
        let guard = registry.begin_admission().await.unwrap();
        let shutdown = registry.shutdown();
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            () = &mut shutdown => panic!("shutdown finished while admission was in flight"),
            () = std::future::ready(()) => {}
        }
        assert!(registry.begin_admission().await.is_none());

        let mut cancel = registry.register("in-flight");
        let (drained, mut observed) = tokio::sync::oneshot::channel();
        registry.track(tokio::spawn(async move {
            cancel.changed().await.unwrap();
            drained.send(*cancel.borrow()).unwrap();
        }));
        drop(guard);

        shutdown.await;
        assert!(observed.try_recv().unwrap());
    }

    pub(super) fn test_gateway(
        root: &Path,
    ) -> (
        MemoryServer,
        A2aTransitionActor,
        memcore::VerifiedAdmissionBinding,
        GatewayConfig,
    ) {
        use memcore::VerifiedAdmissionBinding;
        use rusqlite::params;
        let home = root.join("gateway");
        create_private_dir(&home).unwrap();
        let server = MemoryServer::new_without_background_workers(
            home.join("global.db"),
            None,
            memcore::MigrationAuthority::Allow {
                approved_by: "test".into(),
            },
            home.clone(),
        )
        .unwrap();
        crate::claims_ops::admit_agent_connection(&server, Some("gateway".into()), true).unwrap();
        let (identity, connection_id, _) = server.work_claim_connection().unwrap();
        let actor = A2aTransitionActor {
            agent_identity_id: identity.unwrap(),
            connection_id,
        };
        let binding = server.with_global_store(|store| {
            let conn = store.connection();
            let now = memcore::now_utc_iso();
            let binding = VerifiedAdmissionBinding {
                admission_id: "origin-admission".into(),
                agent_identity_id: "origin".into(),
                connection_id: "origin-connection".into(),
                issuer_id: "gateway-issuer".into(),
                verification_method: memcore::VERIFIED_ADMISSION_MTLS_METHOD.into(),
                verification_version: "v1".into(),
                trust_domain: "workspace:test".into(),
                verification_scope: "agent_identity:remote_admission".into(),
            };
            conn.execute("INSERT INTO agent_identities(agent_identity_id,created_at) VALUES ('origin',?1)", [&now]).unwrap();
            conn.execute(
                "INSERT INTO identity_admissions(admission_id,agent_identity_id,connection_id,state,created_at)
                 VALUES ('origin-admission','origin','origin-connection','verified',?1)", [&now],
            ).unwrap();
            conn.execute(
                "INSERT INTO identity_admission_verification_receipts
                 (receipt_id,admission_id,agent_identity_id,connection_id,issuer_id,verification_method,
                  verification_version,trust_domain,verification_scope,evidence_digest,evidence_ref,
                  evidence_issued_at,evidence_expires_at,nonce,idempotency_key,request_digest,current_state,verified_at)
                 VALUES ('origin-receipt','origin-admission','origin','origin-connection','gateway-issuer',?1,
                         'v1','workspace:test','agent_identity:remote_admission',?2,?3,
                         strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 hour'),
                         strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'),'origin-nonce','origin-key',?2,'verified',?4)",
                params![binding.verification_method, "a".repeat(64), format!("attestation:mtls-peer:{}", "b".repeat(64)), now],
            ).unwrap();
            Ok(binding)
        }).unwrap();
        let mut config: GatewayConfig = serde_json::from_value(json!({
            "schema_version": "tachi.remote_gateway.v1", "agent_identity_id": "gateway",
            "host_id": "destination", "issuer_id": "gateway-issuer", "trust_domain": "workspace:test",
            "home": home, "bind": "127.0.0.1:0", "certificate": home.join("certificate"),
            "private_key": home.join("key"), "peer_ca": home.join("ca"), "peers": [],
        })).unwrap();
        config.canonical_home = home;
        (server, actor, binding, config)
    }

    #[test]
    fn recovery_preserves_unmarked_admission_and_cleans_marked_runs_at_their_original_root() {
        use memcore::db::a2a::{
            admit_remote_task, NewRemoteTask, RemoteAdapterKind, RemoteAdmissionDecision,
            RemoteJobGrant, RemoteLocalAdmissionSpec, RemoteTaskAccess, RemoteTaskHeader,
            RemoteTaskInsertOutcome, RemoteTaskTarget,
        };

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (server, actor, binding, mut config) = test_gateway(&root);
        let access = RemoteTaskAccess {
            destination_agent_identity_id: "gateway".into(),
            workspace_grants: vec![],
            destination_host_id: "destination".into(),
            grants: vec![RemoteJobGrant {
                repository: "github.com/example/tachi".into(),
                job: "review_revision".into(),
            }],
        };
        let spec = RemoteLocalAdmissionSpec {
            canonical_project: "d".repeat(64),
            adapter_kind: RemoteAdapterKind::NativeReview,
            policy_profile: "codex_sol_review".into(),
            resource_slot: "review".into(),
            max_concurrent_runs: 2,
            lease_ttl_secs: 600,
            issue_ref: "example/tachi#review_revision".into(),
            worktree_path: "/fixture/repo".into(),
            writable: false,
        };
        let run_ids = server.with_global_store(|store| {
            let conn = store.connection();
            let now = memcore::now_utc_iso();
            let expires_at: String = conn.query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','+5 minutes')", [], |row| row.get(0),
            ).unwrap();
            Ok(["admit-only", "executed"].map(|id| {
                let repository = access.grants[0].repository.clone();
                let head_sha = "a".repeat(40);
                let body = json!({
                    "kind": "tachi.remote_job/v1", "sender": "origin", "recipient": "gateway",
                    "trust_domain": binding.trust_domain, "idempotency_key": id, "nonce": id,
                    "issued_at": now, "expires_at": expires_at, "repository": repository,
                    "head_sha": head_sha, "origin_claim": {"claim_id": "origin-claim", "transition_version": 1},
                    "job": "review_revision", "question": "Review this fixture."
                });
                let task = admit_remote_task(
                    conn, &binding, &actor, &access,
                    &NewRemoteTask {
                        envelope_id: id.into(),
                        canonical_body: body.to_string(),
                        nonce: id.into(),
                        idempotency_key: id.into(),
                        issued_at: now.clone(),
                        expires_at: expires_at.clone(),
                        recipient_agent_identity_id: "gateway".into(),
                        header: RemoteTaskHeader {
                            target: RemoteTaskTarget::ReviewRevision { repository, head_sha },
                            origin_claim_id: "origin-claim".into(), origin_claim_version: 1,
                            destination_host_id: "destination".into(),
                        },
                    },
                    &RemoteAdmissionDecision::Admit(spec.clone()),
                ).unwrap();
                let RemoteTaskInsertOutcome::Created(task) = task else { panic!("expected new task") };
                task.run.unwrap().local_run_id
            }))
        }).unwrap();
        #[cfg(windows)]
        {
            recover_orphaned_gateway_runs(&server, &config, &actor).unwrap();
            config.worker_runs_dir = Some(root.join("unsupported"));
            assert!(recover_orphaned_gateway_runs(&server, &config, &actor).is_err());
            config.worker_runs_dir = None;
            let markers = pgid_dir(&config);
            std::fs::create_dir(&markers).unwrap();
            recover_orphaned_gateway_runs(&server, &config, &actor).unwrap();
            let marker = pgid_file(&config, &run_ids[1]);
            std::fs::write(&marker, r#"{"state":"running"}"#).unwrap();
            assert!(recover_orphaned_gateway_runs(&server, &config, &actor).is_err());
            std::fs::remove_file(marker).unwrap();
            std::fs::remove_dir(markers).unwrap();
            server
                .with_global_store(|store| {
                    record_remote_task_started(store.connection(), &actor, "executed", None)
                        .map_err(|e| e.to_string())
                })
                .unwrap();
            assert!(recover_orphaned_gateway_runs(&server, &config, &actor)
                .unwrap_err()
                .contains("started"));
            server.with_global_store_read(|store| {
                let count: i64 = store.connection().query_row(
                    "SELECT count(*) FROM a2a_remote_runs WHERE lifecycle_state='started' AND cleanup_state='pending'", [], |row| row.get(0)
                ).unwrap();
                assert_eq!(count, 1);
                Ok(())
            }).unwrap();
            exercise_windows_recovery(&server, &mut config, &actor, &root, &run_ids);
        }
        #[cfg(not(windows))]
        {
            config.canonical_worker_runs_dir = Some(root.join("original-worker-runs"));
            let original_run_root = remote_run_root(&config, &run_ids[1]);
            let auth = original_run_root.join("runtime/home/.codex/auth.json");
            create_private_dir(auth.parent().unwrap()).unwrap();
            std::fs::write(&auth, r#"{"fixture":"provider-auth"}"#).unwrap();
            create_private_dir(&original_run_root.join("worktree")).unwrap();
            write_pgid_marker(
                &config,
                &run_ids[1],
                &original_run_root,
                json!({"state": "admitted_for_execution"}),
            )
            .unwrap();

            config.canonical_worker_runs_dir = Some(root.join("restarted-worker-runs"));
            let restarted_run_root = remote_run_root(&config, &run_ids[1]);
            create_private_dir(&restarted_run_root).unwrap();
            recover_orphaned_gateway_runs(&server, &config, &actor).unwrap();

            assert!(precheck_launch_authority(&server, &actor, "admit-only").is_ok());
            assert!(!original_run_root.exists());
            assert!(restarted_run_root.is_dir());
            assert!(!pgid_file(&config, &run_ids[1]).exists());
            server.with_global_store_read(|store| {
                let conn = store.connection();
                let state = |id| {
                    conn.query_row(
                        "SELECT lifecycle_state, cleanup_state FROM a2a_remote_runs WHERE envelope_id=?1",
                        [id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    ).unwrap()
                };
                assert_eq!(state("admit-only"), ("admitted".into(), "pending".into()));
                assert_eq!(state("executed"), ("failed".into(), "cleaned".into()));
                let error_class: String = conn.query_row(
                    "SELECT json_extract(detail, '$.error_class') FROM a2a_delivery_receipts
                     WHERE envelope_id='executed' AND state='remote_failed'", [], |row| row.get(0),
                ).unwrap();
                assert_eq!(error_class, "gateway_restarted_run_orphaned");
                Ok(())
            }).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn recovery_skips_only_previous_epochs_before_opening_reused_pids() {
        let epoch = super::super::windows::boot_id().unwrap();
        let (job, name) = super::super::windows::Job::create("test").unwrap();
        drop(job);
        let mut marker: RunPgidMarker = serde_json::from_value(json!({
            "state":"spawning", "job_name":name, "boot_id":epoch
        }))
        .unwrap();
        assert!(recover_windows_job("test", &marker).is_err());
        marker.boot_id = Some(uuid::Uuid::new_v4().to_string());
        recover_windows_job("test", &marker).unwrap();
        marker.state = "running".into();
        marker.pid = Some(4);
        marker.creation_filetime = Some(1);
        recover_windows_job("test", &marker).unwrap();
        marker.boot_id = Some("corrupt".into());
        assert!(recover_windows_job("test", &marker).is_err());
    }

    #[cfg(windows)]
    fn exercise_windows_recovery(
        server: &MemoryServer,
        config: &mut GatewayConfig,
        actor: &A2aTransitionActor,
        root: &Path,
        ids: &[String; 2],
    ) {
        use crate::managed_run_control::windows_status::tests::convert_to_junction;
        let state = |envelope: &str| {
            server.with_global_store_read(|store| {
                store.connection().query_row(
                    "SELECT lifecycle_state, cleanup_state FROM a2a_remote_runs WHERE envelope_id=?1",
                    [envelope], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                ).map_err(|e| e.to_string())
            }).unwrap()
        };
        let id = &ids[1];
        let runs = root.join("runs");
        let run = runs.join(id);
        let protected = config.canonical_home.join(id);
        std::fs::create_dir(&protected).unwrap();
        let sentinel = protected.join("keep");
        std::fs::write(&sentinel, b"protected").unwrap();
        std::fs::create_dir_all(&run).unwrap();
        convert_to_junction(&run, &protected).unwrap();
        for unsafe_root in [&run, &protected] {
            write_pgid_marker(config, id, unsafe_root, json!({"state":"reaped"})).unwrap();
            assert!(recover_orphaned_gateway_runs(server, config, actor)
                .unwrap_err()
                .contains("invalid recovery run_root"));
            assert_eq!(state("executed"), ("started".into(), "pending".into()));
            assert!(pgid_file(config, id).exists());
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"protected");
        }
        std::fs::remove_dir(&run).unwrap();
        std::fs::create_dir(&run).unwrap();
        config.canonical_worker_runs_dir = Some(runs.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let mut cmd = Command::new(std::env::var_os("ComSpec").unwrap());
        cmd.args(["/d", "/c", "ping.exe", "-n", "60", "127.0.0.1"])
            .env("PATH", sanitized_worker_path());
        let deadline = ExecutionDeadline::effective_deadline(
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(120),
            60,
        );
        let (cancel, mut rx) = watch::channel(false);
        let (child, _) = runtime
            .block_on(spawn_marked(
                config,
                id,
                &run,
                &mut cmd,
                deadline,
                &rx,
                Launch::Preparation,
            ))
            .unwrap();
        let marker: RunPgidMarker =
            serde_json::from_slice(&std::fs::read(pgid_file(config, id)).unwrap()).unwrap();
        assert_eq!(marker.state, "running");
        assert_eq!(marker.pid, Some(child.pid));
        assert_eq!(
            marker.creation_filetime,
            Some(child.creation_time().unwrap())
        );
        // Retain the original handle to force recovery through OpenJobObjectW.
        recover_orphaned_gateway_runs(server, config, actor).unwrap();
        assert!(!runtime.block_on(child.wait()).unwrap().success());
        assert_eq!(state("executed"), ("failed".into(), "cleaned".into()));
        assert_eq!(state("admit-only"), ("admitted".into(), "pending".into()));
        assert!(!run.exists() && !pgid_file(config, id).exists());

        let id = &ids[0];
        let run = runs.join(id);
        std::fs::create_dir(&run).unwrap();
        let (mut child, pgid) = runtime
            .block_on(spawn_marked(
                config,
                id,
                &run,
                &mut cmd,
                deadline,
                &rx,
                Launch::Preparation,
            ))
            .unwrap();
        server
            .with_global_store(|store| {
                record_remote_task_started(store.connection(), actor, "admit-only", None)
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let path = pgid_file(config, id);
        let mut marker: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cancel.send(true).unwrap();
        let (result, reaped) =
            runtime.block_on(supervise_child(&mut child, pgid, deadline, &mut rx));
        assert_eq!(result.unwrap_err(), "canceled");
        assert!(reaped);
        drop(child);
        // Simulate PID reuse by naming this live test process with a different FILETIME.
        marker["pid"] = json!(std::process::id());
        marker["creation_filetime"] = json!(1);
        write_pgid_marker(config, id, &run, marker).unwrap();
        recover_orphaned_gateway_runs(server, config, actor).unwrap();
        assert_eq!(state("admit-only"), ("failed".into(), "cleaned".into()));
        assert!(!run.exists() && !path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_leader_exit_is_observed_without_releasing_the_pid() {
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let pgid = Some(pid as libc::pid_t);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        assert!(wait_for_run_leader(&mut child, pgid, deadline)
            .await
            .unwrap());
        assert_eq!(child.id(), Some(pid));
        assert!(terminate_and_reap(&mut child, pgid).await);
        assert!(child.wait().await.unwrap().success());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn recovery_leaves_a_live_group_with_a_different_boot_or_start_token_alone() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap() as libc::pid_t;
        let boot = "current-boot";
        let token = process_start_token(pgid).unwrap();
        assert!(recover_process_group(
            &RunPgidMarker {
                state: "running".into(),
                run_root: None,
                pgid: Some(pgid),
                boot_id: Some(format!("{boot}-old")),
                leader_start_token: Some(token.clone()),
            },
            boot
        )
        .is_ok());
        assert!(recover_process_group(
            &RunPgidMarker {
                state: "running".into(),
                run_root: None,
                pgid: Some(pgid),
                boot_id: Some(boot.to_owned()),
                leader_start_token: Some(format!("{token}-old")),
            },
            boot
        )
        .is_err());
        assert!(child.try_wait().unwrap().is_none());
        assert!(terminate_and_reap(&mut child, Some(pgid)).await);
    }

    #[cfg(unix)]
    #[test]
    fn verify_entrypoint_uses_the_open_inode_after_the_source_path_is_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("adapter");
        std::fs::write(&source, b"original").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (file, _) = open_verified_command_file(&[source.to_str().unwrap().into()]).unwrap();

        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"replacement").unwrap();
        std::fs::rename(&replacement, &source).unwrap();

        let entrypoint = stage_verify_entrypoint(file, root.path()).unwrap();
        assert_eq!(std::fs::read(&entrypoint).unwrap(), b"original");
        assert_eq!(
            entrypoint.metadata().unwrap().permissions().mode() & 0o777,
            0o500
        );
    }

    #[test]
    fn verify_pr_receipt_rejects_explicit_github_ports() {
        let sha = "a".repeat(40);
        for port in [8443, 443] {
            let receipt = serde_json::to_vec(&json!({
                "status": "completed",
                "repository": "owner/repo",
                "pull_request": 1,
                "head_sha": sha,
                "receipt_url": format!("https://github.com:{port}/owner/repo/pull/1#issuecomment-1")
            }))
            .unwrap();
            assert_eq!(
                validate_verify_pr_receipt(&receipt, "owner/repo", 1, &sha),
                Err("invalid_external_receipt")
            );
        }
    }

    #[test]
    fn verify_pr_receipt_requires_exact_repo_head_and_github_receipt_url() {
        let sha = "a".repeat(40);
        let valid = serde_json::to_vec(&json!({
            "status": "completed",
            "repository": "owner/repo",
            "pull_request": 42,
            "head_sha": sha,
            "receipt_url": "https://github.com/owner/repo/pull/42#issuecomment-12345"
        }))
        .unwrap();
        let (outcome, url, digest) =
            validate_verify_pr_receipt(&valid, "owner/repo", 42, &sha).unwrap();
        assert_eq!(outcome, RemoteTerminalOutcome::Completed);
        assert_eq!(
            url,
            "https://github.com/owner/repo/pull/42#issuecomment-12345"
        );
        assert_eq!(digest.len(), 64);

        let valid_check = serde_json::to_vec(&json!({
            "status": "completed",
            "repository": "owner/repo",
            "pull_request": 42,
            "head_sha": sha,
            "receipt_url": "https://github.com/owner/repo/pull/42/checks?check_run_id=987654"
        }))
        .unwrap();
        assert!(validate_verify_pr_receipt(&valid_check, "owner/repo", 42, &sha).is_ok());

        let valid_actions_job = serde_json::to_vec(&json!({
            "status": "completed",
            "repository": "owner/repo",
            "pull_request": 42,
            "head_sha": sha,
            "receipt_url": "https://github.com/owner/repo/actions/runs/53171298860/job/164661195939"
        }))
        .unwrap();
        assert!(validate_verify_pr_receipt(&valid_actions_job, "owner/repo", 42, &sha).is_ok());

        // Mismatched repository or malformed job id on actions URL must be rejected.
        for bad_actions_url in [
            "https://github.com/other/repo/actions/runs/53171298860/job/164661195939",
            "https://github.com/owner/repo/actions/runs/53171298860",
            "https://github.com/owner/repo/actions/runs/0123/job/164661195939",
            "https://github.com/owner/repo/actions/runs/53171298860/job/164661195939?foo=bar",
        ] {
            let bad = serde_json::to_vec(&json!({
                "status": "completed",
                "repository": "owner/repo",
                "pull_request": 42,
                "head_sha": sha,
                "receipt_url": bad_actions_url
            }))
            .unwrap();
            assert_eq!(
                validate_verify_pr_receipt(&bad, "owner/repo", 42, &sha),
                Err("invalid_external_receipt"),
                "expected rejection for {bad_actions_url}"
            );
        }

        // Missing repository field must be rejected.
        let missing_repo = serde_json::to_vec(&json!({
            "status": "completed",
            "pull_request": 42,
            "head_sha": sha,
            "receipt_url": "https://github.com/owner/repo/pull/42#issuecomment-12345"
        }))
        .unwrap();
        assert_eq!(
            validate_verify_pr_receipt(&missing_repo, "owner/repo", 42, &sha),
            Err("invalid_external_receipt")
        );

        // PR /files subpage without receipt comment/check_run_id must be rejected.
        let files_page = serde_json::to_vec(&json!({
            "status": "completed",
            "repository": "owner/repo",
            "pull_request": 42,
            "head_sha": sha,
            "receipt_url": "https://github.com/owner/repo/pull/42/files"
        }))
        .unwrap();
        assert_eq!(
            validate_verify_pr_receipt(&files_page, "owner/repo", 42, &sha),
            Err("invalid_external_receipt")
        );

        // Wrong head_sha must be rejected.
        let wrong_sha = serde_json::to_vec(&json!({
            "status": "completed",
            "repository": "owner/repo",
            "pull_request": 42,
            "head_sha": "b".repeat(40),
            "receipt_url": "https://github.com/owner/repo/pull/42#issuecomment-12345"
        }))
        .unwrap();
        assert_eq!(
            validate_verify_pr_receipt(&wrong_sha, "owner/repo", 42, &sha),
            Err("invalid_external_receipt")
        );

        // Plain prose exit-0 stdout is never promoted to completed.
        assert_eq!(
            validate_verify_pr_receipt(b"all tests passed!", "owner/repo", 42, &sha),
            Err("invalid_external_receipt")
        );
    }
}
