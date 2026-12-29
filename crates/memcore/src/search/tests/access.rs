use super::*;
use crate::{MemoryStore, ReadOnlyStorePool};

#[test]
fn pooled_search_pins_snapshot_between_vector_candidates_and_hydration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pooled.db");
    let path = path.to_str().unwrap();
    let mut writer = MemoryStore::open_with_label(path, "proj").unwrap();
    let pool = ReadOnlyStorePool::from_writer(&writer, path, 2).unwrap();
    let vector = vec![1.0; 1024];
    let mut note = memory_entry("fin-note", "600519 Q2 revenue beat consensus", &[]);
    note.vector = Some(vector.clone());
    writer.upsert(&note).unwrap();

    let (selected, wait_selected) = std::sync::mpsc::channel();
    let (committed, wait_committed) = std::sync::mpsc::channel();
    std::thread::scope(move |scope| {
        scope.spawn(move || {
            let reader = pool.checkout().unwrap();
            BEFORE_HYDRATION.set(Some(Box::new(move || {
                selected.send(()).unwrap();
                wait_committed.recv().unwrap();
            })));
            let search = |query_vec| {
                reader
                    .search(
                        "unmatched_lexical_token",
                        Some(SearchOptions {
                            query_vec: Some(query_vec),
                            ..Default::default()
                        }),
                    )
                    .unwrap()
            };
            let results = search(vector.clone());
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].entry.id, "fin-note");
            assert!(results[0].score.vector > 0.0);
            assert_eq!(results[0].entry.text, note.text);
            assert_eq!(results[0].entry.vector, note.vector);
            assert!(search(vector).is_empty());
        });

        wait_selected.recv().unwrap();
        writer
            .upsert(&memory_entry(
                "fin-note",
                "unrelated macro weather memo",
                &[],
            ))
            .unwrap();
        committed.send(()).unwrap();
    });
}

#[test]
fn search_with_record_access_commits_after_read_snapshot_and_skips_mutated_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.db");
    let path = path.to_str().unwrap();
    let mut store = MemoryStore::open_with_label(path, "proj").unwrap();
    let mut external = MemoryStore::open_with_label(path, "proj").unwrap();
    let note = memory_entry("note", "SnapshotProbe original text", &[]);
    store.upsert(&note).unwrap();
    let search = || {
        store
            .search(
                "SnapshotProbe",
                Some(SearchOptions {
                    record_access: true,
                    ..Default::default()
                }),
            )
            .unwrap()
    };

    let first = search();
    let returned = &first[0].entry;
    assert_eq!((returned.access_count, returned.scored_count), (1, 1));
    let stored = external.get("note").unwrap().unwrap();
    assert_eq!((stored.access_count, stored.scored_count), (1, 1));

    BEFORE_HYDRATION.set(Some(Box::new(move || {
        external
            .upsert(&memory_entry("note", "unrelated replacement", &[]))
            .unwrap();
    })));
    let second = search();
    let snapshot = &second[0].entry;
    assert_eq!(snapshot.text, note.text);
    assert_eq!((snapshot.access_count, snapshot.scored_count), (1, 1));
    let replacement = store.get("note").unwrap().unwrap();
    assert_eq!(replacement.text, "unrelated replacement");
    // Upsert takes the incoming access_count and preserves the stored scored_count.
    assert_eq!((replacement.access_count, replacement.scored_count), (0, 1));
}

#[test]
fn hybrid_search_propagates_access_history_errors() {
    let mut conn = setup();
    insert(
        &mut conn,
        "access-history-error",
        "AccessHistoryError should not silently degrade search scoring",
        &["accesshistoryerror"],
    );
    conn.execute("DROP TABLE access_history", []).unwrap();

    let opts = SearchOptions {
        top_k: 3,
        record_access: false,
        ..Default::default()
    };
    let err = hybrid_search(&conn, "AccessHistoryError", &opts)
        .expect_err("access history query errors should propagate");
    let msg = err.to_string();
    assert!(
        msg.contains("access_history") || msg.contains("no such table"),
        "expected access_history error, got: {msg}"
    );
}

#[test]
fn hybrid_search_returns_post_record_access_fields() {
    let mut conn = setup();
    let mut entry = memory_entry(
        "access-return",
        "AccessReturnProbe unique searchable memory",
        &["access-return"],
    );
    entry.access_count = 7;
    insert_entry(&mut conn, entry);

    let opts = SearchOptions {
        top_k: 1,
        candidates_per_channel: 0,
        record_access: true,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "AccessReturnProbe", &opts).unwrap();

    assert_eq!(results[0].entry.id, "access-return");
    assert_eq!(results[0].entry.access_count, 8);
    assert!(results[0].entry.last_access.is_some());
}

#[test]
fn record_access_deduplicates_repeated_ids_before_incrementing() {
    let mut conn = setup();
    insert(
        &mut conn,
        "duplicate-access",
        "DuplicateAccessProbe unique searchable memory",
        &["duplicate-access"],
    );

    let ids = vec![
        "duplicate-access".to_string(),
        "duplicate-access".to_string(),
    ];
    let updates = record_access_with_updates(
        &conn,
        &ids,
        &ids,
        &ids,
        Some("DuplicateAccessProbe"),
        &RecallConfig::default(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(updates["duplicate-access"].access_count, 1);
    let (access_count, recall_count, scored_count): (i64, i64, i64) = conn
        .query_row(
            "SELECT access_count, recall_count, scored_count FROM memories WHERE id = ?1",
            rusqlite::params!["duplicate-access"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(access_count, 1);
    assert_eq!(recall_count, 1);
    assert_eq!(
        scored_count, 1,
        "duplicate scored IDs increment exactly once"
    );

    let history_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM access_history WHERE memory_id = ?1",
            rusqlite::params!["duplicate-access"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(history_count, 1);
}

#[test]
fn record_access_scored_only_deduplicates_and_ignores_missing_ids() {
    let mut conn = setup();
    insert(
        &mut conn,
        "scored-only-direct",
        "ScoredOnlyDirectProbe searchable memory",
        &["scoredonlydirectprobe"],
    );
    let scored_ids = vec![
        "scored-only-direct".to_string(),
        "scored-only-direct".to_string(),
        "missing-scored-id".to_string(),
    ];
    let updates = record_access_with_updates(
        &conn,
        &[],
        &scored_ids,
        &[],
        None,
        &RecallConfig::default(),
        None,
        None,
    )
    .unwrap();
    assert!(
        updates.is_empty(),
        "scored-only rows are not displayed updates"
    );
    let (scored_count, history_count): (i64, i64) = conn
        .query_row(
            "SELECT scored_count, (SELECT COUNT(*) FROM access_history WHERE memory_id = ?1) FROM memories WHERE id = ?1",
            rusqlite::params!["scored-only-direct"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(scored_count, 1);
    assert_eq!(history_count, 0);
}
