use super::*;

fn test_entry(id: &str) -> MemoryEntry {
    MemoryEntry {
        id: id.to_string(),
        path: "/facts/readonly".to_string(),
        summary: "Readonly search fixture".to_string(),
        text: "Hermes rate limit was caused by routing to the ZAI global endpoint".to_string(),
        importance: 0.8,
        timestamp: crate::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".to_string(),
        topic: "hermes-rate-limit".to_string(),
        keywords: vec!["hermes".to_string(), "rate-limit".to_string()],
        persons: vec![],
        entities: vec!["Hermes".to_string(), "ZAI".to_string()],
        location: String::new(),
        source: "test".to_string(),
        scope: "project".to_string(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: serde_json::json!({}),
        vector: None,
        retention_policy: Some("durable".to_string()),
        domain: Some("coding".to_string()),
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    }
}

#[test]
fn read_only_store_supports_stats_and_search_without_access_writes() {
    let temp = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = temp.path().to_string_lossy().to_string();

    {
        let mut store = MemoryStore::open(&db_path).expect("open writable store");
        store
            .upsert(&test_entry("readonly-search"))
            .expect("seed memory");
    }

    let store = MemoryStore::open_read_only(&db_path).expect("open read-only store");
    assert_eq!(store.stats(false).expect("stats").total, 1);

    let rows = store
        .search(
            "Hermes rate limit",
            Some(SearchOptions {
                record_access: false,
                ..Default::default()
            }),
        )
        .expect("read-only search");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entry.id, "readonly-search");
}

#[test]
fn upsert_retries_short_lived_sqlite_writer_lock() {
    let temp = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = temp.path().to_string_lossy().to_string();
    let mut store = MemoryStore::open(&db_path).expect("open writable store");
    store
        .connection()
        .busy_timeout(std::time::Duration::from_millis(1))
        .expect("short busy timeout");

    let lock_conn = rusqlite::Connection::open(&db_path).expect("open lock connection");
    lock_conn
        .busy_timeout(std::time::Duration::from_millis(1))
        .expect("lock busy timeout");
    lock_conn
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold writer lock");

    let handle = std::thread::spawn(move || store.upsert(&test_entry("lock-retry-upsert")));

    std::thread::sleep(std::time::Duration::from_millis(80));
    lock_conn.execute_batch("COMMIT;").expect("release lock");

    handle
        .join()
        .expect("upsert thread joined")
        .expect("upsert should retry after writer lock clears");

    let store = MemoryStore::open_read_only(&db_path).expect("open read-only store");
    assert!(
        store
            .get("lock-retry-upsert")
            .expect("read saved entry")
            .is_some(),
        "entry should be persisted after retry"
    );
}

#[test]
fn checkpoint_wal_truncate_reclaims_wal_file() {
    let temp = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = temp.path().to_string_lossy().to_string();
    let wal_path = format!("{db_path}-wal");

    let mut store = MemoryStore::open(&db_path).expect("open writable store");
    for i in 0..50 {
        store
            .upsert(&test_entry(&format!("wal-{i}")))
            .expect("seed memory");
    }
    let wal_before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

    store
        .checkpoint_wal_truncate()
        .expect("checkpoint should succeed");

    let wal_after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert!(
        wal_after <= wal_before,
        "TRUNCATE checkpoint must never grow the WAL (before={wal_before}, after={wal_after})"
    );
    if wal_before > 0 {
        assert_eq!(
            wal_after, 0,
            "with this store as the only connection, TRUNCATE must fully reclaim the WAL"
        );
    }
}

#[test]
fn run_optimize_refreshes_planner_statistics() {
    let temp = tempfile::NamedTempFile::new().expect("temp db");
    let db_path = temp.path().to_string_lossy().to_string();

    let mut store = MemoryStore::open(&db_path).expect("open writable store");
    for i in 0..50 {
        store
            .upsert(&test_entry(&format!("optimize-{i}")))
            .expect("seed memory");
    }

    store
        .run_optimize()
        .expect("PRAGMA optimize should succeed");

    // PRAGMA optimize's ANALYZE-equivalent effect is observable via
    // sqlite_stat1: it should now carry at least one row for `memories`,
    // giving the planner real selectivity data instead of guessing.
    let stat_rows: i64 = store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'memories'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    assert!(
        stat_rows > 0,
        "PRAGMA optimize should populate sqlite_stat1 for the memories table"
    );

    // Idempotent / repeat-safe: calling it again on the same connection
    // must not error.
    store
        .run_optimize()
        .expect("PRAGMA optimize should be safe to call repeatedly");
}

