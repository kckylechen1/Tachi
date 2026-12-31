//! Append-only revision history for ordinary memory edits, archives, restores, and rollbacks.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::MemoryError;

use super::common::now_utc_iso;

/// One immutable revision history row from `memory_revisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRevision {
    pub id: i64,
    pub memory_id: String,
    pub revision: i64,
    pub event_type: String,
    pub previous_text: String,
    pub new_text: String,
    pub archived: bool,
    pub actor: String,
    pub reason: String,
    pub created_at: String,
}

/// Migration v49 (Portable): create `memory_revisions` and its `(memory_id, revision DESC)` index.
pub(crate) fn migrate_v49_memory_revisions(conn: &Connection) -> Result<(), MemoryError> {
    conn.execute_batch(super::schema::MEMORY_REVISIONS_DDL)?;
    Ok(())
}

/// Append one immutable row to `memory_revisions` inside an active transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_memory_revision_within_tx(
    tx: &Connection,
    memory_id: &str,
    revision: i64,
    event_type: &str,
    previous_text: &str,
    new_text: &str,
    archived: bool,
    actor: &str,
    reason: &str,
    created_at: Option<&str>,
) -> Result<(), MemoryError> {
    let ts_owned;
    let created_at = match created_at {
        Some(ts) if !ts.is_empty() => ts,
        _ => {
            ts_owned = now_utc_iso();
            &ts_owned
        }
    };
    tx.execute(
        "INSERT INTO memory_revisions
            (memory_id, revision, event_type, previous_text, new_text, archived, actor, reason, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            memory_id,
            revision,
            event_type,
            previous_text,
            new_text,
            i64::from(archived),
            actor,
            reason,
            created_at,
        ],
    )?;
    Ok(())
}

/// Resolve the text snapshot of `target_revision` for `memory_id`.
///
/// Looks up `new_text` on the exact `revision = target_revision` row first.
/// If no row exists for `target_revision` (for example, `target_revision == 1`
/// before the first edit), falls back to `previous_text` on the immediately
/// following revision row (`revision = target_revision + 1`).
pub(crate) fn resolve_revision_text_within_tx(
    tx: &Connection,
    memory_id: &str,
    target_revision: i64,
) -> Result<Option<String>, MemoryError> {
    if target_revision < 1 {
        return Ok(None);
    }
    let exact: Option<String> = tx
        .query_row(
            "SELECT new_text
             FROM memory_revisions
             WHERE memory_id = ?1 AND revision = ?2
             ORDER BY id DESC
             LIMIT 1",
            params![memory_id, target_revision],
            |row| row.get(0),
        )
        .optional()?;
    if exact.is_some() {
        return Ok(exact);
    }
    let Some(next_revision) = target_revision.checked_add(1) else {
        return Ok(None);
    };
    let prior: Option<String> = tx
        .query_row(
            "SELECT previous_text
             FROM memory_revisions
             WHERE memory_id = ?1 AND revision = ?2
             ORDER BY id ASC
             LIMIT 1",
            params![memory_id, next_revision],
            |row| row.get(0),
        )
        .optional()?;
    Ok(prior)
}

