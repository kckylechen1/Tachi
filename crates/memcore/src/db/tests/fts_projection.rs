use super::make_entry;
use crate::MemoryStore;
use rusqlite::{params, Connection};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    store: MemoryStore,
    terms: (String, String),
    symbolic: (String, String),
}

fn projection(conn: &Connection, table: &str) -> (String, String) {
    conn.query_row(
        &format!("SELECT keywords, entities FROM {table} WHERE id = 'projection'"),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("projection row")
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("scratch store");
    let path = dir.path().join("projection.db");
    let mut store = MemoryStore::open(path.to_str().unwrap()).expect("fresh store");
    let mut entry = make_entry("projection", "neutral body");
    entry.keywords = [
        "alpha",
        "beta",
        "comma,tail",
        "quote\"word",
        "back\\slash",
        "KeywordHead\nKeywordTail",
        "[brackets]",
        "",
        " edge ",
    ]
    .map(str::to_owned)
    .to_vec();
    entry.entities = ["EntityHead\nEntityTail", "entity\"quote", "entity\\slash"]
        .map(str::to_owned)
        .to_vec();
    let terms = (entry.keywords.join(" "), entry.entities.join(" "));
    let symbolic = (
        serde_json::to_string(&entry.keywords).unwrap(),
        serde_json::to_string(&entry.entities).unwrap(),
    );
    store.upsert(&entry).expect("CRUD projection");
    let fixture = Fixture {
        _dir: dir,
        path,
        store,
        terms,
        symbolic,
    };
    assert_projection(&fixture);
    fixture
}

fn assert_projection(fixture: &Fixture) {
    let conn = fixture.store.connection();
    // Column-restricted MATCH proves these terms come from the arrays, not
    // the neutral body. JSON's escaped newline used to index nKeywordTail.
    for query in [
        "keywords:alpha",
        "keywords:KeywordTail",
        "entities:EntityTail",
    ] {
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH ?1 AND id = ?2",
                params![query, "projection"],
                |row| row.get(0),
            )
            .expect("real MATCH");
        assert_eq!(hits, 1, "decoded term must remain searchable: {query}");
    }
    assert_eq!(projection(conn, "memories_fts"), fixture.terms);
    assert_eq!(
        projection(conn, "memories_symbolic_fts"),
        fixture.symbolic,
        "symbolic trigram projection deliberately retains raw JSON"
    );
}

#[test]
fn fts_projection_matches_crud_after_missing_backfill() {
    let mut f = fixture();
    f.store
        .connection()
        .execute("DELETE FROM memories_fts", [])
        .unwrap();
    assert_eq!(f.store.backfill_fts_missing().expect("missing backfill"), 1);
    assert_projection(&f);
    assert_eq!(
        f.store.backfill_fts_missing().expect("idempotent backfill"),
        0
    );
    assert_projection(&f);
    drop(f.store);
    f.store = MemoryStore::open_existing_read_write(f.path.to_str().unwrap())
        .expect("maintenance handle without schema init");
    f.store
        .connection()
        .execute("DELETE FROM memories_fts", [])
        .unwrap();
    assert_eq!(
        f.store
            .backfill_fts_missing()
            .expect("maintenance backfill"),
        1
    );
    assert_projection(&f);
}

#[test]
fn fts_projection_matches_crud_after_writable_reopen() {
    let mut f = fixture();
    f.store
        .connection()
        .execute("DELETE FROM memories_fts", [])
        .unwrap();
    drop(f.store);
    f.store = MemoryStore::open(f.path.to_str().unwrap()).expect("open-time backfill");
    assert_projection(&f);
}

#[test]
fn fts_projection_matches_crud_after_full_rebuild() {
    let mut f = fixture();
    assert_eq!(f.store.rebuild_fts_full().expect("full rebuild"), 1);
    assert_projection(&f);
}

#[test]
fn fts_projection_matches_crud_after_revision_update() {
    let mut f = fixture();
    assert!(f
        .store
        .update_with_revision(
            "projection",
            "neutral revised body",
            "neutral summary",
            "manual",
            &serde_json::json!({}),
            None,
            1
        )
        .expect("revision update"));
    assert_projection(&f);
}

#[test]
fn fts_projection_matches_crud_after_enrichment_update() {
    let mut f = fixture();
    assert!(f
        .store
        .update_enrichment_fields(
            "projection",
            Some("neutral enriched summary"),
            None,
            None,
            None,
            1
        )
        .expect("enrichment update"));
    assert_projection(&f);
}

fn projected_texts(conn: &Connection, table: &str, id: &str) -> Vec<String> {
    conn.prepare(&format!("SELECT text FROM {table} WHERE id = ?1"))
        .expect("projection lookup")
        .query_map([id], |row| row.get(0))
        .expect("projection lookup")
        .map(|text| text.expect("projection row"))
        .collect()
}

