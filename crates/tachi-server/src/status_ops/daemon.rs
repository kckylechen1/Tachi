//! Daemon singleton detection for `tachi status`: read the PID file + flock
//! peer, and decide whether a running daemon matches this binary and global DB.
//! Extracted from `status_ops::mod` (no behavior change).

use super::{DaemonInventoryEntry, DaemonPidInfo, DaemonStatus};
use crate::daemon_lock::{process_liveness, read_pid_file};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

impl DaemonStatus {
    // A CLI override must not change a running daemon's health assessment.
    pub(crate) fn automatic_distillation(&self) -> bool {
        let Self::Running { pid, lock_path } = self else {
            return crate::foundry_runtime_ops::auto_distill_enabled();
        };
        // Pre-switch daemons always scheduled eligible stores.
        std::fs::read(lock_path.with_extension("pid"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .filter(|row| row["pid"].as_i64() == Some(i64::from(*pid)))
            .and_then(|row| row["auto_distill_enabled"].as_bool())
            .unwrap_or(true)
    }
}

pub(crate) fn collect_daemon_status(app_home: &Path, global_db_path: &Path) -> DaemonStatus {
    let scoped_lock = crate::daemon_lock::scoped_daemon_lock_path(app_home, global_db_path);
    let scoped_pid = crate::daemon_lock::scoped_daemon_pid_path(app_home, global_db_path);
    let scoped_status = collect_daemon_status_from_paths(&scoped_lock, &scoped_pid, global_db_path);

    let lock_path = crate::daemon_lock::legacy_daemon_lock_path(app_home);
    let pid_path = crate::daemon_lock::legacy_daemon_pid_path(app_home);
    let legacy_status = collect_daemon_status_from_paths(&lock_path, &pid_path, global_db_path);
    prefer_live_record(scoped_status, legacy_status).unwrap_or(DaemonStatus::None)
}

/// Which of the two records answers for the scope. A live record beats a
/// stale one whichever file holds it, an unreadable one stays unknown, and
/// two live records that cannot both be true are a conflict: it is reported
/// as foreign, with a reason the installer does not act on. An absent record
/// is only "nothing is recorded here", never "no daemon".
pub(crate) fn prefer_live_record(
    scoped: Option<DaemonStatus>,
    legacy: Option<DaemonStatus>,
) -> Option<DaemonStatus> {
    let live_pid = |status: &DaemonStatus| match status {
        DaemonStatus::Running { pid, .. } | DaemonStatus::Foreign { pid, .. } => Some(*pid),
        _ => None,
    };
    match (&scoped, &legacy) {
        // Unreadable is unknown, and stays that way.
        (Some(DaemonStatus::Unavailable { .. }), _) => return scoped,
        (_, Some(DaemonStatus::Unavailable { .. })) => return legacy,
        (Some(scoped_status), Some(legacy_status)) => {
            match (live_pid(scoped_status), live_pid(legacy_status)) {
                // Both live and different processes: a conflict nothing
                // resolves on its own. It reads as foreign, and its reason
                // does not start with "daemon version", so the installer
                // leaves both alone.
                (Some(scoped_pid), Some(legacy_pid)) if scoped_pid != legacy_pid => {
                    let (lock_path, version, port, global_db) = match scoped_status {
                        DaemonStatus::Running { lock_path, .. } => {
                            (lock_path.clone(), None, None, None)
                        }
                        DaemonStatus::Foreign {
                            lock_path,
                            version,
                            port,
                            global_db,
                            ..
                        } => (lock_path.clone(), version.clone(), *port, global_db.clone()),
                        _ => unreachable!("a live record is running or foreign"),
                    };
                    return Some(DaemonStatus::Foreign {
                        pid: scoped_pid,
                        lock_path,
                        reason: format!(
                            "conflicting daemon records: scoped pid {scoped_pid}, legacy pid {legacy_pid}; resolve manually"
                        ),
                        version,
                        port,
                        global_db,
                    });
                }
                // Both live and the same process.
                (Some(pid), Some(_)) => {
                    return same_process_record(pid, scoped_status, legacy_status)
                }
                // Only the scoped record live.
                (Some(_), None) => return scoped,
                // Only the legacy record live.
                (None, Some(_)) => return legacy,
                (None, None) => {}
            }
        }
        (Some(_), None) => return scoped,
        (None, Some(_)) => return legacy,
        (None, None) => {}
    }
    // Neither live: the legacy record as before, then the scoped one.
    legacy.or(scoped)
}

/// Both files name the same live process. The legacy record answers for it as
/// before, unless the scoped one says it is this scope's daemon, or the two
/// records claim it for different databases: then neither can vouch for it,
/// and the installer must not stop it on the word of either.
fn same_process_record(
    pid: i32,
    scoped: &DaemonStatus,
    legacy: &DaemonStatus,
) -> Option<DaemonStatus> {
    if matches!(scoped, DaemonStatus::Running { .. }) {
        return Some(scoped.clone());
    }
    let conflict = match (scoped, legacy) {
        (
            DaemonStatus::Foreign {
                global_db: scoped_db,
                reason: scoped_reason,
                ..
            },
            DaemonStatus::Foreign {
                lock_path,
                reason: legacy_reason,
                version,
                port,
                global_db: legacy_db,
                ..
            },
        ) => match (
            recorded_database(scoped_db.as_deref()),
            recorded_database(legacy_db.as_deref()),
        ) {
            (Some(scoped_db), Some(legacy_db))
                if !path_matches_string(Path::new(scoped_db), legacy_db) =>
            {
                Some(DaemonStatus::Foreign {
                    pid,
                    lock_path: lock_path.clone(),
                    reason: format!(
                        "conflicting daemon records for pid {pid}: the scoped record says '{scoped_reason}', the legacy record says '{legacy_reason}'; resolve manually"
                    ),
                    version: version.clone(),
                    port: *port,
                    global_db: Some(legacy_db.to_string()),
                })
            }
            _ => None,
        },
        _ => None,
    };
    conflict.or_else(|| Some(legacy.clone()))
}

pub(crate) fn collect_daemon_inventory(
    app_home: &Path,
    current_global_db_path: &Path,
) -> Vec<DaemonInventoryEntry> {
    let mut scopes = BTreeSet::new();
    let mut entries = Vec::new();

    let legacy_lock = crate::daemon_lock::legacy_daemon_lock_path(app_home);
    let legacy_pid = crate::daemon_lock::legacy_daemon_pid_path(app_home);
    if legacy_lock.exists() || legacy_pid.exists() {
        entries.push(daemon_inventory_entry(
            "legacy".to_string(),
            legacy_lock,
            legacy_pid,
            current_global_db_path,
        ));
    }

    if let Ok(read_dir) = std::fs::read_dir(app_home) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(scope) = name
                .strip_prefix("daemon-")
                .and_then(|value| value.strip_suffix(".lock"))
            {
                scopes.insert(scope.to_string());
            } else if let Some(scope) = name
                .strip_prefix("daemon-")
                .and_then(|value| value.strip_suffix(".pid"))
            {
                scopes.insert(scope.to_string());
            }
        }
    }