/// List revision rows for `memory_id` in descending revision order with pagination.
pub(crate) fn list_memory_revisions(
    conn: &Connection,
    memory_id: &str,
    limit: usize,
    offset: usize,
) -> Result<(Vec<MemoryRevision>, usize), MemoryError> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memory_revisions WHERE memory_id = ?1",
        params![memory_id],
        |row| row.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT id, memory_id, revision, event_type, previous_text, new_text,
                archived, actor, reason, created_at
         FROM memory_revisions
         WHERE memory_id = ?1
         ORDER BY revision DESC, id DESC
         LIMIT ?2 OFFSET ?3",
    )?;
    let rows = stmt
        .query_map(params![memory_id, limit as i64, offset as i64], |row| {
            let archived_int: i64 = row.get(6)?;
            Ok(MemoryRevision {
                id: row.get(0)?,
                memory_id: row.get(1)?,
                revision: row.get(2)?,
                event_type: row.get(3)?,
                previous_text: row.get(4)?,
                new_text: row.get(5)?,
                archived: archived_int != 0,
                actor: row.get(7)?,
                reason: row.get(8)?,
                created_at: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((rows, total.max(0) as usize))
}

#[cfg(test)]
mod tests {
    use crate::{MemoryEntry, MemoryError, MemoryStore};

    fn ordinary_note(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            path: "/notes/test".to_string(),
            summary: format!("summary: {text}"),
            text: text.to_string(),
            importance: 0.7,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            valid_from: "2026-01-01T00:00:00Z".to_string(),
            valid_until: None,
            category: "note".to_string(),
            topic: "testing".to_string(),
            keywords: vec!["test".to_string()],
            entities: vec![],
            persons: vec![],
            location: String::new(),
            source: "mcp".to_string(),
            scope: "project".to_string(),
            archived: false,
            access_count: 0,
            last_access: None,
            scored_count: 0,
            last_use_at: None,
            vector: Some(vec![0.1; 1024]),
            revision: 1,
            metadata: serde_json::json!({}),
            retention_policy: Some("durable".to_string()),
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "active".to_string(),
        }
    }

    #[test]
    fn revisions_record_update_archive_restore_rollback_and_permanent_delete_cleans_up() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        store
            .upsert(&ordinary_note("note-1", "initial body v1"))
            .unwrap();
        store
            .upsert(&ordinary_note("note-2", "other note body"))
            .unwrap();

        // Revision 1 -> 2: text update
        let (rev2, _) = store
            .edit_active_memory_with_meta(
                "note-1",
                1,
                Some("updated body v2"),
                "mcp",
                "clarify detail",
                |_, _| Ok(()),
            )
            .unwrap();
        assert_eq!(rev2, 2);

        // Revision 2 -> 3: soft archive
        let (rev3, _) = store
            .edit_active_memory_with_meta("note-1", 2, None, "mcp", "retire note", |_, _| Ok(()))
            .unwrap();
        assert_eq!(rev3, 3);
        assert!(store.get("note-1").unwrap().is_none());
        let archived = store.get_with_options("note-1", true).unwrap().unwrap();
        assert!(archived.archived);
        assert_eq!(archived.revision, 3);

        // Revision 3 -> 4: unarchive restore (target_revision = None)
        let (rev4, updated) = store
            .restore_memory_with("note-1", 3, None, "cli", "unarchive", |_, _| Ok(()))
            .unwrap();
        assert_eq!(rev4, 4);
        assert!(updated.is_some());
        let active = store.get("note-1").unwrap().unwrap();
        assert!(!active.archived);
        assert_eq!(active.text, "updated body v2");
        assert_eq!(active.revision, 4);

        // Revision 4 -> 5: rollback to revision 1 (reconstructed from rev 2's previous_text)
        let (rev5, rolled_back) = store
            .restore_memory_with("note-1", 4, Some(1), "mcp", "revert to v1", |_, _| Ok(()))
            .unwrap();
        assert_eq!(rev5, 5);
        let rolled_back = rolled_back.expect("rollback returns updated entry");
        assert_eq!(rolled_back.text, "initial body v1");
        assert!(rolled_back.vector.is_none(), "rollback clears stale vector");
        let after_rollback = store.get("note-1").unwrap().unwrap();
        assert_eq!(after_rollback.text, "initial body v1");
        assert_eq!(after_rollback.revision, 5);

        // List revisions in descending order with pagination
        let (all, total) = store.list_memory_revisions("note-1", 20, 0).unwrap();
        assert_eq!(total, 4);
        assert_eq!(all.len(), 4);
        assert_eq!(
            all.iter()
                .map(|r| (r.revision, r.event_type.as_str(), r.archived))
                .collect::<Vec<_>>(),
            vec![
                (5, "rollback", false),
                (4, "restore", false),
                (3, "archive", true),
                (2, "update", false),
            ]
        );
        assert_eq!(all[0].previous_text, "updated body v2");
        assert_eq!(all[0].new_text, "initial body v1");
        assert_eq!(all[0].reason, "revert to v1");
        assert_eq!(all[3].previous_text, "initial body v1");
        assert_eq!(all[3].new_text, "updated body v2");

        let (page, page_total) = store.list_memory_revisions("note-1", 2, 1).unwrap();
        assert_eq!(page_total, 4);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].revision, 4);
        assert_eq!(page[1].revision, 3);

        // Record a revision on note-2 so we verify permanent delete only removes note-1's rows
        store
            .edit_active_memory_with_meta("note-2", 1, Some("other note v2"), "mcp", "", |_, _| {
                Ok(())
            })
            .unwrap();

        // Permanent deletion removes all memory_revisions rows for note-1
        assert!(store.delete("note-1").unwrap());
        let (after_del, after_total) = store.list_memory_revisions("note-1", 20, 0).unwrap();
        assert_eq!(after_total, 0);
        assert!(after_del.is_empty());

        let (note2_revs, note2_total) = store.list_memory_revisions("note-2", 20, 0).unwrap();
        assert_eq!(note2_total, 1);
        assert_eq!(note2_revs.len(), 1);
    }

    #[test]
    fn restore_enforces_optimistic_concurrency_and_protected_guards() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        store
            .upsert(&ordinary_note("note-guard", "body v1"))
            .unwrap();
        store
            .edit_active_memory_with_meta("note-guard", 1, None, "mcp", "", |_, _| Ok(()))
            .unwrap();

        // Stale expected_revision fails with conflict
        let err = store
            .restore_memory_with("note-guard", 1, None, "mcp", "", |_, _| Ok(()))
            .unwrap_err();
        assert!(err.to_string().contains("revision"), "{err}");

        // Unknown target_revision fails
        let err = store
            .restore_memory_with("note-guard", 2, Some(99), "mcp", "", |_, _| Ok(()))
            .unwrap_err();
        assert!(matches!(err, MemoryError::NotFound(_)), "{err}");

        // Protected memory cannot be restored via ordinary edit path
        let mut checkpoint = ordinary_note("ckpt-1", "checkpoint body");
        checkpoint.path = "/agent/checkpoints/session-1".to_string();
        checkpoint.archived = true;
        store.upsert(&checkpoint).unwrap();
        let err = store
            .restore_memory_with("ckpt-1", 1, None, "mcp", "", |_, _| Ok(()))
            .unwrap_err();
        assert!(matches!(err, MemoryError::InvalidArg(_)), "{err}");
    }
}
