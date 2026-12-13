//! Antigravity search schema v3. Only the header owns archive state and
//! activity time. Body chunks index sparse source steps independently per role.
use super::{same_workspace, Conversation, Coverage, Speaker, Step};
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags, Row, Statement};
use std::path::Path;
use url::Url;

const UNAVAILABLE: &str = "antigravity_unavailable";
const MAX_INDEX_ROWS: u32 = 100_000;
const MAX_CHUNKS: u32 = 4096;
const MAX_CHUNK_BYTES: usize = 256 * 1024;
const MAX_SESSION_BYTES: usize = 16 * 1024 * 1024;
const MAX_SCAN_BYTES: usize = 256 * 1024 * 1024;

pub(super) fn scan(
    root: &Path,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> Result<Coverage, String> {
    let path = root.join("conversation_summaries.db");
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !path.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        return Err(UNAVAILABLE.into());
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let wal = root.join("conversation_summaries.db-wal");
    let shm = root.join("conversation_summaries.db-shm");
    let journal = root.join("conversation_summaries.db-journal");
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
    // Ordinary read-only opens can create WAL sidecars on a closed database.
    // Use SQLite's live snapshot only when both sidecars already exist.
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
    // The caller discards all provisional hits on failure, including expansion.
    if !live && before != stamp()? {
        return Err(UNAVAILABLE.into());
    }
    Ok(result)
}

// A single metadata pass avoids repeatedly scanning the unindexed FTS ID.
// Fetch bodies by rowid only after verifying the summary and its unique header.
const INDEX: &str = "
WITH indexed AS (
 SELECT conversation_id,
        max(archived) FILTER (WHERE chunk_index=-1) AS archived,
        max(last_modified_time) FILTER (WHERE chunk_index=-1) AS modified,
        max(step_count) FILTER (WHERE chunk_index=-1) AS steps,
        count(*)-1 AS chunks,
        CASE WHEN count(*)<=?2+1 THEN
          json_group_array(rowid ORDER BY chunk_index) FILTER (WHERE chunk_index>=0)
        END AS ids
 FROM conversations_fts
 WHERE (?1 IS NULL OR conversation_id=?1)
 GROUP BY conversation_id
 HAVING count(*) FILTER (WHERE chunk_index=-1)=1
)
SELECT s.conversation_id,s.workspace_uris,i.modified,s.last_modified_time,
       i.steps,s.step_count,i.chunks,i.ids
FROM indexed i JOIN conversation_summaries s USING(conversation_id)
WHERE i.archived=0 AND s.nesting_depth=0 AND coalesce(s.parent_conversation_id,'')=''
ORDER BY i.modified DESC,s.conversation_id";

fn read(
    db: &mut Connection,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> rusqlite::Result<Coverage> {
    db.execute_batch("PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    let tx = db.transaction()?;
    let supported: bool = tx.query_row(
        "SELECT count(*)=1 AND min(version)=3 FROM search_schema_version",
        [],
        |r| r.get(0),
    )?;
    if !supported {
        return Err(rusqlite::Error::InvalidQuery);
    }

    let mut coverage = Coverage::default();
    // Never aggregate a partial index. A missing later header or chunk can
    // change both eligibility and step identity.
    let index_rows: u32 = tx.query_row(
        "SELECT count(*) FROM (SELECT rowid FROM conversations_fts
         WHERE (?1 IS NULL OR conversation_id=?1) LIMIT ?2)",
        rusqlite::params![target, MAX_INDEX_ROWS + 1],
        |r| r.get(0),
    )?;
    if index_rows > MAX_INDEX_ROWS {
        coverage.truncated = true;
        return Ok(coverage);
    }
    let mut budget = MAX_SCAN_BYTES;
    let mut index = tx.prepare(INDEX)?;
    let mut rows = index.query(rusqlite::params![target, MAX_CHUNKS])?;
    let mut chunk = tx.prepare(
        "SELECT chunk_index,chunk_first_step,chunk_last_step,
                user_body,CAST(user_step_byte_offsets AS TEXT),
                agent_body,CAST(agent_step_byte_offsets AS TEXT)
         FROM conversations_fts WHERE rowid=?1 AND conversation_id=?2",
    )?;
    while let Some(row) = rows.next()? {
        let Ok(uris) = row.get_ref(1)?.as_str() else {
            continue;
        };
        if !scoped(uris, workspace) {
            continue;
        }
        let Ok(count) = row.get::<_, u32>(6) else {
            coverage.skipped += 1;
            continue;
        };
        if count == 0 {
            continue;
        }
        if count > MAX_CHUNKS {
            coverage.truncated = true;
            continue;
        }
        match conversation(row, &mut chunk, count as usize, &mut budget) {
            Ok(Some(chat)) => {
                coverage.sessions += 1;
                visit(chat);
            }
            Ok(None) => coverage.truncated = true,
            Err(e @ rusqlite::Error::SqliteFailure(..)) => return Err(e),
            Err(_) => coverage.skipped += 1,
        }
        if budget == 0 {
            coverage.truncated = true;
            break;
        }
    }
    Ok(coverage)
}

fn scoped(uris: &str, workspace: &Path) -> bool {
    let Ok([uri]) = serde_json::from_str::<[String; 1]>(uris) else {
        return false;
    };
    let Ok(url) = Url::parse(&uri) else {
        return false;
    };
    uri.starts_with("file:///")
        && url.as_str() == uri
        && url.scheme() == "file"
        && url.host().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url
            .to_file_path()
            .is_ok_and(|path| same_workspace(&path, workspace))
}

fn conversation(
    row: &Row<'_>,
    chunk: &mut Statement<'_>,
    count: usize,
    budget: &mut usize,
) -> rusqlite::Result<Option<Conversation>> {
    let id: String = row.get(0)?;
    let step_count: u32 = row.get(4)?;
    let ids: Vec<i64> = serde_json::from_str(row.get_ref(7)?.as_str()?)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !uuid::Uuid::parse_str(&id).is_ok_and(|uuid| uuid.to_string() == id)
        || ids.len() != count
        || step_count != row.get::<_, u32>(5)?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let ns = row.get::<_, Option<i64>>(2)?.unwrap_or_default();
    let summary = row
        .get_ref(3)?
        .as_str()
        .ok()
        .and_then(|s| s.parse::<Timestamp>().ok());
    let at = if ns > 0 {
        if summary.is_some_and(|t| t.as_nanosecond() > i128::from(ns)) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Timestamp::new(ns / 1_000_000_000, (ns % 1_000_000_000) as i32).ok()
    } else {
        summary
    };
    let mut steps = Vec::new();
    let mut bytes = 0;
    let mut previous = None;
    for (n, key) in ids.into_iter().enumerate() {
        let mut rows = chunk.query(rusqlite::params![key, id])?;
        let r = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let first = u64::from(r.get::<_, u32>(1)?);
        let last = u64::from(r.get::<_, u32>(2)?);
        if n != r.get::<_, u32>(0)? as usize
            || first > last
            || last >= u64::from(step_count)
            || previous.is_some_and(|p| p >= first)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        previous = Some(last);
        let user = r.get_ref(3)?.as_str()?;
        let agent = r.get_ref(5)?.as_str()?;
        let user_map = r.get_ref(4)?.as_str_or_null()?.unwrap_or("[]");
        let agent_map = r.get_ref(6)?.as_str_or_null()?.unwrap_or("[]");
        let size = user.len() + agent.len() + user_map.len() + agent_map.len();
        bytes += size;
        *budget = budget.saturating_sub(size);
        if size > MAX_CHUNK_BYTES || bytes > MAX_SESSION_BYTES || *budget == 0 {
            return Ok(None);
        }
        let mut parts = Vec::new();
        segments(user, user_map, Speaker::User, &mut parts)?;
        segments(agent, agent_map, Speaker::Assistant, &mut parts)?;
        parts.sort_unstable_by_key(|part| part.index);
        if parts.first().map(|p| p.index) != Some(first)
            || parts.last().map(|p| p.index) != Some(last)
            || parts.windows(2).any(|p| p[0].index == p[1].index)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        for mut part in parts {
            if !part.text.is_empty() {
                part.at = at;
                steps.push(part);
            }
        }
    }
    Ok(Some(Conversation { id, steps }))
}

fn segments(
    body: &str,
    offsets: &str,
    speaker: Speaker,
    parts: &mut Vec<Step>,
) -> rusqlite::Result<()> {
    let map: Vec<(u64, usize)> =
        serde_json::from_str(offsets).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if map.is_empty() && body.is_empty() {
        return Ok(());
    }
    if map.first().map(|p| p.1) != Some(0) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    for (i, &(index, start)) in map.iter().enumerate() {
        let end = map.get(i + 1).map_or(body.len(), |p| p.1);
        if start >= end || (i > 0 && index <= map[i - 1].0) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let text = body.get(start..end).ok_or(rusqlite::Error::InvalidQuery)?;
        parts.push(Step {
            index,
            speaker,
            at: None,
            text: text.trim().to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "e275ad2e-032d-4a00-b910-776d27ac7b96";

    fn fixture() -> (tempfile::TempDir, Connection) {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join("conversation_summaries.db")).unwrap();
        db.execute_batch("
            CREATE TABLE search_schema_version(version INTEGER);
            INSERT INTO search_schema_version VALUES(3);
            CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY,workspace_uris TEXT,
                nesting_depth INTEGER,parent_conversation_id TEXT,step_count INTEGER,last_modified_time TEXT);
            CREATE VIRTUAL TABLE conversations_fts USING fts5(conversation_id UNINDEXED,
                chunk_index UNINDEXED,chunk_first_step UNINDEXED,chunk_last_step UNINDEXED,
                archived UNINDEXED,step_count UNINDEXED,last_modified_time UNINDEXED,
                user_body,user_step_byte_offsets UNINDEXED,agent_body,agent_step_byte_offsets UNINDEXED);
        ").unwrap();
        let uri = Url::from_directory_path(root.path().canonicalize().unwrap()).unwrap();
        db.execute("INSERT INTO conversation_summaries VALUES(?1,json_array(?2),0,NULL,10,'2026-01-01 00:00:00+00:00')",
            [ID,uri.as_str()]).unwrap();
        for values in [
            "1,9,9,0,0,0,'',NULL,'answer','[[9,0]]'",
            "-1,0,0,0,10,1767225600000000123,'','','',''",
            "0,0,6,0,0,0,'问'||char(10)||'again',CAST('[[0,0],[6,4]]' AS BLOB),
             '答'||char(10)||char(10),CAST('[[2,0],[4,4]]' AS BLOB)",
        ] {
            db.execute(
                &format!("INSERT INTO conversations_fts VALUES(?1,{values})"),
                [ID],
            )
            .unwrap();
        }
        (root, db)
    }

    #[test]
    fn closed_wal_creates_no_sidecars_and_live_commits_are_visible() {
        let (root, db) = fixture();
        let path = root.path().canonicalize().unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        drop(db);
        let wal = path.join("conversation_summaries.db-wal");
        let shm = path.join("conversation_summaries.db-shm");
        assert!(!wal.exists() && !shm.exists());
        let count = scan(&path, &path, None, &mut |_| {}).unwrap();
        assert_eq!(count.sessions, 1);
        assert!(!wal.exists() && !shm.exists());

        let writer = Connection::open(path.join("conversation_summaries.db")).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
            UPDATE conversations_fts SET archived=1 WHERE chunk_index=-1;",
            )
            .unwrap();
        assert!(wal.metadata().unwrap().len() > 0);
        let count = scan(&path, &path, None, &mut |_| panic!("stale archive state")).unwrap();
        assert_eq!(count.sessions, 0);
    }

    #[test]
    fn reads_sparse_source_indices_across_roles_and_chunks() {
        let (root, _db) = fixture();
        let path = root.path().canonicalize().unwrap();
        let coverage = scan(&path, &path, Some(ID), &mut |chat| {
            assert_eq!(chat.id, ID);
            let steps = chat
                .steps
                .iter()
                .map(|s| (s.index, s.text.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(steps, [(0, "问"), (2, "答"), (6, "again"), (9, "answer")]);
            assert!(matches!(chat.steps[0].speaker, Speaker::User));
            assert!(matches!(chat.steps[1].speaker, Speaker::Assistant));
            assert_eq!(
                chat.steps[3].at.unwrap().as_nanosecond(),
                1767225600000000123
            );
        })
        .unwrap();
        assert_eq!(coverage.sessions, 1);
    }

    #[test]
    fn header_and_root_summary_must_both_admit_the_session() {
        let (root, db) = fixture();
        let path = root.path().canonicalize().unwrap();
        let absent = || {
            let coverage = scan(&path, &path, None, &mut |_| panic!("out of scope")).unwrap();
            assert_eq!((coverage.sessions, coverage.skipped), (0, 0));
        };
        db.execute_batch("UPDATE conversations_fts SET archived=1 WHERE chunk_index=-1")
            .unwrap();
        absent();
        db.execute_batch(
            "UPDATE conversations_fts SET archived=0;
                          UPDATE conversation_summaries SET nesting_depth=1",
        )
        .unwrap();
        absent();
        db.execute_batch(
            "UPDATE conversation_summaries SET nesting_depth=0,
            workspace_uris=json_insert(workspace_uris,'$[#]','file:///another')",
        )
        .unwrap();
        absent();
    }

    #[test]
    fn invalid_utf8_boundaries_and_stale_chunks_never_emit_partial_turns() {
        for change in [
            "UPDATE conversations_fts SET user_step_byte_offsets='[[0,0],[6,2]]' WHERE chunk_index=0",
            "UPDATE conversations_fts SET agent_step_byte_offsets='[[2,0],[6,4]]' WHERE chunk_index=0",
            "UPDATE conversations_fts SET chunk_index=2 WHERE chunk_index=1",
            "UPDATE conversation_summaries SET step_count=11",
            "UPDATE conversation_summaries SET last_modified_time='2026-01-02 00:00:00+00:00'",
        ] {
            let (root, db) = fixture();
            let path = root.path().canonicalize().unwrap();
            db.execute_batch(change).unwrap();
            let coverage = scan(&path, &path, None, &mut |_| panic!("invalid mapping")).unwrap();
            assert_eq!(coverage.skipped, 1);
        }
    }
}