#[test]
fn compact_fts_merges_rewritten_indexes_without_changing_matches() {
    let mut store = MemoryStore::open_in_memory().expect("open store");
    let mut entry = test_entry("compact-rewritten");
    for round in 0..60 {
        entry.text = format!("compaction needle round{round}");
        store.upsert(&entry).expect("rewrite memory");
        store
            .upsert(&test_entry(&format!("compact-{round}")))
            .expect("seed memory");
    }
    // Pin the fragmented state: which writes trigger a merge is FTS5's choice.
    let segments = |store: &MemoryStore, table: &str| -> i64 {
        store
            .connection()
            .query_row(
                &format!("SELECT COUNT(DISTINCT segid) FROM {table}_idx"),
                [],
                |row| row.get(0),
            )
            .expect("count segments")
    };
    let matches = |store: &MemoryStore, table: &str| -> Vec<String> {
        store
            .connection()
            .prepare(&format!(
                "SELECT id FROM {table} WHERE {table} MATCH 'needle' ORDER BY id"
            ))
            .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
            .expect("match")
    };
    let tables = ["memories_fts", "memories_symbolic_fts"];
    let fragmented = tables
        .iter()
        .filter(|table| segments(&store, table) > 4)
        .count();
    assert!(fragmented > 0, "fixture must fragment at least one index");
    let before = tables.map(|table| matches(&store, table));
    assert!(before[0].contains(&"compact-rewritten".to_string()));

    assert_eq!(store.compact_fts().expect("compact"), fragmented);

    for table in tables {
        assert!(segments(&store, table) <= 4, "{table} stays fragmented");
    }
    assert_eq!(tables.map(|table| matches(&store, table)), before);
    assert_eq!(store.compact_fts().expect("idle compact"), 0);
}

#[test]
fn save_derived_with_id_upserts_existing_row() {
    let store = MemoryStore::open_in_memory().expect("open in-memory store");
    let metadata = serde_json::json!({"version": 1});

    store
        .save_derived_with_id(
            "stable-derived",
            "first",
            "/derived/stable",
            "first summary",
            0.4,
            "test_source",
            "project",
            &metadata,
        )
        .expect("initial derived save");
    store
        .save_derived_with_id(
            "stable-derived",
            "second",
            "/derived/stable",
            "second summary",
            0.9,
            "test_source",
            "project",
            &serde_json::json!({"version": 2}),
        )
        .expect("upsert derived save");

    let rows = store
        .list_derived_by_source("test_source", "/derived", 10)
        .expect("list derived");
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["id"], "stable-derived");
    assert_eq!(rows[0]["text"], "second");
    assert_eq!(rows[0]["summary"], "second summary");
    assert_eq!(rows[0]["importance"], 0.9);
}

/// The prefix names a path: it matches itself and what lies below it, never a
/// sibling whose name merely starts with the same characters.
#[test]
fn list_derived_by_source_matches_the_prefix_as_a_path_segment() {
    let store = MemoryStore::open_in_memory().expect("open in-memory store");
    for (id, path) in [
        ("derived-at-prefix", "/derived"),
        ("derived-below-prefix", "/derived/child"),
        ("derived-sibling", "/derived-x/child"),
    ] {
        store
            .save_derived_with_id(
                id,
                "text",
                path,
                "summary",
                0.5,
                "test_source",
                "project",
                &serde_json::json!({}),
            )
            .expect("save derived");
    }

    let rows = store
        .list_derived_by_source("test_source", "/derived", 10)
        .expect("list derived");
    let mut ids: Vec<&str> = rows
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    ids.sort();

    assert_eq!(ids, vec!["derived-at-prefix", "derived-below-prefix"]);
}

