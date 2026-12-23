//! Metadata-only cross-workspace reader for ZCode (`~/.zcode`).
//! Reads only `cli/db/db.sqlite` (`session` table) and `v2/tasks-index.sqlite`
//! (`tasks` table). Never queries `message`, `part`, `input_history`, `todo`,
//! or `searchable_text`. Only emits titles that are explicitly `generated`,
//! `custom`, or `title_overridden`; raw `first_input` prompts are omitted.

use super::activity::{
    sanitize_activity_title, sanitize_workspace, ActivityCandidate, ActivityScan,
};
use super::consent::ActivityHarness;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::Path;

const UNAVAILABLE: &str = "zcode_unavailable";
const MAX_SESSIONS: u32 = 512;

fn valid_zcode_id(id: &str) -> bool {
    (id.starts_with("sess_") || id.starts_with("session_"))
        && !id.starts_with("sess_subagent_")
        && (12..=96).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_epoch_timestamp(raw: i64) -> Option<jiff::Timestamp> {
    if raw <= 0 {
        return None;
    }
    if (1_000_000_000..10_000_000_000).contains(&raw) {
        return jiff::Timestamp::from_second(raw).ok();
    }
    jiff::Timestamp::from_millisecond(raw).ok()
}

struct DbStamp {
    len: u64,
    mtime: std::time::SystemTime,
    wal: Option<u64>,
    journal: Option<u64>,
}

impl PartialEq for DbStamp {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
            && self.mtime == other.mtime
            && self.wal == other.wal
            && self.journal == other.journal
    }
}

fn regular_file_len(path: &Path) -> Result<Option<u64>, &'static str> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(Some(m.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(UNAVAILABLE),
    }
}