    for scope in scopes {
        let lock_path = app_home.join(format!("daemon-{scope}.lock"));
        let pid_path = app_home.join(format!("daemon-{scope}.pid"));
        entries.push(daemon_inventory_entry(
            scope,
            lock_path,
            pid_path,
            current_global_db_path,
        ));
    }

    // Stable lock paths intentionally outlive their owners. Without a PID
    // record or live process they carry no inventory state and must not become
    // permanent phantom `state: none` rows in `tachi status`.
    entries.retain(|entry| entry.state != "none");

    let known_pids = entries
        .iter()
        .filter_map(|entry| entry.pid)
        .collect::<BTreeSet<_>>();
    entries.extend(collect_unregistered_daemon_processes(
        app_home,
        current_global_db_path,
        &known_pids,
    ));

    entries.sort_by(|a, b| {
        b.authoritative_for_current_global
            .cmp(&a.authoritative_for_current_global)
            .then_with(|| b.process_running.cmp(&a.process_running))
            .then_with(|| a.scope.cmp(&b.scope))
    });
    entries
}

fn collect_unregistered_daemon_processes(
    app_home: &Path,
    current_global_db_path: &Path,
    known_pids: &BTreeSet<i32>,
) -> Vec<DaemonInventoryEntry> {
    let Ok(output) = Command::new("ps").args(["-axo", "pid=,command="]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(raw) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            daemon_inventory_entry_from_process_line(
                app_home,
                current_global_db_path,
                known_pids,
                line,
            )
        })
        .collect()
}

