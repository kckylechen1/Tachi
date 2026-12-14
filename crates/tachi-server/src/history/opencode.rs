use super::{same_workspace, valid_session_id, Conversation, Coverage, Speaker, Step};
use rusqlite::{params, Connection, Error, OpenFlags, Result, Row, Statement};
use serde_json::Value;
use std::path::Path;

const UNAVAILABLE: &str = "opencode_unavailable";
const MAX_SESSIONS: u32 = 10_000;
const MAX_MESSAGES: u32 = 10_000;
const MAX_PART_BYTES: usize = 256 * 1024;
const MAX_SESSION_BYTES: usize = 16 * 1024 * 1024;
const MAX_SCAN_BYTES: usize = 256 * 1024 * 1024;

pub(super) fn scan(
    root: &Path,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> Result<Coverage, String> {
    let path = root.join("opencode.db");
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !path.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        return Err(UNAVAILABLE.into());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let wal = root.join("opencode.db-wal");
    let shm = root.join("opencode.db-shm");
    let journal = root.join("opencode.db-journal");
    let regular = |file: &Path| match file.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(Some(m.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(UNAVAILABLE.to_owned()),
    };
    let stamp = || {
        let m = path.symlink_metadata().map_err(|_| UNAVAILABLE)?;
        Ok::<_, String>((
            m.len(),
            m.modified().map_err(|_| UNAVAILABLE)?,
            regular(&wal)?,
            regular(&journal)?,
        ))
    };
    let before = stamp()?;
    let (_, _, wal_bytes, journal_bytes) = before;
    if journal_bytes.is_some() {
        return Err(UNAVAILABLE.into());
    }
    // A normal read-only open can create sidecars on a closed WAL database.
    let live = wal_bytes.unwrap_or_default() > 0;
    let mut db = if live {
        if regular(&shm)?.is_none() {
            return Err(UNAVAILABLE.into());
        }
        Connection::open_with_flags(&path, flags)
    } else {
        Connection::open_with_flags(
            crate::path_utils::make_immutable_uri(&path),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )
    }
    .map_err(|_| UNAVAILABLE)?;
    let result = read(&mut db, workspace, target, visit).map_err(|_| UNAVAILABLE)?;
    if !live && before != stamp()? {
        return Err(UNAVAILABLE.into());
    }
    Ok(result)
}

fn read(
    db: &mut Connection,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> Result<Coverage> {
    db.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let tx = db.transaction()?;
    let supported: bool = tx.query_row(
        "SELECT count(*) = 3 FROM sqlite_master WHERE type = 'table'
         AND name IN ('session_v2', 'session_message', 'session_part')",
        [],
        |r| r.get(0),
    )?;
    if !supported {
        return Err(Error::InvalidQuery);
    }
    let mut coverage = Coverage::default();
    let mut sessions = tx.prepare(
        "SELECT s.id, s.directory, EXISTS (SELECT 1 FROM session_message m
         WHERE m.session_id = s.id AND m.type = 'location-switched') AS has_switch
         FROM session_v2 s WHERE (?1 IS NULL OR s.id = ?1) AND s.parent_id IS NULL
         AND s.time_archived IS NULL ORDER BY s.time_updated DESC, s.id ASC LIMIT ?2",
    )?;
    let mut messages = tx.prepare_cached(
        "SELECT id, type, seq, time_created, data FROM session_message WHERE session_id = ?1
         AND type IN ('user', 'assistant', 'location-switched') ORDER BY seq ASC LIMIT ?2",
    )?;
    let mut parts = tx.prepare_cached(
        "SELECT data FROM session_part WHERE session_id = ?1 AND message_id = ?2
         AND type = 'text' ORDER BY ordinal ASC",
    )?;
    // Look ahead without buffering all message bodies before checking their sizes.
    let mut first_switch = tx.prepare_cached(
        "SELECT data FROM session_message WHERE session_id = ?1 AND type = 'location-switched'
         ORDER BY seq ASC LIMIT 1",
    )?;
    let mut budget = MAX_SCAN_BYTES;
    let mut rows = sessions.query(params![target, MAX_SESSIONS + 1])?;
    for seen_rows in 0..=MAX_SESSIONS {
        let Some(row) = rows.next()? else { break };
        if seen_rows == MAX_SESSIONS {
            coverage.truncated = true;
            break;
        }
        match conversation(
            row,
            workspace,
            &mut first_switch,
            &mut messages,
            &mut parts,
            &mut budget,
            &mut coverage,
        ) {
            Ok(Some(chat)) => {
                coverage.sessions += 1;
                visit(chat);
            }
            Ok(None) => (),
            Err(e @ Error::SqliteFailure(..)) => return Err(e),
            Err(_) => coverage.skipped += 1,
        }
        if budget == 0 || target.is_some() {
            coverage.truncated |= budget == 0;
            break;
        }
    }
    Ok(coverage)
}

fn scoped(directory: &str, workspace: &Path) -> Result<bool> {
    let path = Path::new(directory);
    if !path.is_absolute() {
        return Err(Error::InvalidQuery);
    }
    Ok(same_workspace(path, workspace))
}

fn json(raw: &str) -> Result<Value> {
    serde_json::from_str(raw).map_err(|_| Error::InvalidQuery)
}

fn conversation(
    row: &Row<'_>,
    workspace: &Path,
    first_switch: &mut Statement<'_>,
    messages: &mut Statement<'_>,
    parts: &mut Statement<'_>,
    budget: &mut usize,
    coverage: &mut Coverage,
) -> Result<Option<Conversation>> {
    let id = row.get_ref(0)?.as_str()?;
    let switched: bool = row.get(2)?;
    if !switched && !scoped(row.get_ref(1)?.as_str()?, workspace)? {
        return Ok(None);
    }
    if !valid_session_id("opencode", id) {
        return Err(Error::InvalidQuery);
    }
    if switched {
        let admitted = first_switch.query_row([id], |r| {
            let raw = r.get_ref(0)?.as_str()?;
            let fits = raw.len() <= MAX_PART_BYTES.min(*budget);
            *budget = budget.saturating_sub(raw.len());
            if !fits {
                coverage.truncated = true;
                return Ok(false);
            }
            let data = json(raw)?;
            scoped(
                data["previous"]["location"]["directory"]
                    .as_str()
                    .ok_or(Error::InvalidQuery)?,
                workspace,
            )
        })?;
        if !admitted {
            return Ok(None);
        }
    }
    let mut steps = Vec::new();
    let mut previous = 0;
    let mut remaining = MAX_SESSION_BYTES;
    let mut rows = messages.query(params![id, MAX_MESSAGES + 1])?;
    'messages: for n in 0..=MAX_MESSAGES {
        let Some(msg) = rows.next()? else { break };
        if n == MAX_MESSAGES {
            coverage.truncated = true;
            break;
        }
        let index = u64::try_from(msg.get::<_, i64>(2)?).map_err(|_| Error::InvalidQuery)?;
        if index <= previous {
            return Err(Error::InvalidQuery);
        }
        previous = index;
        let mut text = String::new();
        let mut append = |raw: &str, max: usize| -> Result<bool> {
            let fits = raw.len() <= max.min(remaining).min(*budget);
            *budget = budget.saturating_sub(raw.len());
            if !fits {
                coverage.truncated = true;
                return Ok(false);
            }
            remaining -= raw.len();
            let data = json(raw)?;
            if let Some(s) = data["text"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(s);
            }
            Ok(true)
        };
        let speaker = match msg.get_ref(1)?.as_str()? {
            "location-switched" => {
                let raw = msg.get_ref(4)?.as_str()?;
                let fits = raw.len() <= MAX_PART_BYTES.min(remaining).min(*budget);
                *budget = budget.saturating_sub(raw.len());
                if !fits {
                    coverage.truncated = true;
                    break;
                }
                remaining -= raw.len();
                let data = json(raw)?;
                if !scoped(
                    data["location"]["directory"]
                        .as_str()
                        .ok_or(Error::InvalidQuery)?,
                    workspace,
                )? {
                    coverage.truncated = true;
                    break;
                }
                continue;
            }
            "user" => {
                if !append(msg.get_ref(4)?.as_str()?, MAX_SESSION_BYTES)? {
                    break;
                }
                Speaker::User
            }
            "assistant" => {
                let mut items = parts.query([id, msg.get_ref(0)?.as_str()?])?;
                while let Some(part) = items.next()? {
                    if !append(part.get_ref(0)?.as_str()?, MAX_PART_BYTES)? {
                        break 'messages;
                    }
                }
                Speaker::Assistant
            }
            _ => return Err(Error::InvalidQuery),
        };
        if !text.is_empty() {
            let at = msg
                .get::<_, Option<i64>>(3)?
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
            steps.push(Step {
                index,
                speaker,
                at,
                text,
            });
        }
    }
    Ok(Some(Conversation {
        id: id.to_owned(),
        steps,
    }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    pub const ID: &str = "ses_0123456789Abcdefghij";

    pub fn fixture(root: &Path, workspace: &Path) -> Connection {
        std::fs::create_dir_all(root).unwrap();
        let db = Connection::open(root.join("opencode.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE session_v2(id TEXT PRIMARY KEY,directory,parent_id,time_archived,time_updated);
            CREATE TABLE session_message(session_id,id,type,seq,time_created,data);
            CREATE TABLE session_part(session_id,message_id,type,ordinal,data);
            CREATE TABLE credential(dummy);
            INSERT INTO credential VALUES('unused');").unwrap();
        let dir = workspace.to_str().unwrap();
        db.execute(
            "INSERT INTO session_v2 VALUES (?1,?2,NULL,NULL,1),
            (?1||'C',?2,?1,NULL,2),(?1||'A',?2,NULL,1,3)",
            [ID, dir],
        )
        .unwrap();
        db.execute(
            r#"INSERT INTO session_message VALUES
            (?1,'u','user',1,1000,'{"text":"question"}'),
            (?1,'x','synthetic',2,2000,'{"text":"private"}'),
            (?1,'y','system',3,3000,'{"text":"private"}'),
            (?1,'a','assistant',4,4000,'{}')"#,
            [ID],
        )
        .unwrap();
        db.execute(
            r#"INSERT INTO session_part VALUES
            (?1,'a','text',3,'{"text":"second"}'),(?1,'a','reasoning',1,'{"text":"private"}'),
            (?1,'a','tool',2,'{"text":"private"}'),(?1,'a','text',0,'{"text":"first"}')"#,
            [ID],
        )
        .unwrap();
        db
    }

    #[test]
    fn closed_wal_is_untouched_and_live_archive_is_visible() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        drop(fixture(&root, &root));
        let wal = root.join("opencode.db-wal");
        let shm = root.join("opencode.db-shm");
        assert!(!wal.exists() && !shm.exists());
        let c = scan(&root, &root, None, &mut |chat| assert_eq!(chat.id, ID)).unwrap();
        assert_eq!(c.sessions, 1);
        assert!(!wal.exists() && !shm.exists());
        let writer = Connection::open(root.join("opencode.db")).unwrap();
        writer.execute_batch("PRAGMA wal_autocheckpoint=0; UPDATE session_v2 SET time_archived=2 WHERE parent_id IS NULL;").unwrap();
        assert!(wal.metadata().unwrap().len() > 0);
        assert_eq!(
            scan(&root, &root, None, &mut |_| panic!("stale archive"))
                .unwrap()
                .sessions,
            0
        );
    }

    #[test]
    fn session_limit_keeps_newest_turns_even_without_timestamps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let db = fixture(&root, &root);
        db.execute(
            "UPDATE session_message SET time_created=NULL WHERE type='user'",
            [],
        )
        .unwrap();
        db.execute(
            "WITH RECURSIVE older(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM older WHERE n < ?1)
             INSERT INTO session_v2 SELECT ?2 || n, ?3, NULL, NULL, -n FROM older",
            params![MAX_SESSIONS, ID, root.to_str().unwrap()],
        )
        .unwrap();
        let mut newest = None;
        let c = scan(&root, &root, None, &mut |chat| {
            if newest.is_none() {
                newest = Some(chat);
            }
        })
        .unwrap();
        assert_eq!(
            (c.sessions, c.skipped, c.truncated),
            (MAX_SESSIONS as usize, 0, true)
        );
        let chat = newest.unwrap();
        assert_eq!(chat.id, ID);
        assert_eq!(chat.steps[0].text, "question");
        assert!(chat.steps[0].at.is_none());
    }

    #[test]
    fn oversized_switches_truncate_before_json_decoding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let db = fixture(&root, &root);
        db.execute(
            "INSERT INTO session_message VALUES (?1,'big','location-switched',6,6000,?2)",
            params![ID, "x".repeat(MAX_PART_BYTES + 1)],
        )
        .unwrap();
        let c = scan(&root, &root, None, &mut |_| panic!("unknown origin")).unwrap();
        assert_eq!((c.sessions, c.skipped, c.truncated), (0, 0, true));

        let switch = serde_json::json!({"previous":{"location":{"directory":root}},"location":{"directory":root}});
        db.execute(
            "INSERT INTO session_message VALUES (?1,'first','location-switched',5,5000,?2)",
            params![ID, switch.to_string()],
        )
        .unwrap();
        let c = scan(&root, &root, None, &mut |chat| {
            assert_eq!(chat.steps.len(), 2)
        })
        .unwrap();
        assert_eq!((c.sessions, c.skipped, c.truncated), (1, 0, true));
    }

    #[test]
    fn initial_location_and_visible_parts_bound_the_context() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let db = fixture(&root, &root);
        let other = root.join("other");
        let switch = serde_json::json!({"previous":{"location":{"directory":root}},"location":{"directory":other}});
        db.execute(
            "UPDATE session_v2 SET directory=?1",
            [other.to_str().unwrap()],
        )
        .unwrap();
        db.execute(
            r#"INSERT INTO session_message VALUES (?1,'s','location-switched',5,5000,?2),
            (?1,'f','user',6,6000,'{"text":"foreign"}')"#,
            params![ID, switch.to_string()],
        )
        .unwrap();
        let c = scan(&root, &root, None, &mut |chat| {
            assert_eq!(
                chat.steps
                    .iter()
                    .map(|s| (s.index, s.speaker, s.text.as_str()))
                    .collect::<Vec<_>>(),
                [
                    (1, Speaker::User, "question"),
                    (4, Speaker::Assistant, "first\nsecond")
                ]
            );
            assert_eq!(chat.steps[1].at.unwrap().as_nanosecond(), 4_000_000_000);
        })
        .unwrap();
        assert_eq!((c.sessions, c.skipped, c.truncated), (1, 0, true));
        assert_eq!(
            scan(&root, &other, None, &mut |_| panic!("foreign start"))
                .unwrap()
                .sessions,
            0
        );
    }
}
