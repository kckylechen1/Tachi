use rusqlite::{functions::FunctionFlags, params, Connection, Transaction};
use std::sync::{Mutex, MutexGuard};

use crate::error::MemoryError;

/// Match CRUD's `Vec<String>::join(" ")` when projecting stored JSON arrays.
/// This query-only function adds no persistent schema dependency or authority.
pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "memcore_fts_terms",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let raw = context.get::<Option<String>>(0)?;
            Ok(raw.map(|raw| {
                serde_json::from_str::<Vec<String>>(&raw)
                    .map(|terms| terms.join(" "))
                    // Legacy malformed/non-string arrays remain readable.
                    // Preserve the old SQL replace/trim fallback, including
                    // SQL trim's ASCII-space-only behavior and NULL above.
                    .unwrap_or_else(|_| {
                        raw.replace(['[', ']', '"'], " ")
                            .trim_matches(' ')
                            .to_owned()
                    })
            }))
        },
    )
}

static FTS_SYNC_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn acquire_fts_sync_lock() -> MutexGuard<'static, ()> {
    FTS_SYNC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn sync_memories_fts(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    path: &str,
    summary: &str,
    text: &str,
    keywords_joined: &str,
    entities_joined: &str,
) -> Result<(), MemoryError> {
    // The wangfenjin/simple tokenizer has process-global Pinyin state. Keep
    // in-process FTS syncs single-file so parallel test/server writes do not
    // stampede that tokenizer while preserving the same SQL effects.
    let _fts_guard = acquire_fts_sync_lock();
    tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![id])?;
    project_memory_fts(
        tx,
        id,
        path,
        summary,
        text,
        keywords_joined,
        entities_joined,
    )
}

/// [`sync_memories_fts`] for a memory row this transaction has just inserted.
/// Nothing of that id existed before, so on a connection that purged orphan
/// projection rows ([`mark_fts_orphans_purged`]) both DELETEs would remove
/// nothing. They are far from free: `memories_fts.id` is UNINDEXED, so its
/// DELETE scans the whole table and every insert grew with the store.
pub(crate) fn sync_inserted_memory_fts(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    path: &str,
    summary: &str,
    text: &str,
    keywords_joined: &str,
    entities_joined: &str,
) -> Result<(), MemoryError> {
    let _fts_guard = acquire_fts_sync_lock();
    let purged = super::common::connection_flag_set(tx, FTS_ORPHANS_PURGED_KEY);
    if !purged {
        tx.execute("DELETE FROM memories_fts WHERE id = ?1", params![id])?;
    }
    insert_lexical_fts(
        tx,
        id,
        path,
        summary,
        text,
        keywords_joined,
        entities_joined,
    )?;
    if purged {
        insert_symbolic_fts_if_present(tx, id)
    } else {
        sync_memories_symbolic_fts(tx, id)
    }
}

/// Both FTS projections of the live `memories` row `id`.
fn project_memory_fts(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    path: &str,
    summary: &str,
    text: &str,
    keywords_joined: &str,
    entities_joined: &str,
) -> Result<(), MemoryError> {
    insert_lexical_fts(
        tx,
        id,
        path,
        summary,
        text,
        keywords_joined,
        entities_joined,
    )?;
    // Symbolic trigram index stores raw memories column bytes (JSON tags
    // included) so LIKE eligibility matches a table scan (#1331).
    sync_memories_symbolic_fts(tx, id)
}

/// Client-data key for a connection whose FTS projections hold no row for an
/// absent memory. Set only once the schema-init transaction that ran both
/// orphan passes has committed (also on the reopen that follows a fresh
/// file's init). It then holds for the connection's life: every `memories`
/// writer pairs its row delete with the projection deletes (#1335;
/// `memories_writer_census`), and a writer whose projection probe fails
/// errors out instead of committing half of that pair. An orphan can thus
/// only come from outside.
const FTS_ORPHANS_PURGED_KEY: &std::ffi::CStr = c"tachi.fts_orphans_purged";