fn daemon_inventory_entry_from_process_line(
    app_home: &Path,
    current_global_db_path: &Path,
    known_pids: &BTreeSet<i32>,
    line: &str,
) -> Option<DaemonInventoryEntry> {
    let trimmed = line.trim();
    let (pid_raw, command) = trimmed.split_once(char::is_whitespace)?;
    let pid = pid_raw.trim().parse::<i32>().ok()?;
    if known_pids.contains(&pid) || !matches!(process_liveness(pid), Some(true)) {
        return None;
    }
    let command = command.trim();
    if !command.contains("tachi") || !command.contains("--daemon") {
        return None;
    }
    let args = command.split_whitespace().collect::<Vec<_>>();
    let global_db = arg_value(&args, "--global-db")
        .map(str::to_string)
        .unwrap_or_else(|| {
            app_home
                .join("global")
                .join(memcore::MEMORY_DB_FILENAME)
                .display()
                .to_string()
        });
    let project_db = arg_value(&args, "--project-db").map(str::to_string);
    let port = arg_value(&args, "--port").and_then(|value| value.parse::<u16>().ok());
    let authoritative_for_current_global = path_matches_string(current_global_db_path, &global_db);
    let reason = (!authoritative_for_current_global).then(|| {
        format!(
            "daemon process global_db {global_db} does not match {}",
            current_global_db_path.display()
        )
    });
    Some(DaemonInventoryEntry {
        scope: format!("process:{pid}"),
        pid: Some(pid),
        process_running: Some(true),
        authoritative_for_current_global,
        state: if authoritative_for_current_global {
            "running".to_string()
        } else {
            "foreign".to_string()
        },
        reason,
        lock_path: String::new(),
        pid_path: String::new(),
        version: None,
        port,
        global_db: Some(global_db),
        project_db,
    })
}

fn arg_value<'a>(args: &'a [&str], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find_map(|pair| (pair[0] == flag).then_some(pair[1]))
}

fn collect_daemon_status_from_paths(
    lock_path: &Path,
    pid_path: &Path,
    global_db_path: &Path,
) -> Option<DaemonStatus> {
    let pid_info = read_daemon_pid_info_from_path(pid_path);
    match read_pid_file(lock_path) {
        Some(pid) => match process_liveness(pid) {
            Some(true) => {
                if let Some(reason) = daemon_mismatch_reason(pid, pid_info.as_ref(), global_db_path)
                {
                    Some(DaemonStatus::Foreign {
                        pid,
                        lock_path: lock_path.to_path_buf(),
                        reason,
                        version: pid_info.as_ref().and_then(|info| info.version.clone()),
                        port: pid_info.as_ref().and_then(|info| info.port),
                        global_db: pid_info.as_ref().and_then(|info| info.global_db.clone()),
                    })
                } else {
                    Some(DaemonStatus::Running {
                        pid,
                        lock_path: lock_path.to_path_buf(),
                    })
                }
            }
            Some(false) => Some(DaemonStatus::StalePid {
                pid,
                lock_path: lock_path.to_path_buf(),
            }),
            None => Some(DaemonStatus::Unavailable {
                pid,
                lock_path: lock_path.to_path_buf(),
                reason: "process liveness probe unavailable on this platform".to_string(),
            }),
        },
        None => None,
    }
}

