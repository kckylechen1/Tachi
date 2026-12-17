use super::*;

#[test]
fn hybrid_symbolic_candidates_can_seed_path_scoped_short_technical_terms() {
    let mut conn = setup();
    let mut target = memory_entry(
        "clean-cli-memory",
        "The tachi-server CLI clean bridge defaults to dry-run and requires --force for deletion.",
        &["clean-cli", "target-clean", "dry-run"],
    );
    target.path = "/scratch/tachi/clean-cli-integration".to_string();
    insert_entry(&mut conn, target);

    let mut other = memory_entry(
        "other-clean-memory",
        "Another cleanup note mentions dry-run but belongs elsewhere.",
        &["cleanup", "dry-run"],
    );
    other.path = "/scratch/other".to_string();
    insert_entry(&mut conn, other);

    let opts = SearchOptions {
        top_k: 3,
        candidates_per_channel: 0,
        path_prefix: Some("/scratch/tachi/clean-cli-integration".to_string()),
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "dry-run", &opts).unwrap();
    assert_eq!(results[0].entry.id, "clean-cli-memory");
    assert!(results[0].score.symbolic > 0.0);
}

#[test]
fn hybrid_symbolic_candidates_rank_exact_probe_token_above_siblings() {
    let mut conn = setup();
    insert(
        &mut conn,
        "alpha",
        "RECALL_PROBE_ALPHA_20260607 clean-cli bridge dry-run force-delete subcommands",
        &["recall-probe", "clean-cli", "dry-run"],
    );
    insert(
        &mut conn,
        "beta",
        "RECALL_PROBE_BETA_20260607 cleanup defaults preview before deletion",
        &["recall-probe", "cleanup"],
    );
    insert(
        &mut conn,
        "delta",
        "RECALL_PROBE_DELTA_20260607 profile routing requested_profile tool_profile",
        &["recall-probe", "profile"],
    );

    let opts = SearchOptions {
        top_k: 3,
        candidates_per_channel: 0,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "RECALL_PROBE_ALPHA_20260607", &opts).unwrap();
    assert_eq!(results[0].entry.id, "alpha");
    assert!(results[0].score.symbolic > results[1].score.symbolic);
}