fn open_sqlite_readonly(path: &Path) -> Result<(Connection, bool, DbStamp), &'static str> {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(UNAVAILABLE);
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(UNAVAILABLE)?;
    let parent = path.parent().ok_or(UNAVAILABLE)?;
    let wal = parent.join(format!("{name}-wal"));
    let shm = parent.join(format!("{name}-shm"));
    let journal = parent.join(format!("{name}-journal"));
    let stamp = || {
        let m = path.symlink_metadata().map_err(|_| UNAVAILABLE)?;
        Ok::<_, &'static str>(DbStamp {
            len: m.len(),
            mtime: m.modified().map_err(|_| UNAVAILABLE)?,
            wal: regular_file_len(&wal)?,
            journal: regular_file_len(&journal)?,
        })
    };
    let before = stamp()?;
    if before.journal.is_some() {
        return Err(UNAVAILABLE);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let live = before.wal.unwrap_or_default() > 0;
    let db = if live {
        if regular_file_len(&shm)?.is_none() {
            return Err(UNAVAILABLE);
        }
        Connection::open_with_flags(path, flags)
    } else {
        Connection::open_with_flags(
            crate::path_utils::make_immutable_uri(path),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    }
    .map_err(|_| UNAVAILABLE)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")
        .map_err(|_| UNAVAILABLE)?;
    Ok((db, live, before))
}

fn check_stamp(path: &Path, live: bool, before: &DbStamp) -> Result<(), &'static str> {
    if live {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(UNAVAILABLE)?;
    let parent = path.parent().ok_or(UNAVAILABLE)?;
    let m = path.symlink_metadata().map_err(|_| UNAVAILABLE)?;
    let after = DbStamp {
        len: m.len(),
        mtime: m.modified().map_err(|_| UNAVAILABLE)?,
        wal: regular_file_len(&parent.join(format!("{name}-wal")))?,
        journal: regular_file_len(&parent.join(format!("{name}-journal")))?,
    };
    if &after != before {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

pub(super) fn scan_activity(
    root: &Path,
    observed_at: jiff::Timestamp,
) -> Result<ActivityScan, String> {
    let _ = observed_at;
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(UNAVAILABLE.into());
    }
    let cli_db = root.join("cli/db/db.sqlite");
    let tasks_db = root.join("v2/tasks-index.sqlite");
    let has_cli = cli_db.symlink_metadata().is_ok();
    let has_tasks = tasks_db.symlink_metadata().is_ok();
    if !has_cli && !has_tasks {
        return Err(UNAVAILABLE.into());
    }

    let mut scan = ActivityScan::default();
    let mut by_id: HashMap<String, ActivityCandidate> = HashMap::new();
    let mut any_ok = false;

    if has_cli {
        match read_cli_sessions(&cli_db, &mut scan, &mut by_id) {
            Ok(()) => any_ok = true,
            Err(_) => {
                if !has_tasks {
                    return Err(UNAVAILABLE.into());
                }
                scan.unavailable_sessions += 1;
            }
        }
    }
    if has_tasks {
        match read_tasks_index(&tasks_db, &mut scan, &mut by_id) {
            Ok(()) => any_ok = true,
            Err(_) => {
                if !any_ok {
                    return Err(UNAVAILABLE.into());
                }
                scan.unavailable_sessions += 1;
            }
        }
    }
    if !any_ok {
        return Err(UNAVAILABLE.into());
    }

    scan.items = by_id.into_values().collect();
    scan.sessions = scan
        .items
        .iter()
        .filter(|i| i.unavailable_reason.is_none())
        .count();
    Ok(scan)
}

fn read_cli_sessions(
    path: &Path,
    scan: &mut ActivityScan,
    by_id: &mut HashMap<String, ActivityCandidate>,
) -> Result<(), &'static str> {
    let (db, live, before) = open_sqlite_readonly(path)?;
    if !table_exists(&db, "session") {
        return Err(UNAVAILABLE);
    }
    let purge_clause = if table_exists(&db, "session_purge") {
        " AND NOT EXISTS (SELECT 1 FROM session_purge p WHERE p.session_id = session.id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id, COALESCE(NULLIF(owner_project_path, ''), directory), title, title_source, time_created, time_updated \
         FROM session \
         WHERE parent_id IS NULL AND time_archived IS NULL AND time_deleted IS NULL{purge_clause} \
         ORDER BY time_updated DESC, id ASC LIMIT ?1"
    );
    let mut stmt = db.prepare(&sql).map_err(|_| UNAVAILABLE)?;
    let mut rows = stmt.query([MAX_SESSIONS + 1]).map_err(|_| UNAVAILABLE)?;
    let mut seen = 0u32;
    while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
        if seen == MAX_SESSIONS {
            scan.truncated = true;
            break;
        }
        seen += 1;
        let Ok(id) = row.get::<_, String>(0) else {
            scan.unavailable_sessions += 1;
            continue;
        };
        if id.starts_with("sess_subagent_") {
            continue;
        }
        if !valid_zcode_id(&id) {
            scan.unavailable_sessions += 1;
            continue;
        }
        let dir_raw: Option<String> = row.get(1).ok();
        let title_raw: Option<String> = row.get(2).ok();
        let title_source: Option<String> = row.get(3).ok();
        let created_raw: Option<i64> = row.get(4).ok();
        let updated_raw: Option<i64> = row.get(5).ok();

        let started_at = created_raw.and_then(parse_epoch_timestamp);
        let updated_at = updated_raw.and_then(parse_epoch_timestamp);
        let last_activity_at = [started_at, updated_at].into_iter().flatten().max();
        let (workspace, project) = dir_raw
            .as_deref()
            .and_then(sanitize_workspace)
            .map(|(w, p)| (Some(w), p))
            .unwrap_or((None, None));
        // Never leak raw first_input prompt text as a title.
        let title = if matches!(title_source.as_deref(), Some("generated" | "custom")) {
            title_raw.as_deref().and_then(sanitize_activity_title)
        } else {
            None
        };
        let invalid_time =
            matches!(created_raw, Some(v) if v < 0) || matches!(updated_raw, Some(v) if v < 0);
        let unavailable_reason = invalid_time.then_some("unparseable_session_metadata");
        if unavailable_reason.is_some() {
            scan.unavailable_sessions += 1;
        }
        by_id.insert(
            id.clone(),
            ActivityCandidate {
                harness: ActivityHarness::Zcode,
                session_id: id.clone(),
                title: if unavailable_reason.is_some() {
                    None
                } else {
                    title
                },
                project,
                workspace,
                started_at,
                last_activity_at,
                unavailable_reason,
                open_ref: format!("zcode://session/{id}"),
            },
        );
    }
    drop(rows);
    drop(stmt);
    drop(db);
    check_stamp(path, live, &before)
}