#[test]
fn metadata_stats_counts_total_and_coverage_in_one_query() {
    let mut store = MemoryStore::open_in_memory().expect("open in-memory store");

    let mut complete = test_entry("metadata-complete");
    complete.keywords = vec!["hermes".to_string()];
    complete.entities = vec!["ZAI".to_string()];
    store.upsert(&complete).expect("seed complete metadata");

    let mut keywords_only = test_entry("metadata-keywords-only");
    keywords_only.keywords = vec!["routing".to_string()];
    keywords_only.entities = vec![];
    store
        .upsert(&keywords_only)
        .expect("seed keywords-only metadata");

    let mut missing = test_entry("metadata-missing");
    missing.keywords = vec![];
    missing.entities = vec!["Tachi".to_string()];
    store.upsert(&missing).expect("seed missing metadata");

    let mut extracted_no_entities = test_entry("metadata-extracted-no-entities");
    extracted_no_entities.keywords = vec!["routing".to_string()];
    extracted_no_entities.entities = vec![];
    extracted_no_entities.metadata = serde_json::json!({
        "enrichment": {"invocations": {"metadata": {"model": "extract"}}}
    });
    store
        .upsert(&extracted_no_entities)
        .expect("seed extracted row without entities");

    assert_eq!(store.metadata_stats().expect("metadata stats"), (4, 3));
    // Caller keywords alone do not count as extraction; a recorded metadata
    // invocation does, even when it found no entity.
    let pending: Vec<String> = store
        .entries_missing_metadata()
        .expect("missing metadata entries")
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(pending, vec!["metadata-keywords-only", "metadata-missing"]);
}

#[test]
fn metadata_extraction_pending_ignores_caller_keywords_until_extraction_runs() {
    use crate::store::enrichment::metadata_extraction_pending;
    let tags = vec!["eng-checkpoint".to_string()];
    let none = serde_json::json!({});
    let extracted = serde_json::json!({"enrichment": {"invocations": {"metadata": {}}}});

    assert!(metadata_extraction_pending(&[], &[], &none));
    assert!(metadata_extraction_pending(&tags, &[], &none));
    assert!(!metadata_extraction_pending(&tags, &[], &extracted));
    assert!(!metadata_extraction_pending(
        &tags,
        &["Tachi".to_string()],
        &none
    ));
    assert!(metadata_extraction_pending(
        &[],
        &["Tachi".to_string()],
        &extracted
    ));
}

#[test]
fn metadata_extraction_pending_sql_matches_rust_on_malformed_columns() {
    use crate::store::enrichment::{metadata_extraction_pending, METADATA_EXTRACTION_PENDING_SQL};
    // Parse columns the way `row_to_entry` does: bad lists and bad metadata
    // fall back to empty.
    fn list(raw: &str) -> Vec<String> {
        serde_json::from_str(raw).unwrap_or_default()
    }
    fn object(raw: &str) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .filter(serde_json::Value::is_object)
            .unwrap_or_else(|| serde_json::json!({}))
    }
    let conn = rusqlite::Connection::open_in_memory().expect("open");
    conn.execute_batch("CREATE TABLE memories (keywords TEXT, entities TEXT, metadata TEXT)")
        .expect("create");
    let keyword_cases = [
        "",
        "[]",
        "[ ]",
        "null",
        "{bad",
        "[1]",
        "[\"a\",1]",
        "[\"tag\"]",
    ];
    let entity_cases = ["[]", "null", "[1]", "[\"Tachi\"]"];
    let metadata_cases = [
        "{}",
        "not json",
        r#"{"enrichment":{"invocations":{"metadata":{"model":"m"}}}}"#,
        r#"{"enrichment":{"invocations":{"metadata":null}}}"#,
        r#"{"enrichment":{"metadata_status":"attempted"}}"#,
    ];
    for keywords in keyword_cases {
        for entities in entity_cases {
            for metadata in metadata_cases {
                let sql: bool = conn
                    .query_row(
                        &format!(
                            "SELECT {METADATA_EXTRACTION_PENDING_SQL} \
                             FROM (SELECT ?1 AS keywords, ?2 AS entities, ?3 AS metadata)"
                        ),
                        rusqlite::params![keywords, entities, metadata],
                        |row| row.get(0),
                    )
                    .expect("evaluate predicate");
                let rust = metadata_extraction_pending(
                    &list(keywords),
                    &list(entities),
                    &object(metadata),
                );
                assert_eq!(
                    sql, rust,
                    "keywords={keywords:?} entities={entities:?} metadata={metadata:?}"
                );
            }
        }
    }
}