pub(crate) fn read_daemon_pid_info_from_path(pid_path: &Path) -> Option<DaemonPidInfo> {
    let raw = std::fs::read_to_string(pid_path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(DaemonPidInfo {
        pid: parsed
            .get("pid")
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok()),
        port: parsed
            .get("port")
            .and_then(|value| value.as_u64())
            .and_then(|value| u16::try_from(value).ok()),
        version: parsed
            .get("version")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        global_db: parsed
            .get("global_db")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        project_db: parsed
            .get("project_db")
            .and_then(|value| value.as_str())
            .map(str::to_string),
    })
}

fn daemon_inventory_entry(
    scope: String,
    lock_path: PathBuf,
    pid_path: PathBuf,
    current_global_db_path: &Path,
) -> DaemonInventoryEntry {
    let pid_info = read_daemon_pid_info_from_path(&pid_path);
    let lock_pid = read_pid_file(&lock_path);
    let pid = lock_pid.or_else(|| pid_info.as_ref().and_then(|info| info.pid));
    let process_running = pid.map(process_liveness).unwrap_or(Some(false));
    let reason = if process_running.is_none() {
        Some("process liveness probe unavailable on this platform".to_string())
    } else if process_running == Some(true) {
        match lock_pid {
            Some(lock_pid) => {
                daemon_mismatch_reason(lock_pid, pid_info.as_ref(), current_global_db_path)
            }
            None => Some("daemon lock pid missing or unreadable".to_string()),
        }
    } else {
        None
    };
    let authoritative_for_current_global = process_running == Some(true) && reason.is_none();
    let state = if process_running.is_none() {
        "unavailable"
    } else if authoritative_for_current_global {
        "running"
    } else if process_running == Some(true) {
        "foreign"
    } else if pid.is_some() {
        "stale"
    } else {
        "none"
    };

    DaemonInventoryEntry {
        scope,
        pid,
        process_running,
        authoritative_for_current_global,
        state: state.to_string(),
        reason,
        lock_path: lock_path.display().to_string(),
        pid_path: pid_path.display().to_string(),
        version: pid_info.as_ref().and_then(|info| info.version.clone()),
        port: pid_info.as_ref().and_then(|info| info.port),
        global_db: pid_info.as_ref().and_then(|info| info.global_db.clone()),
        project_db: pid_info.and_then(|info| info.project_db),
    }
}

/// The database a receipt names, if it names one. An empty string is no more a
/// database than a missing field.
fn recorded_database(db: Option<&str>) -> Option<&str> {
    db.filter(|db| !db.is_empty())
}

pub(crate) fn daemon_mismatch_reason(
    lock_pid: i32,
    pid_info: Option<&DaemonPidInfo>,
    global_db_path: &Path,
) -> Option<String> {
    let Some(info) = pid_info else {
        return Some("daemon.pid missing or unreadable".to_string());
    };
    // Automatic handling rests on what the pid file records. Without a pid
    // and a database on record, the daemon cannot be told from another
    // scope's, whatever version it reports.
    let Some(pid) = info.pid else {
        return Some("daemon scope unknown: daemon.pid records no pid".to_string());
    };
    if pid != lock_pid {
        return Some(format!(
            "daemon.pid pid={pid} does not match lock pid={lock_pid}"
        ));
    }
    // Scope before version. The installer stops a daemon only on a version
    // mismatch, which is the upgrade path for this scope's own daemon. One
    // that belongs to another database scope must be named by that, whatever
    // version it runs, or the installer would stop it.
    let Some(daemon_global) = recorded_database(info.global_db.as_deref()) else {
        return Some("daemon scope unknown: daemon.pid records no global_db".to_string());
    };
    if !path_matches_string(global_db_path, daemon_global) {
        return Some(format!(
            "daemon global_db {} does not match {}",
            daemon_global,
            global_db_path.display()
        ));
    }
    // Scope before version. The installer stops a daemon only on a version
    // mismatch, which is the upgrade path for this scope's own daemon. One
    // that belongs to another database scope must be named by that, whatever
    // version it runs, or the installer would stop it.
    if let Some(daemon_global) = info.global_db.as_deref() {
        if !daemon_global.is_empty() && !path_matches_string(global_db_path, daemon_global) {
            return Some(format!(
                "daemon global_db {} does not match {}",
                daemon_global,
                global_db_path.display()
            ));
        }
    }
    match info.version.as_deref() {
        Some(version) => {
            if version != env!("CARGO_PKG_VERSION") {
                return Some(format!(
                    "daemon version {version} does not match binary {}",
                    env!("CARGO_PKG_VERSION")
                ));
            }
        }
        None => return Some("daemon.pid missing version".to_string()),
    }
    None
}