fn read_tasks_index(
    path: &Path,
    scan: &mut ActivityScan,
    by_id: &mut HashMap<String, ActivityCandidate>,
) -> Result<(), &'static str> {
    let (db, live, before) = open_sqlite_readonly(path)?;
    if !table_exists(&db, "tasks") {
        return Err(UNAVAILABLE);
    }
    let purge_clause = if table_exists(&db, "task_purge") {
        " AND NOT EXISTS (SELECT 1 FROM task_purge p WHERE p.workspace_key = tasks.workspace_key AND p.task_id = tasks.task_id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT task_id, COALESCE(NULLIF(root_path, ''), workspace_path), title, title_overridden, \
         cli_title, cli_title_source, created_at, updated_at, cli_created_at, cli_updated_at \
         FROM tasks \
         WHERE deleted = 0 AND COALESCE(cli_deleted, 0) = 0 AND archived = 0{purge_clause} \
         ORDER BY COALESCE(cli_updated_at, updated_at) DESC, task_id ASC LIMIT ?1"
    );
    let mut stmt = db.prepare(&sql).map_err(|_| UNAVAILABLE)?;
    let mut rows = stmt.query([MAX_SESSIONS + 1]).map_err(|_| UNAVAILABLE)?;
    let mut seen = 0u32;
    while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
        if seen == MAX_SESSIONS {
            scan.truncated = true;
            break;
        }
        seen += 1;
        let Ok(id) = row.get::<_, String>(0) else {
            scan.unavailable_sessions += 1;
            continue;
        };
        if id.starts_with("sess_subagent_") {
            continue;
        }
        if !valid_zcode_id(&id) {
            scan.unavailable_sessions += 1;
            continue;
        }
        let dir_raw: Option<String> = row.get(1).ok();
        let title_raw: Option<String> = row.get(2).ok();
        let title_overridden: i64 = row.get(3).unwrap_or(0);
        let cli_title_raw: Option<String> = row.get(4).ok();
        let cli_title_source: Option<String> = row.get(5).ok();
        let created_raw: Option<i64> = row.get(6).ok();
        let updated_raw: Option<i64> = row.get(7).ok();
        let cli_created_raw: Option<i64> = row.get(8).ok();
        let cli_updated_raw: Option<i64> = row.get(9).ok();

        let title = if title_overridden != 0 {
            title_raw.as_deref().and_then(sanitize_activity_title)
        } else if matches!(cli_title_source.as_deref(), Some("generated" | "custom")) {
            cli_title_raw
                .as_deref()
                .and_then(sanitize_activity_title)
                .or_else(|| title_raw.as_deref().and_then(sanitize_activity_title))
        } else {
            None
        };
        let started_at = cli_created_raw
            .and_then(parse_epoch_timestamp)
            .or_else(|| created_raw.and_then(parse_epoch_timestamp));
        let last_activity_at = [
            started_at,
            updated_raw.and_then(parse_epoch_timestamp),
            cli_updated_raw.and_then(parse_epoch_timestamp),
        ]
        .into_iter()
        .flatten()
        .max();
        let (workspace, project) = dir_raw
            .as_deref()
            .and_then(sanitize_workspace)
            .map(|(w, p)| (Some(w), p))
            .unwrap_or((None, None));

        if let Some(existing) = by_id.get_mut(&id) {
            if existing.title.is_none() && title.is_some() && existing.unavailable_reason.is_none()
            {
                existing.title = title;
            }
            if existing.workspace.is_none() && workspace.is_some() {
                existing.workspace = workspace;
                existing.project = project;
            }
            if last_activity_at > existing.last_activity_at {
                existing.last_activity_at = last_activity_at;
            }
        } else {
            by_id.insert(
                id.clone(),
                ActivityCandidate {
                    harness: ActivityHarness::Zcode,
                    session_id: id.clone(),
                    title,
                    project,
                    workspace,
                    started_at,
                    last_activity_at,
                    unavailable_reason: None,
                    open_ref: format!("zcode://session/{id}"),
                },
            );
        }
    }
    drop(rows);
    drop(stmt);
    drop(db);
    check_stamp(path, live, &before)
}