#[test]
fn mark_metadata_extraction_attempted_is_revision_checked_and_stops_pending() {
    let mut store = MemoryStore::open_in_memory().expect("open in-memory store");
    let mut tagged = test_entry("tagged-no-entities");
    tagged.entities = vec![];
    store.upsert(&tagged).expect("seed tagged row");
    let revision = store.get(&tagged.id).unwrap().unwrap().revision;

    assert!(!store
        .mark_metadata_extraction_attempted(&tagged.id, revision + 1)
        .expect("stale mark"));
    assert_eq!(store.entries_missing_metadata().unwrap().len(), 1);

    assert!(store
        .mark_metadata_extraction_attempted(&tagged.id, revision)
        .expect("mark"));
    assert!(store.entries_missing_metadata().unwrap().is_empty());

    let mut odd = test_entry("tagged-odd-enrichment");
    odd.entities = vec![];
    odd.metadata = serde_json::json!({"enrichment": "legacy-string"});
    store.upsert(&odd).expect("seed odd metadata row");
    let revision = store.get(&odd.id).unwrap().unwrap().revision;
    assert!(
        !store
            .mark_metadata_extraction_attempted(&odd.id, revision)
            .expect("mark odd"),
        "a marker that json_set could not place must not report success"
    );
}

#[test]
fn attempted_marker_follows_metadata_across_resaves() {
    let mut store = MemoryStore::open_in_memory().expect("open in-memory store");
    let mut tagged = test_entry("tagged-resave");
    tagged.entities = vec![];
    store.upsert(&tagged).expect("seed");
    let revision = store.get(&tagged.id).unwrap().unwrap().revision;
    assert!(store
        .mark_metadata_extraction_attempted(&tagged.id, revision)
        .expect("mark"));

    // Round-tripping the stored entry keeps the marker, like the metadata
    // receipt: the row stays extracted.
    let mut stored = store.get(&tagged.id).unwrap().unwrap();
    stored.text = "edited body, metadata carried over".to_string();
    store.upsert(&stored).expect("round-trip resave");
    assert!(store.entries_missing_metadata().unwrap().is_empty());

    // A save with fresh metadata drops it, so the new content is extracted.
    let mut fresh = store.get(&tagged.id).unwrap().unwrap();
    fresh.text = "rewritten body with fresh metadata".to_string();
    fresh.metadata = serde_json::json!({});
    store.upsert(&fresh).expect("fresh resave");
    let pending: Vec<String> = store
        .entries_missing_metadata()
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(pending, vec![tagged.id.clone()]);
}

fn ordinary_mcp_note(id: &str) -> MemoryEntry {
    let mut entry = test_entry(id);
    entry.source = "mcp".into();
    entry
}

#[test]
fn edit_active_memory_updates_body_and_search_projections_at_one_revision() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let mut store = MemoryStore::open(temp.path().to_str().unwrap()).unwrap();
    let mut entry = ordinary_mcp_note("editable");
    entry.text = "obsoleteword".into();
    entry.metadata = serde_json::json!({"context": {"keep": true}});
    entry.vector = Some(vec![0.11; 1024]);
    store.upsert(&entry).unwrap();
    let before = store.get(&entry.id).unwrap().unwrap();
    assert_eq!(before.source, "external:mcp");
    let vector_count = |store: &MemoryStore| -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memories_vec WHERE id = 'editable'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    if store.vec_available {
        assert_eq!(vector_count(&store), 1);
    }
    let revision = store
        .edit_active_memory(&entry.id, before.revision, Some("replacementword"))
        .unwrap();
    assert_eq!(revision, before.revision + 1);
    for text in [Some("stale overwrite"), None] {
        assert!(matches!(
            store.edit_active_memory(&entry.id, before.revision, text),
            Err(MemoryError::InvalidArg(_))
        ));
    }
    let after = store.get(&entry.id).unwrap().unwrap();
    assert_eq!(after.revision, revision);
    assert_eq!(after.text, "replacementword");
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.summary, before.summary);
    assert_eq!(after.path, before.path);
    assert_eq!(after.scope, before.scope);
    assert_eq!(after.source, before.source);
    assert_eq!(after.domain, before.domain);
    if store.vec_available {
        assert_eq!(vector_count(&store), 0);
    }
    for (word, count) in [("obsoleteword", 0), ("replacementword", 1)] {
        let hits: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH ?1 AND id = 'editable'",
                [word],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hits, count);
    }
}