/// tachi#1144 kill-test: the symbolic channel's candidate cap is an
/// eligibility boundary, so relevance must choose its survivors before
/// timestamp is allowed to break a tie. The target is deliberately old and
/// all 201 newer rows match only one query token. With the old SQL
/// `ORDER BY timestamp DESC LIMIT`, the target never reached scoring.
#[test]
fn symbolic_pre_cap_relevance_recovers_older_stronger_symbolic_only_target() {
    let mut conn = setup();
    let query = "controlplane rehome ledger proof";

    let mut target = memory_entry(
        "symbolic-strongest-target",
        "controlplane rehome ledger proof",
        &[],
    );
    target.timestamp = "2020-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, target);

    for idx in 0..201 {
        let mut newer_partial = memory_entry(
            &format!("newer-partial-symbolic-{idx:03}"),
            "controlplane only partial distractor",
            &[],
        );
        newer_partial.timestamp = format!(
            "2027-{:02}-{:02}T{:02}:00:00Z",
            1 + idx / (24 * 28),
            1 + (idx / 24) % 28,
            idx % 24,
        );
        insert_entry(&mut conn, newer_partial);
    }

    let opts = SearchOptions {
        // `0` suppresses FTS (and vec is unavailable); the symbolic channel
        // still keeps one candidate because `top_k` is its minimum cap. This
        // makes the target's survival a symbolic-only eligibility proof.
        candidates_per_channel: 0,
        top_k: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 0.0,
            symbolic: 1.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let results = hybrid_search(&conn, query, &opts).expect("symbolic search succeeds");

    let recovered = results
        .first()
        .expect("the relevance oracle's target must survive the symbolic cap");
    assert_eq!(
        recovered.entry.id, "symbolic-strongest-target",
        "the older four-token target must beat 201 newer one-token partial matches before the cap"
    );
    assert_eq!(
        recovered.score.fts, 0.0,
        "FTS is deliberately disabled: this is a symbolic-only recall proof"
    );
    assert_eq!(
        recovered.score.symbolic, 1.0,
        "the returned target covers every query token"
    );
}

/// The pre-cap scorer must use the same expansion-aware symbolic query as the
/// final ranker. Raw `mcp` ties the two rows; the final scorer expands it to
/// model/context/protocol, making only the older target fully relevant.
#[test]
fn symbolic_pre_cap_relevance_uses_the_rankers_expanded_query() {
    let mut conn = setup();

    let mut target = memory_entry(
        "expanded-symbolic-target",
        "mcp model context protocol",
        &[],
    );
    target.timestamp = "2020-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, target);

    for idx in 0..201 {
        let mut newer_partial = memory_entry(
            &format!("expanded-symbolic-partial-{idx:03}"),
            "mcp only partial distractor",
            &[],
        );
        newer_partial.timestamp = format!(
            "2027-{:02}-{:02}T{:02}:00:00Z",
            1 + idx / (24 * 28),
            1 + (idx / 24) % 28,
            idx % 24,
        );
        insert_entry(&mut conn, newer_partial);
    }

    let opts = SearchOptions {
        candidates_per_channel: 0,
        top_k: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 0.0,
            symbolic: 1.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "mcp", &opts).expect("symbolic search succeeds");

    assert_eq!(
        results.first().map(|result| result.entry.id.as_str()),
        Some("expanded-symbolic-target"),
        "pre-cap eligibility must use the final ranker's expanded query, not raw `mcp` alone"
    );
}

/// The SQL eligibility scorer must preserve the final ranker's token
/// boundaries. A substring containing every expansion term is not four token
/// matches: `amcpmodelcontextprotocolx` has no `mcp`, `model`, `context`, or
/// `protocol` token, so it must not evict the older exact-token target.
#[test]
fn symbolic_pre_cap_relevance_rejects_substring_coverage_false_positive() {
    let mut conn = setup();

    let mut target = memory_entry(
        "expanded-token-boundary-target",
        "mcp model context protocol",
        &[],
    );
    target.timestamp = "2020-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, target);

    let mut newer_substring = memory_entry(
        "expanded-substring-distractor",
        "amcpmodelcontextprotocolx",
        &[],
    );
    newer_substring.timestamp = "2027-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, newer_substring);

    let opts = SearchOptions {
        candidates_per_channel: 0,
        top_k: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 0.0,
            symbolic: 1.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "mcp", &opts).expect("symbolic search succeeds");

    assert_eq!(
        results.first().map(|result| result.entry.id.as_str()),
        Some("expanded-token-boundary-target"),
        "pre-cap eligibility must call the final token scorer, not count LIKE substrings"
    );
}

/// Stored keywords and entities participate in the exact same pre-cap score
/// as final ranking. This target has no query token in text, so recovering it
/// proves the SQLite scalar function decodes both JSON columns before scoring.
#[test]
fn symbolic_pre_cap_relevance_scores_keyword_and_entity_json() {
    let mut conn = setup();

    let mut target = memory_entry(
        "expanded-metadata-target",
        "older metadata-only symbolic target",
        &["mcp", "model"],
    );
    target.entities = vec!["context protocol".to_string()];
    target.timestamp = "2020-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, target);

    let mut newer_substring = memory_entry(
        "expanded-metadata-substring-distractor",
        "amcpmodelcontextprotocolx",
        &[],
    );
    newer_substring.timestamp = "2027-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, newer_substring);

    let opts = SearchOptions {
        candidates_per_channel: 0,
        top_k: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 0.0,
            symbolic: 1.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "mcp", &opts).expect("symbolic search succeeds");

    assert_eq!(
        results.first().map(|result| result.entry.id.as_str()),
        Some("expanded-metadata-target"),
        "pre-cap selection must score parsed keywords and entities, not raw JSON substrings"
    );
    assert_eq!(
        results.first().map(|result| result.score.symbolic),
        Some(1.0),
        "both JSON columns are necessary: omitting either leaves only half of the expanded tokens"
    );
}

/// A legacy table can contain NULL JSON columns even though the current DDL
/// forbids them. Candidate selection must mirror `row_to_entry`'s empty-array
/// fallback instead of failing inside the SQLite scalar function.
#[test]
fn symbolic_pre_cap_legacy_null_json_columns_fall_back_to_empty_arrays() {
    let conn = Connection::open_in_memory().expect("open legacy fixture database");
    conn.execute_batch(
        r#"
        CREATE TABLE memories (
            id TEXT NOT NULL,
            path TEXT NOT NULL,
            summary TEXT NOT NULL,
            text TEXT NOT NULL,
            importance REAL NOT NULL,
            timestamp TEXT NOT NULL,
            valid_from TEXT,
            valid_until TEXT,
            category TEXT NOT NULL,
            topic TEXT NOT NULL,
            keywords TEXT,
            entities TEXT,
            source TEXT NOT NULL,
            scope TEXT NOT NULL,
            archived INTEGER NOT NULL,
            superseded_by TEXT,
            access_count INTEGER NOT NULL,
            scored_count INTEGER NOT NULL DEFAULT 0,
            last_access TEXT,
            -- tachi#1446. Present in the CREATE TABLE but deliberately absent
            -- from the INSERT below: NULL is exactly the state this column is in
            -- on every row of every database today, so leaving it unset is the
            -- honest fixture, not an omission.
            last_use_at TEXT,
            revision INTEGER,
            metadata TEXT NOT NULL,
            retention_policy TEXT,
            domain TEXT,
            recall_count INTEGER,
            query_diversity INTEGER,
            tier TEXT
        );
        INSERT INTO memories (
            id, path, summary, text, importance, timestamp, valid_from,
            valid_until, category, topic, keywords, entities, source, scope,
            archived, access_count, last_access, revision, metadata,
            retention_policy, domain, recall_count, query_diversity, tier
        ) VALUES (
            'legacy-null-symbolic', '/legacy', 'legacy symbolic row',
            'controlplane legacy text match', 0.7, '2026-01-01T00:00:00Z',
            NULL, NULL, 'fact', '', NULL, NULL, 'legacy', 'general',
            0, 0, NULL, 1, '{}', NULL, NULL, 0, 0, 'raw'
        );
        "#,
    )
    .expect("create legacy row with NULL JSON columns");

    // This fixture is hand-built on purpose: it needs NULL `keywords`/`entities`,
    // which the current DDL forbids and which the CHECK-constraint rebuild would
    // reject (`memories_new.keywords` is `TEXT NOT NULL`), so `init_schema` is
    // not an option here. The cost of hand-building is that the table silently
    // falls behind `MEMORY_SELECT_COLUMNS` every time a column is added — which
    // is what happened when tachi#1446 added `last_use_at` and tachi#1459 added
    // `scored_count`, surfacing as a bare `no such column` from inside
    // `search_symbolic_candidates`. This assertion
    // converts that into a named failure that says which columns to add.
    crate::db::assert_memories_fixture_matches_select_columns(
        &conn,
        "symbolic_pre_cap_legacy_null_json_columns_fall_back_to_empty_arrays",
    );

    let candidates = crate::db::search_symbolic_candidates(
        &conn,
        "controlplane",
        1,
        false,
        false,
        None,
        None,
        None,
        false,
    )
    .expect("legacy NULL JSON columns must not fail symbolic search");
    let candidate = candidates.first().expect("legacy row remains searchable");

    assert_eq!(candidate.id, "legacy-null-symbolic");
    assert!(candidate.keywords.is_empty());
    assert!(candidate.entities.is_empty());
}

/// Timestamp only breaks true symbolic-score ties. It must compare parsed
/// instants, rather than lexically ordering mixed RFC3339 representations.
#[test]
fn symbolic_pre_cap_timestamp_tie_break_uses_real_instants() {
    let mut conn = setup();
    let mut older = memory_entry(
        "timestamp-tie-older",
        "controlplane older isolated context",
        &[],
    );
    older.timestamp = "2026-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, older);

    let mut newer = memory_entry(
        "timestamp-tie-newer",
        "controlplane newer distinct context",
        &[],
    );
    newer.timestamp = "2026-01-01T00:00:00.500Z".to_string();
    insert_entry(&mut conn, newer);

    let opts = SearchOptions {
        candidates_per_channel: 0,
        top_k: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 0.0,
            symbolic: 1.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let symbolic_candidates = crate::db::search_symbolic_candidates(
        &conn,
        "controlplane",
        1,
        false,
        false,
        None,
        None,
        None,
        false,
    )
    .expect("symbolic candidate query succeeds");
    assert_eq!(
        symbolic_candidates.first().map(|entry| entry.id.as_str()),
        Some("timestamp-tie-newer"),
        "the pre-cap SQL tie-break itself must select the newer instant"
    );
    let results = hybrid_search(&conn, "controlplane", &opts).expect("symbolic search succeeds");

    assert_eq!(
        results.first().map(|result| result.entry.id.as_str()),
        Some("timestamp-tie-newer"),
        "fractional-second RFC3339 timestamps must be ordered by instant, not raw text"
    );
}

/// ID is the final deterministic tie-break once both exact token relevance and
/// timestamp are equal. This keeps the bounded symbolic candidate set stable.
#[test]
fn symbolic_pre_cap_id_tie_break_is_stable() {
    let mut conn = setup();
    for (id, text) in [
        ("symbolic-id-tie-a", "controlplane alpha context"),
        ("symbolic-id-tie-b", "controlplane beta context"),
    ] {
        let mut entry = memory_entry(id, text, &[]);
        entry.timestamp = "2026-01-01T00:00:00Z".to_string();
        insert_entry(&mut conn, entry);
    }

    let symbolic_candidates = crate::db::search_symbolic_candidates(
        &conn,
        "controlplane",
        1,
        false,
        false,
        None,
        None,
        None,
        false,
    )
    .expect("symbolic candidate query succeeds");

    assert_eq!(
        symbolic_candidates.first().map(|entry| entry.id.as_str()),
        Some("symbolic-id-tie-a"),
        "ID must be the deterministic final tie-break after equal relevance and timestamp"
    );
}

/// #1331 BUG 1: a single CJK character is 3 UTF-8 bytes so it passes
/// `symbolic_terms`'s byte gate, but FTS5 trigram MATCH requires ≥3 Unicode
/// characters — MATCH-only eligibility is empty while LIKE still hits.
#[test]
fn symbolic_single_cjk_char_keeps_like_eligibility() {
    let mut conn = setup();
    insert(&mut conn, "cjk-note", "今日要记一件重要的事", &["journal"]);

    let hits = crate::db::search_symbolic_candidates(
        &conn, "记", 10, false, false, None, None, None, false,
    )
    .expect("CJK symbolic search succeeds");
    assert!(
        hits.iter().any(|e| e.id == "cjk-note"),
        "single-CJK query must still retrieve via the LIKE path; got ids: {:?}",
        hits.iter().map(|e| e.id.as_str()).collect::<Vec<_>>()
    );

    // Discrimination: forcing the trigram MATCH path for this term goes red.
    let match_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories_symbolic_fts WHERE memories_symbolic_fts MATCH ?1",
            rusqlite::params![r#""记""#],
            |row| row.get(0),
        )
        .expect("MATCH query must prepare even when it matches nothing");
    assert_eq!(
        match_hits, 0,
        "trigram MATCH on a 1-char CJK term must be empty — that is why short \
         graphemes must not take the MATCH path"
    );
}

#[test]
fn cjk_scattered_characters_are_not_retrieval_evidence() {
    let mut conn = setup();
    insert(
        &mut conn,
        "noise",
        "三库收敛：一台机器，一个内核仓。量化引擎拥有独立策略，角色关系记忆分库存储。",
        &[],
    );
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "紫色独角兽量子咖啡机 ZXQ-794631", &opts).unwrap();
    assert!(
        results.is_empty(),
        "scattered characters must not count as topical evidence: {:?}",
        results.iter().map(|r| &r.entry.id).collect::<Vec<_>>()
    );
}

#[test]
fn cjk_contiguous_terms_and_mixed_technical_terms_remain_searchable() {
    let mut conn = setup();
    insert(&mut conn, "coffee", "咖啡机维护记录", &[]);
    insert(
        &mut conn,
        "technical",
        "clone_for_mcp_session isolates HTTP session identity",
        &[],
    );
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    for (query, id) in [
        ("咖啡机维修", "coffee"),
        ("解释 clone_for_mcp_session", "technical"),
    ] {
        assert!(
            hybrid_search(&conn, query, &opts)
                .unwrap()
                .iter()
                .any(|r| r.entry.id == id),
            "missing {id} for {query}"
        );
    }
}

#[test]
fn cjk_mixed_query_preserves_existing_technical_expansions() {
    for (query, text) in [
        ("解释 mcp", "Model Context Protocol 会话解析"),
        ("解释 model context protocol", "MCP 会话解析"),
    ] {
        let mut conn = setup();
        insert(&mut conn, "expanded-technical", text, &[]);
        let results = hybrid_search(
            &conn,
            query,
            &SearchOptions {
                record_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            results
                .iter()
                .any(|result| result.entry.id == "expanded-technical"),
            "existing expansion lost for {query}"
        );
    }
}

#[test]
fn cjk_long_query_requires_more_than_one_incidental_pair() {
    let mut conn = setup();
    insert(
        &mut conn,
        "incidental",
        "去重合并传播SQL错误并折叠persons；FTS使用折叠实体。",
        &[],
    );
    insert(&mut conn, "relevant", "河马折叠星际煎饼机的维护日志", &[]);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    let hits = hybrid_search(&conn, "橙色河马折叠星际煎饼机 YZQ-862915", &opts).unwrap();
    assert!(!hits.iter().any(|r| r.entry.id == "incidental"));
    assert!(hits.iter().any(|r| r.entry.id == "relevant"));
    let short = hybrid_search(&conn, "折叠", &opts).unwrap();
    assert!(short.iter().any(|r| r.entry.id == "incidental"));
}

#[test]
fn cjk_long_natural_query_keeps_contiguous_subject() {
    let mut conn = setup();
    insert(&mut conn, "coffee", "咖啡机维护记录", &[]);
    insert(&mut conn, "claw", "娃娃机维护记录", &[]);
    let claw = hybrid_search(
        &conn,
        "请帮我查找娃娃机",
        &SearchOptions {
            record_access: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(claw.iter().any(|r| r.entry.id == "claw"));
    let results = hybrid_search(
        &conn,
        "请帮我查找咖啡机",
        &SearchOptions {
            record_access: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(results.iter().any(|r| r.entry.id == "coffee"));
}

#[test]
fn short_reference_precedes_the_symbolic_cap_and_never_reinforces_numeric_siblings() {
    let mut conn = setup();
    let mut target = memory_entry("older-ref", "See org/project#1234。另见 #7。", &["#42"]);
    target.timestamp = "2024-01-01T00:00:00Z".into();
    insert_entry(&mut conn, target);
    for i in 0..30 {
        insert(
            &mut conn,
            &format!("sibling-{i}"),
            "1234 #12340 #1234b #1234_suffix #70 #42a",
            &[],
        );
    }
    let opts = SearchOptions {
        top_k: 1,
        candidates_per_channel: 1,
        record_access: true,
        ..Default::default()
    };
    for query in [" #1234 ", "#7", "#42"] {
        let rows = hybrid_search(&conn, query, &opts).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>(),
            ["older-ref"],
            "{query}"
        );
        assert_eq!(rows[0].score.symbolic, 1.0);
    }
    assert!(hybrid_search(&conn, "#123", &opts).unwrap().is_empty());
    let seen: i64 = conn.query_row(
        "SELECT sum(recall_count + scored_count + access_count) FROM memories WHERE id LIKE 'sibling-%'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(seen, 0);
}

#[test]
fn short_reference_preserves_wiki_numeric_search_and_explicit_eligibility() {
    let mut conn = setup();
    for (id, path, text, archived) in [
        ("number", "/wiki/ports", "Local port 7421", false),
        ("marked", "/notes/migration", "Work item #7421已确认", false),
        (
            "archived",
            "/notes/migration",
            "Original draft (#7421)",
            true,
        ),
    ] {
        let mut row = memory_entry(id, text, &[]);
        row.path = path.into();
        row.archived = archived;
        insert_entry(&mut conn, row);
    }
    let ids = |query, opts: SearchOptions| {
        let mut ids = hybrid_search(&conn, query, &opts)
            .unwrap()
            .into_iter()
            .map(|row| row.entry.id)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    let opts = || SearchOptions {
        record_access: false,
        ..Default::default()
    };
    assert_eq!(ids("#7421", opts()), ["marked"]);
    assert_eq!(
        ids(
            "#7421",
            SearchOptions {
                include_archived: true,
                ..opts()
            }
        ),
        ["archived", "marked"]
    );
    assert_eq!(
        ids(
            "#7421",
            SearchOptions {
                path_prefix: Some("/wiki".into()),
                ..opts()
            }
        ),
        ["number"]
    );
    assert_eq!(
        ids(
            "#7421",
            SearchOptions {
                path_prefix: Some("/notes/sibling".into()),
                ..opts()
            }
        ),
        Vec::<String>::new()
    );
}

#[test]
fn symbolic_mixed_query_with_many_cjk_clauses_still_rescues_short_ascii_anchor() {
    let mut conn = setup();
    for idx in 0..25 {
        let mut distractor = memory_entry(
            &format!("cjk-clause-noise-{idx:02}"),
            &format!(
                "第一阶段排查 第二阶段核验 第三阶段归档 第四阶段回放 第五阶段快照 第六阶段巡检 第七阶段审计 第八阶段对账 第九阶段收敛 第十阶段复盘 第十一阶段校验 第十二阶段闭环 记录 {idx}"
            ),
            &[],
        );
        distractor.timestamp = format!("2026-06-02T00:00:{idx:02}Z");
        insert_entry(&mut conn, distractor);
    }
    let mut target = memory_entry(
        "wal-anchor-target",
        "WAL checkpoint sidecar isolation recovery contract",
        &["wal"],
    );
    target.timestamp = "2026-01-01T00:00:00Z".into();
    insert_entry(&mut conn, target);

    let query = "第一阶段排查 第二阶段核验 第三阶段归档 第四阶段回放 第五阶段快照 第六阶段巡检 第七阶段审计 第八阶段对账 第九阶段收敛 第十阶段复盘 第十一阶段校验 第十二阶段闭环 WAL";
    let candidates = crate::db::search_symbolic_candidates_with_relevance_and_domain(
        &conn, query, query, 12, false, false, None, None, None, false, true, None,
    )
    .unwrap();
    assert!(
        candidates.iter().any(|id| id == "wal-anchor-target"),
        "12 longer CJK whitespace clauses must not evict 3-char ASCII anchor from symbolic rescue: {candidates:?}"
    );
}