/// See [`FTS_ORPHANS_PURGED_KEY`].
pub(crate) fn mark_fts_orphans_purged(conn: &Connection) {
    super::common::set_connection_flag(conn, FTS_ORPHANS_PURGED_KEY);
}

/// Whether the connection is [`marked as purged`] by an earlier init, as the
/// initializer of a freshly created file is when its connection is replaced.
///
/// [`marked as purged`]: mark_fts_orphans_purged()
pub(crate) fn fts_orphans_purged(conn: &Connection) -> bool {
    super::common::connection_flag_set(conn, FTS_ORPHANS_PURGED_KEY)
}

/// Refresh one row in `memories_symbolic_fts` from the live `memories` row.
/// No-op when the virtual table is absent (legacy fixtures / mid-migration).
///
/// Public so repair writers (`tachi repair` quarantine restore/purge/junk)
/// share the same tx-scoped projection as normal CRUD (#1335 oracle).
pub fn sync_memories_symbolic_fts(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<(), MemoryError> {
    if !symbolic_fts_present(conn)? {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM memories_symbolic_fts WHERE id = ?1",
        params![id],
    )?;
    insert_symbolic_fts(conn, id)
}

/// Whether `memories_symbolic_fts` exists. A failed probe is an error, never
/// absence: taking it for absence skips a projection delete, and the orphan
/// it leaves is kept by the next insert of that id on a purged connection.
pub(crate) fn symbolic_fts_present(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    #[cfg(test)]
    if probe_fault::take() {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        ));
    }
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memories_symbolic_fts'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// [`insert_symbolic_fts`] under the same absence rule as
/// [`sync_memories_symbolic_fts`].
fn insert_symbolic_fts_if_present(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<(), MemoryError> {
    if symbolic_fts_present(conn)? {
        insert_symbolic_fts(conn, id)?;
    }
    Ok(())
}

/// Snapshot import's transaction-proven empty target omits DELETE; both
/// projections still share CRUD's process-global tokenizer lock.
pub(crate) fn insert_snapshot_fts(
    tx: &Transaction<'_>,
    id: &str,
    path: &str,
    summary: &str,
    text: &str,
    keywords_joined: &str,
    entities_joined: &str,
) -> Result<(), MemoryError> {
    let _fts_guard = acquire_fts_sync_lock();
    insert_lexical_fts(
        tx,
        id,
        path,
        summary,
        text,
        keywords_joined,
        entities_joined,
    )?;
    insert_symbolic_fts(tx, id)
}

fn insert_lexical_fts(
    conn: &Connection,
    id: &str,
    path: &str,
    summary: &str,
    text: &str,
    keywords_joined: &str,
    entities_joined: &str,
) -> Result<(), MemoryError> {
    conn.execute(
        "INSERT INTO memories_fts(id, path, summary, text, keywords, entities)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![id, path, summary, text, keywords_joined, entities_joined],
    )?;
    Ok(())
}

fn insert_symbolic_fts(conn: &Connection, id: &str) -> Result<(), MemoryError> {
    conn.execute(
        r#"INSERT INTO memories_symbolic_fts(id, path, summary, text, keywords, entities, topic)
           SELECT id, path, summary, text, keywords, entities, topic
           FROM memories WHERE id = ?1"#,
        params![id],
    )?;
    Ok(())
}

/// Drop one row from `memories_symbolic_fts`. No-op when the table is absent.
pub fn delete_memories_symbolic_fts(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<(), MemoryError> {
    if !symbolic_fts_present(conn)? {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM memories_symbolic_fts WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

/// Test injection at the probe: an interrupted or unreadable `sqlite_master`
/// cannot be produced through a store connection, which authorizes what it
/// reads. Production builds do not compile this.
#[cfg(test)]
pub(crate) mod probe_fault {
    use std::cell::Cell;

    thread_local! {
        static FAIL_NEXT: Cell<bool> = const { Cell::new(false) };
    }

    /// The next symbolic-table presence probe on this thread fails. Fires
    /// once.
    pub(crate) fn arm() {
        FAIL_NEXT.with(|flag| flag.set(true));
    }

    pub(super) fn take() -> bool {
        FAIL_NEXT.with(|flag| flag.replace(false))
    }
}