#[test]
fn edit_active_memory_forget_is_reversible_and_never_creates_or_revives() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let mut store = MemoryStore::open(temp.path().to_str().unwrap()).unwrap();
    let mut entry = ordinary_mcp_note("forgettable");
    entry.retention_policy = None;
    let try_missing = |store: &mut MemoryStore, revision| {
        assert!(matches!(
            store.edit_active_memory(&entry.id, revision, Some("unexpected")),
            Err(MemoryError::NotFound(_))
        ));
    };
    try_missing(&mut store, 1);
    assert!(store.get_with_options(&entry.id, true).unwrap().is_none());
    store.upsert(&entry).unwrap();
    let revision = store.edit_active_memory(&entry.id, 1, None).unwrap();
    assert_eq!(revision, 2);
    try_missing(&mut store, revision);
    assert!(store.get(&entry.id).unwrap().is_none());
    assert!(store
        .restore_archived_if_revision(&entry.id, revision)
        .unwrap());
    assert_eq!(store.get(&entry.id).unwrap().unwrap().text, entry.text);
}

#[test]
fn edit_active_memory_refuses_protected_and_internal_rows() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let mut store = MemoryStore::open(temp.path().to_str().unwrap()).unwrap();
    let mut internal = ordinary_mcp_note("internal");
    internal.path = "/anchors/people/example".into();
    internal.retention_policy = None;
    let mut pinned = ordinary_mcp_note("pinned");
    pinned.retention_policy = Some("pinned".into());
    let mut permanent = ordinary_mcp_note("permanent");
    permanent.retention_policy = Some("permanent".into());
    let mut expired = ordinary_mcp_note("expired");
    expired.valid_until = Some("2001-01-01T00:00:00Z".into());
    store.upsert(&expired).unwrap();
    assert!(matches!(
        store.edit_active_memory(&expired.id, 1, None),
        Err(MemoryError::NotFound(_))
    ));
    let mut capture = ordinary_mcp_note("session");
    capture.source = "capture_session".into();
    capture.retention_policy = Some("ephemeral".into());
    capture.metadata = serde_json::json!({
        "capture_replay_key": "capture-replay:session",
        "provenance": {"tool_name": "capture_session", "source_kind": "session_capture",
                       "model_invocation": {"id": "receipt"}}
    });
    let mut receipt = ordinary_mcp_note("historical-receipt");
    receipt.metadata = serde_json::json!({"provenance": {
        "tool_name": "save_memory", "source_kind": "memory_write",
        "model_invocation": {"id": "preserved"}
    }});
    let mut dated = ordinary_mcp_note("dated");
    dated.path = "/agent/checkpoints/2026-12-21".into();
    let mut custom = ordinary_mcp_note("custom");
    custom.keywords = vec!["checkpoint".into(), "agent-session".into()];
    let mut other = ordinary_mcp_note("other");
    other.source = "external:mcp_other".into();
    for entry in [
        internal, pinned, permanent, capture, receipt, dated, custom, other,
    ] {
        store.upsert(&entry).unwrap();
        for text in [Some("unexpected"), None] {
            assert!(matches!(
                store.edit_active_memory(&entry.id, 1, text),
                Err(MemoryError::InvalidArg(_))
            ));
        }
        assert_eq!(store.get(&entry.id).unwrap().unwrap().revision, 1);
    }
}
