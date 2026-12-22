use super::*;

#[test]
fn hybrid_hides_superseded_by_default() {
    let mut conn = setup();
    insert(
        &mut conn,
        "old",
        "TrendLock protects trends using the stale rule",
        &["trendlock"],
    );
    insert(
        &mut conn,
        "new",
        "TrendLock protects trends using the canonical rule",
        &["trendlock"],
    );
    crate::db::supersede_memory(&conn, "old", "new").unwrap();

    let opts = SearchOptions {
        top_k: 5,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "TrendLock", &opts).unwrap();
    let ids = results
        .into_iter()
        .map(|result| result.entry.id)
        .collect::<Vec<_>>();
    assert!(ids.contains(&"new".to_string()));
    assert!(!ids.contains(&"old".to_string()));
}

#[test]
fn deep_path_search_requires_explicit_superseded_opt_in() {
    let mut conn = setup();
    let mut old = memory_entry(
        "old-path-memory",
        "DeepScopeNeedle old clean-cli integration rule",
        &["deepscopeneedle"],
    );
    old.path = "/scratch/tachi/clean-cli-integration".to_string();
    insert_entry(&mut conn, old);
    let mut new = memory_entry(
        "new-release-memory",
        "DeepScopeNeedle current clean-cli integration rule",
        &["deepscopeneedle"],
    );
    new.path = "/scratch/tachi/clean-cli-integration".to_string();
    insert_entry(&mut conn, new);
    crate::db::supersede_memory(&conn, "old-path-memory", "new-release-memory").unwrap();

    let mut opts = SearchOptions {
        top_k: 5,
        path_prefix: Some("/scratch/tachi/clean-cli-integration".to_string()),
        record_access: false,
        include_superseded: false,
        ..Default::default()
    };
    let current = hybrid_search(&conn, "DeepScopeNeedle", &opts).unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].entry.id, "new-release-memory");

    opts.include_superseded = true;
    let history = hybrid_search(&conn, "DeepScopeNeedle", &opts).unwrap();
    let ids = history
        .iter()
        .map(|result| result.entry.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"old-path-memory"));
    assert!(ids.contains(&"new-release-memory"));
    assert_eq!(
        history
            .iter()
            .find(|result| result.entry.id == "old-path-memory")
            .unwrap()
            .superseded_by
            .as_deref(),
        Some("new-release-memory")
    );
}

#[test]
fn hybrid_search_respects_as_of_validity_window() {
    let mut conn = setup();
    let mut old = memory_entry("temporal-old", "TemporalHybridNeedle old memory", &[]);
    old.valid_from = "2026-01-01T00:00:00Z".to_string();
    old.valid_until = Some("2026-02-01T00:00:00Z".to_string());
    upsert(&mut conn, &old, false).unwrap();

    let mut new = memory_entry("temporal-new", "TemporalHybridNeedle new memory", &[]);
    new.valid_from = "2026-02-01T00:00:00Z".to_string();
    upsert(&mut conn, &new, false).unwrap();

    let january = hybrid_search(
        &conn,
        "TemporalHybridNeedle",
        &SearchOptions {
            top_k: 5,
            record_access: false,
            as_of: Some("2026-01-15T00:00:00.000Z".to_string()),
            ..Default::default()
        },
    )
    .unwrap()
    .into_iter()
    .map(|result| result.entry.id)
    .collect::<Vec<_>>();
    assert!(january.contains(&"temporal-old".to_string()));
    assert!(!january.contains(&"temporal-new".to_string()));

    let march = hybrid_search(
        &conn,
        "TemporalHybridNeedle",
        &SearchOptions {
            top_k: 5,
            record_access: false,
            as_of: Some("2026-03-01T00:00:00.000Z".to_string()),
            ..Default::default()
        },
    )
    .unwrap()
    .into_iter()
    .map(|result| result.entry.id)
    .collect::<Vec<_>>();
    assert!(!march.contains(&"temporal-old".to_string()));
    assert!(march.contains(&"temporal-new".to_string()));
}