fn path_matches_string(left: &Path, right: &str) -> bool {
    if left.as_os_str() == right {
        return true;
    }
    std::fs::canonicalize(left)
        .ok()
        .zip(std::fs::canonicalize(right).ok())
        .map(|(left, right)| left == right)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_omits_retained_lock_paths_without_receipts_or_live_owners() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global_db_path = dir.path().join("global").join("tachi-memory.db");
        let scoped_lock = dir.path().join("daemon-retained-only.lock");
        let legacy_lock = crate::daemon_lock::legacy_daemon_lock_path(dir.path());
        std::fs::write(&scoped_lock, []).expect("seed retained scoped lock path");
        std::fs::write(&legacy_lock, []).expect("seed retained legacy lock path");

        let inventory = collect_daemon_inventory(dir.path(), &global_db_path);

        assert!(
            inventory
                .iter()
                .all(|entry| entry.scope != "retained-only" && entry.scope != "legacy"),
            "bare retained lock paths must not surface as inventory entries: {inventory:?}"
        );
        assert!(
            scoped_lock.exists(),
            "inventory must not unlink scoped locks"
        );
        assert!(
            legacy_lock.exists(),
            "inventory must not unlink legacy locks"
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn platform_refusal_status_reports_unavailable_liveness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global_db_path = dir.path().join("global").join("tachi-memory.db");
        let lock = crate::daemon_lock::scoped_daemon_lock_path(dir.path(), &global_db_path);
        std::fs::write(&lock, "2\n").expect("seed recorded owner");

        let status = collect_daemon_status(dir.path(), &global_db_path);
        assert!(matches!(status, DaemonStatus::Unavailable { pid: 2, .. }));
        let inventory = collect_daemon_inventory(dir.path(), &global_db_path);
        let entry = inventory.iter().find(|entry| entry.pid == Some(2)).unwrap();
        assert_eq!(entry.state, "unavailable");
        assert!(entry.process_running.is_none());
        assert!(!entry.authoritative_for_current_global);
        assert!(serde_json::to_value(entry).unwrap()["process_running"].is_null());
    }

    #[cfg(not(unix))]
    #[test]
    fn platform_refusal_scoped_unknown_owner_is_not_shadowed_by_stale_legacy_pid() {
        let dir = tempfile::tempdir().unwrap();
        let global_db_path = dir.path().join("global.db");
        let scoped = crate::daemon_lock::scoped_daemon_lock_path(dir.path(), &global_db_path);
        let legacy = crate::daemon_lock::legacy_daemon_lock_path(dir.path());
        std::fs::write(&scoped, b"2\n").unwrap();
        std::fs::write(&legacy, b"1\n").unwrap();
        assert!(matches!(
            collect_daemon_status(dir.path(), &global_db_path),
            DaemonStatus::Unavailable { pid: 2, .. }
        ));
        assert_eq!(std::fs::read(scoped).unwrap(), b"2\n");
        assert_eq!(std::fs::read(legacy).unwrap(), b"1\n");
    }
}