/// A fresh row skips the replacing DELETEs of its FTS sync and a stored row
/// keeps them; either way every writer leaves one row per projection, holding
/// the latest body.
#[test]
fn upserts_project_each_row_once() {
    let dir = tempfile::tempdir().expect("scratch store");
    let path = dir.path().join("fresh.db");
    let mut store = MemoryStore::open(path.to_str().unwrap()).expect("fresh store");
    store
        .upsert(&make_entry("fresh-upsert", "upsert body"))
        .expect("upsert");
    assert!(matches!(
        store
            .insert_if_absent(&make_entry("fresh-absent", "absent body"))
            .expect("insert if absent"),
        crate::db::InsertMemoryResult::Inserted
    ));
    assert!(matches!(
        store
            .upsert_idless(&make_entry("fresh-idless", "idless body"), "fresh-identity")
            .expect("id-less upsert"),
        crate::db::IdlessUpsertResult::Saved
    ));
    // Rewriting a stored row replaces its projections.
    store
        .upsert(&make_entry("fresh-upsert", "upsert body revised"))
        .expect("upsert of a stored id");
    assert!(matches!(
        store
            .upsert_idless(
                &make_entry("fresh-idless", "idless body revised"),
                "fresh-identity"
            )
            .expect("id-less upsert of a stored id"),
        crate::db::IdlessUpsertResult::Saved
    ));
    assert!(matches!(
        store
            .insert_if_absent(&make_entry("fresh-absent", "absent body rewritten"))
            .expect("insert if absent of a stored id"),
        crate::db::InsertMemoryResult::Existing
    ));
    let conn = store.connection();
    for table in ["memories_fts", "memories_symbolic_fts"] {
        let (rows, ids): (i64, i64) = conn
            .query_row(
                &format!("SELECT COUNT(*), COUNT(DISTINCT id) FROM {table}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("projection census");
        assert_eq!((rows, ids), (3, 3), "{table} holds one row per memory");
        for (id, body) in [
            ("fresh-upsert", "upsert body revised"),
            ("fresh-absent", "absent body"),
            ("fresh-idless", "idless body revised"),
        ] {
            assert_eq!(projected_texts(conn, table, id), [body]);
        }
    }
}

/// A handle that skipped schema init never ran the orphan purge, so its
/// fresh inserts keep the replacing DELETEs.
#[test]
fn unpurged_handle_replaces_a_stale_projection_row() {
    let dir = tempfile::tempdir().expect("scratch store");
    let path = dir.path().join("stale.db");
    MemoryStore::open(path.to_str().unwrap())
        .expect("fresh store")
        .upsert(&make_entry("resident", "resident body"))
        .expect("seed the schema");
    let mut store = MemoryStore::open_existing_read_write(path.to_str().unwrap())
        .expect("maintenance handle without schema init");
    let conn = store.connection();
    conn.execute(
        "INSERT INTO memories_fts(id, path, summary, text, keywords, entities)
         VALUES ('late', '', '', 'stale body', '', '')",
        [],
    )
    .expect("stale lexical row");
    conn.execute(
        "INSERT INTO memories_symbolic_fts(id, path, summary, text, keywords, entities, topic)
         VALUES ('late', '', '', 'stale body', '', '', '')",
        [],
    )
    .expect("stale symbolic row");
    store
        .upsert(&make_entry("late", "late body"))
        .expect("fresh insert on an unpurged handle");
    let conn = store.connection();
    for table in ["memories_fts", "memories_symbolic_fts"] {
        assert_eq!(
            projected_texts(conn, table, "late"),
            ["late body"],
            "{table} holds only the live body"
        );
    }
}

/// Open `path` with a counter on every VM instruction its connection runs.
fn counted_store(path: &std::path::Path, steps: &Arc<AtomicU64>) -> MemoryStore {
    let mut store = MemoryStore::open(path.to_str().unwrap()).expect("store");
    let counted = Arc::clone(steps);
    store
        .connection_mut()
        .progress_handler(
            1,
            Some(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                false
            }),
        )
        .expect("progress handler");
    store
}

/// VM instructions one fresh insert runs. The FTS sync of a fresh row used to
/// scan both projections (`memories_fts.id` is UNINDEXED), which made every
/// ingest quadratic in the store size.
fn fresh_insert_instructions(store: &mut MemoryStore, steps: &AtomicU64, id: &str) -> u64 {
    let mut entry = make_entry(id, &format!("{id} body"));
    entry.path = format!("/{id}");
    let before = steps.load(Ordering::SeqCst);
    store.insert_if_absent(&entry).expect("fresh insert");
    steps.load(Ordering::SeqCst) - before
}

#[test]
fn fresh_insert_work_is_independent_of_store_size() {
    const FILLER_ROWS: u64 = 1_500;
    let dir = tempfile::tempdir().expect("scratch store");
    let path = dir.path().join("growth.db");
    let steps = Arc::new(AtomicU64::new(0));
    // A fresh file is handed back through an identity-bound reopen.
    let mut store = counted_store(&path, &steps);
    let small = fresh_insert_instructions(&mut store, &steps, "first");
    for index in 0..FILLER_ROWS {
        fresh_insert_instructions(&mut store, &steps, &format!("filler-{index}"));
    }
    let grown = fresh_insert_instructions(&mut store, &steps, "grown");
    drop(store);
    // An existing file is initialized on the handle that is handed back.
    let mut store = counted_store(&path, &steps);
    let reopened = fresh_insert_instructions(&mut store, &steps, "reopened");
    for (handle, instructions) in [("fresh-file", grown), ("reopened", reopened)] {
        assert!(
            instructions <= small + FILLER_ROWS,
            "a fresh insert on the {handle} handle grew with the store: {small} instructions \
             over 1 row, {instructions} over {} rows",
            FILLER_ROWS + 2
        );
    }
}

#[test]
fn fts_projection_decodes_empty_arrays_and_preserves_legacy_fallback() {
    let conn = super::make_conn();
    for (raw, expected) in [
        (Some("[]"), Some("")),
        (Some("[\" left \",\"\",\"right\"]"), Some(" left   right")),
        (Some("[\"mixed\",42]"), Some("mixed ,42")),
        (Some("not [json]"), Some("not  json")),
        (Some("\tlegacy\t"), Some("\tlegacy\t")),
        (None, None),
    ] {
        let actual: Option<String> = conn
            .query_row("SELECT memcore_fts_terms(?1)", [raw], |row| row.get(0))
            .expect("projection should tolerate legacy values");
        assert_eq!(actual.as_deref(), expected, "raw={raw:?}");
    }
}