#[test]
fn hybrid_search_rejects_sqlite_unrepresentable_as_of_with_candidates() {
    let mut conn = setup();
    insert(
        &mut conn,
        "sqlite-range-candidate",
        "SQLiteRangeNeedle ordinary result",
        &["sqlite-range"],
    );
    // Keep one legacy row eligible under the existing lexical SQL predicate:
    // the normalized +10000 instant begins with '+', so ordinary digit-led
    // timestamps sort after it before SQLite representability is considered.
    conn.execute(
        "UPDATE memories SET timestamp = '', valid_from = '' WHERE id = 'sqlite-range-candidate'",
        [],
    )
    .unwrap();

    let error = hybrid_search(
        &conn,
        "SQLiteRangeNeedle",
        &SearchOptions {
            top_k: 5,
            graph_expand_hops: 1,
            record_access: false,
            // Six-digit signed year: parses under jiff, below SQLite's
            // julianday domain, so the julianday gate rejects it.
            as_of: Some("-004713-01-01T00:00:00Z".to_string()),
            ..Default::default()
        },
    )
    .expect_err("SQLite-unrepresentable as_of must fail before graph errors are suppressed");

    assert!(
        matches!(
            error,
            MemoryError::InvalidArg(ref message)
                if message.contains("outside the SQLite julianday range")
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn hybrid_search_rejects_sqlite_unrepresentable_as_of_without_candidates() {
    let conn = setup();
    let error = hybrid_search(
        &conn,
        "SQLiteRangeNeedleNoCandidates",
        &SearchOptions {
            graph_expand_hops: 1,
            record_access: false,
            as_of: Some("-004713-01-01T00:00:00Z".to_string()),
            ..Default::default()
        },
    )
    .expect_err("SQLite-unrepresentable as_of must fail before the empty-candidate return");

    assert!(
        matches!(
            error,
            MemoryError::InvalidArg(ref message)
                if message.contains("outside the SQLite julianday range")
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn supersede_closes_open_valid_until_for_point_in_time_recall() {
    let mut conn = setup();
    let mut old = memory_entry("sup-old", "SupersedeNeedle old memory", &[]);
    old.valid_from = "2020-01-01T00:00:00Z".to_string();
    upsert(&mut conn, &old, false).unwrap();
    let new = memory_entry("sup-new", "SupersedeNeedle new memory", &[]);
    upsert(&mut conn, &new, false).unwrap();

    // Before supersession the row's validity window is open.
    let before: Option<String> = conn
        .query_row(
            "SELECT valid_until FROM memories WHERE id = 'sup-old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(before.is_none(), "valid_until should start open");

    crate::db::supersede_memory(&conn, "sup-old", "sup-new").unwrap();

    // After supersession valid_until is closed, so `as_of` after that time
    // prefers the superseding row instead of returning the stale fact.
    let after: Option<String> = conn
        .query_row(
            "SELECT valid_until FROM memories WHERE id = 'sup-old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        after.is_some(),
        "supersede_memory must close valid_until at supersession time"
    );
}

#[test]
fn supersede_preserves_explicit_valid_until() {
    let mut conn = setup();
    let mut old = memory_entry("sup-old2", "SupersedeNeedle2 old memory", &[]);
    old.valid_from = "2020-01-01T00:00:00Z".to_string();
    old.valid_until = Some("2021-06-01T00:00:00Z".to_string());
    upsert(&mut conn, &old, false).unwrap();
    let new = memory_entry("sup-new2", "SupersedeNeedle2 new memory", &[]);
    upsert(&mut conn, &new, false).unwrap();

    crate::db::supersede_memory(&conn, "sup-old2", "sup-new2").unwrap();

    // COALESCE keeps an explicitly-set window; supersession does not clobber it.
    let after: Option<String> = conn
        .query_row(
            "SELECT valid_until FROM memories WHERE id = 'sup-old2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        after
            .as_deref()
            .unwrap_or_default()
            .starts_with("2021-06-01"),
        "explicit valid_until must be preserved, got {after:?}"
    );
}

#[test]
fn supersede_edge_is_immutable_after_the_first_write() {
    let mut conn = setup();
    insert(&mut conn, "immutable-source", "immutable source body", &[]);
    insert(&mut conn, "immutable-target-b", "requested target B", &[]);
    insert(&mut conn, "immutable-target-c", "canonical target C", &[]);

    assert!(
        crate::db::supersede_memory(&conn, "immutable-source", "immutable-target-c").unwrap(),
        "the first edge must install"
    );
    let before: (Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT superseded_by, valid_until, revision FROM memories WHERE id = ?1",
            ["immutable-source"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();

    assert!(
        !crate::db::supersede_memory(&conn, "immutable-source", "immutable-target-c").unwrap(),
        "replaying the same edge must not rewrite it"
    );
    assert!(
        !crate::db::supersede_memory(&conn, "immutable-source", "immutable-target-b").unwrap(),
        "a conflicting edge must not replace the first edge"
    );
    let after: (Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT superseded_by, valid_until, revision FROM memories WHERE id = ?1",
            ["immutable-source"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        after, before,
        "same-edge replay and conflicting requests must leave the first edge byte-for-byte intact"
    );
    assert_eq!(after.0.as_deref(), Some("immutable-target-c"));
}

#[test]
fn project_correction_retires_old_synthesis_but_preserves_history() {
    let mut conn = setup();
    insert(
        &mut conn,
        "prior",
        "OrbitConfig uses isolated credentials",
        &["orbitconfig"],
    );
    let mut derived = memory_entry(
        "distilled",
        "OrbitConfig requires isolated credentials",
        &["orbitconfig"],
    );
    derived.source = "foundry_distill".into();
    derived.metadata = json!({"source_memory_ids":["prior"]});
    insert_entry(&mut conn, derived);
    let mut opts = SearchOptions {
        top_k: 10,
        record_access: false,
        ..Default::default()
    };
    let ids = |conn: &mut Connection, opts: &SearchOptions| {
        hybrid_search(conn, "OrbitConfig", opts)
            .unwrap()
            .into_iter()
            .map(|r| r.entry.id)
            .collect::<Vec<_>>()
    };
    assert!(ids(&mut conn, &opts).iter().any(|id| id == "distilled"));
    insert(
        &mut conn,
        "current",
        "OrbitConfig now shares the provider account",
        &["orbitconfig"],
    );
    crate::db::supersede_memory(&conn, "prior", "current").unwrap();
    assert_eq!(ids(&mut conn, &opts), ["current"]);
    opts.include_superseded = true;
    assert!(ids(&mut conn, &opts).iter().any(|id| id == "distilled"));
}

#[test]
fn distill_provenance_checks_withdrawal_revision_and_own_archival() {
    let mut conn = setup();
    insert(
        &mut conn,
        "base",
        "VoiceScope shared credentials",
        &["voicescope"],
    );
    let mut derived = memory_entry("derived", "VoiceScope shared account", &["voicescope"]);
    derived.source = "foundry_distill".into();
    let base = memory_entry("base", "VoiceScope shared credentials", &["voicescope"]);
    derived.metadata = json!({"source_memory_ids":["base"],"source_revisions":{"base":1},"source_content_sha256":{"base":base.distill_content_digest()}});
    insert_entry(&mut conn, derived.clone());
    let stale = |conn: &Connection| {
        super::super::filtering::stale_distills(conn, std::iter::once(&derived))
            .unwrap()
            .contains("derived")
    };
    assert!(!stale(&conn));
    conn.execute(
        "UPDATE memories SET revision=revision+1 WHERE id='base'",
        [],
    )
    .unwrap();
    assert!(!stale(&conn), "maintenance-only revision");
    conn.execute("UPDATE memories SET text='corrected' WHERE id='base'", [])
        .unwrap();
    assert!(stale(&conn));
    conn.execute(
        "UPDATE memories SET text=?1,archived=1,revision=1 WHERE id='base'",
        [&base.text],
    )
    .unwrap();
    assert!(stale(&conn));
    conn.execute(
        "UPDATE memories SET superseded_by='derived' WHERE id='base'",
        [],
    )
    .unwrap();
    assert!(!stale(&conn));
}
