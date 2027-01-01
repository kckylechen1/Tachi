use super::super::candidates::collect_candidates;
use super::*;

#[test]
fn fts_expansion_rejects_sqlite_unrepresentable_as_of_before_empty_query() {
    let conn = setup();
    let error = search_fts_with_expansion_config(
        &conn,
        "",
        1,
        false,
        false,
        None,
        // Six-digit signed year: parses under jiff, below SQLite's julianday
        // domain, so the julianday gate fires.
        Some("-004713-01-01T00:00:00Z"),
        &RecallConfig::default(),
        false,
        None,
        false,
    )
    .expect_err("FTS expansion must validate as_of before its empty-query return");
    assert!(matches!(
        error,
        crate::MemoryError::InvalidArg(ref message)
            if message.contains("outside the SQLite julianday range")
    ));
}

#[test]
fn fts_or_fallback_is_enabled_by_default_and_preserves_all_terms_precision() {
    let mut conn = setup();
    insert(
        &mut conn,
        "all-terms",
        "cleanup cli safe deployment note",
        &["cleanup", "cli", "safe"],
    );
    insert(
        &mut conn,
        "partial-term",
        "cleanup preview deletes stale artifacts",
        &["cleanup"],
    );
    insert(
        &mut conn,
        "no-match",
        "router audit status page",
        &["router"],
    );

    let and_only = search_fts(
        &conn,
        "cleanup cli safe",
        10,
        false,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert!(
        and_only.contains_key("all-terms"),
        "simple_query FTS should match the row containing every query term"
    );
    assert!(
        !and_only.contains_key("partial-term"),
        "simple_query FTS is intentionally all-terms AND across query tokens"
    );

    let default_config = RecallConfig::default();
    let fallback_query = "cleanup cli absent";
    let default_scores = search_fts_with_expansion_config(
        &conn,
        fallback_query,
        10,
        false,
        false,
        None,
        None,
        &default_config,
        // sample = false: existing #708 Gate-1 test does not inspect the
        // per-phase receipt; passing false keeps it on the not-sampled path
        // (no `Instant::now` reads, no group Vec) — that is the mechanism,
        // not a measured zero-overhead claim (tachi#1097 S1).
        false,
        None,
        false,
    )
    .unwrap()
    .0;
    assert!(
        default_scores.contains_key("partial-term"),
        "tachi#708 Gate 1 turns OR fallback on by default when conjunctive FTS returns no candidates"
    );
    assert_eq!(RecallConfig::default().or_fallback_fts_score_factor, 0.55);

    let tuned_config = RecallConfig {
        or_fallback_fts_score_factor: 0.3,
        ..RecallConfig::default()
    };
    let tuned_scores = search_fts_with_expansion_config(
        &conn,
        fallback_query,
        10,
        false,
        false,
        None,
        None,
        &tuned_config,
        false,
        None,
        false,
    )
    .unwrap()
    .0;
    let all_terms = tuned_scores
        .get("all-terms")
        .copied()
        .expect("all-terms score");
    let partial = tuned_scores
        .get("partial-term")
        .copied()
        .expect("partial term should enter through OR fallback");
    assert!(
        all_terms > 0.0 && all_terms <= tuned_config.or_fallback_fts_score_factor,
        "all-term fallback score should be bounded by the configured factor, got {all_terms}"
    );
    assert!(
        partial > 0.0 && partial <= tuned_config.or_fallback_fts_score_factor,
        "fallback score should be bounded by the configured factor, got {partial}"
    );
    assert!(
        all_terms > partial,
        "all-term AND precision should outrank partial-term OR fallback"
    );
}

#[test]
fn fts_or_fallback_cjk_phrase_recovers_when_ascii_term_is_missing() {
    let mut conn = setup();
    insert(
        &mut conn,
        "cjk-target",
        "中文查询无法触发回退的诊断记录",
        &["中文", "回退"],
    );
    insert(
        &mut conn,
        "ascii-only",
        "diagnostic note about a missing lexical token",
        &["diagnostic"],
    );

    let and_only = search_fts(
        &conn,
        "中文查询 missing",
        10,
        false,
        false,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert!(
        !and_only.contains_key("cjk-target"),
        "simple_query FTS requires the missing ASCII term and should zero the CJK target"
    );

    let scores = search_fts_with_expansion_config(
        &conn,
        "中文查询 missing",
        10,
        false,
        false,
        None,
        None,
        &RecallConfig::default(),
        false,
        None,
        false,
    )
    .unwrap()
    .0;
    let target = scores
        .get("cjk-target")
        .copied()
        .expect("quoted CJK phrase should enter through the OR fallback");
    assert!(
        target > 0.0,
        "CJK fallback phrase should contribute a positive FTS score"
    );
}

#[test]
fn hybrid_fts_uses_the_single_technical_subject_in_a_han_question() {
    use super::super::expansion::search_fts_with_expansion_normalized_and_domain;
    let mut conn = setup();
    insert(&mut conn, "both", "router matrix maintenance", &[]);
    insert(&mut conn, "partial", "router workshop", &[]);
    let config = RecallConfig {
        or_fallback_fts_score_factor: 0.0,
        ..RecallConfig::default()
    };
    let scores = |query| {
        search_fts_with_expansion_normalized_and_domain(
            &conn, query, 10, false, false, None, None, &config, false, None, false, None, true,
        )
        .unwrap()
        .scores
    };
    let single_subject = scores("历史里 Router Matrix 的启动逻辑移到了哪里？");
    assert!(single_subject.contains_key("both"));
    assert!(!single_subject.contains_key("partial"));
    assert!(scores("Atlas 的 Router Matrix 有过什么变更？").is_empty());
}

#[test]
fn mixed_fallback_preserves_late_words_and_does_not_reward_scattered_han() {
    let mut conn = setup();
    insert(
        &mut conn,
        "delivery",
        "Quartz courier protocol shipped after replay checks",
        &["quartz", "courier"],
    );
    insert(
        &mut conn,
        "scattered",
        "上 北 次 风 交 河 付 灯 的 树 时 岛 候 衣 具 钟 体 鱼",
        &[],
    );
    insert(&mut conn, "han-phrase", "交付过程留档", &[]);
    let query = "上次交付的时候具体怎么验证 Quartz courier？";

    let scores = search_fts_with_expansion_config(
        &conn,
        query,
        10,
        false,
        false,
        None,
        None,
        &RecallConfig::default(),
        false,
        None,
        false,
    )
    .unwrap()
    .0;
    assert!(
        scores.contains_key("delivery"),
        "both late words are indexed"
    );
    assert!(
        scores.contains_key("han-phrase"),
        "contiguous Han evidence survives"
    );
    assert!(
        !scores.contains_key("scattered"),
        "unrelated individual glyphs earned FTS credit"
    );

    let hits = hybrid_search(
        &conn,
        query,
        &SearchOptions {
            top_k: 1,
            record_access: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        hits.first().map(|hit| hit.entry.id.as_str()),
        Some("delivery")
    );

    // A usable semantic lane already ranks this corpus. Its complementary
    // FTS channel keeps the historical token order and single-Han evidence.
    let vector = vec![0.5_f32; 1024];
    let mut semantic = memory_entry("semantic", "confirmed assembly record", &[]);
    semantic.vector = Some(vector.clone());
    upsert(&mut conn, &semantic, true).unwrap();
    let hybrid_options = SearchOptions {
        query_vec: Some(vector),
        vec_available: true,
        record_access: false,
        ..Default::default()
    };
    let (candidates, _) =
        collect_candidates(&conn, query, &hybrid_options, false, None, false, None).unwrap();
    assert!(candidates.vec_scores.contains_key("semantic"));
    assert!(candidates.fts_scores.contains_key("scattered"));
    assert!(!candidates.fts_scores.contains_key("delivery"));
}

/// tachi#1143 kill-test: `simple` indexes a contiguous Han run as individual
/// tokenizer units. When an all-Han conjunctive query misses on two units, the
/// fallback must OR those same units; treating the run as one quoted phrase
/// skips fallback entirely because it appears to have only one term.
#[test]
fn fts_or_fallback_recovers_pure_han_query_with_tokenizer_units() {
    let mut conn = setup();
    insert(
        &mut conn,
        "pure-han-target",
        "量子风暴稳定控制记录",
        &["量子", "风暴", "控制"],
    );
    insert(
        &mut conn,
        "pure-han-common-fragment-decoy",
        "量子无关的运维记录",
        &["量子", "运维"],
    );

    let query = "量子风暴故障";
    let primary = search_fts(&conn, query, 10, false, false, None, None, None, false).unwrap();
    assert!(
        primary.is_empty(),
        "the missing 故/障 units must zero the primary conjunctive FTS query"
    );

    let opts = SearchOptions {
        top_k: 2,
        candidates_per_channel: 10,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 1.0,
            symbolic: 0.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let (results, receipt) = hybrid_search_with_receipt(&conn, query, &opts).unwrap();
    let candidates = receipt.candidates.expect("candidate phase ran");
    let fallback_groups: Vec<&FtsExpansionGroupReceipt> = candidates
        .fts_groups
        .iter()
        .filter(|group| group.is_fallback)
        .collect();
    assert_eq!(
        fallback_groups.len(),
        1,
        "a pure-Han miss with multiple simple-tokenizer units gets exactly one fallback group"
    );
    assert!(
        fallback_groups[0].hit_count >= 2,
        "the fallback must recover both the target and its common-fragment decoy"
    );

    let target = results
        .iter()
        .find(|result| result.entry.id == "pure-han-target")
        .expect("the labeled pure-Han target must survive the fallback");
    let decoy = results
        .iter()
        .find(|result| result.entry.id == "pure-han-common-fragment-decoy")
        .expect("the common-fragment decoy proves this is not a phrase-only fixture");
    assert!(
        target.score.fts > 0.0,
        "the target enters through FTS fallback"
    );
    assert!(
        target.score.fts > decoy.score.fts,
        "more matching tokenizer units must outrank the common-fragment decoy"
    );

    let disabled = RecallConfig {
        or_fallback_fts_score_factor: 0.0,
        ..RecallConfig::default()
    };
    let disabled_scores = search_fts_with_expansion_config(
        &conn, query, 10, false, false, None, None, &disabled, false, None, false,
    )
    .unwrap()
    .0;
    assert!(
        disabled_scores.is_empty(),
        "the same pure-Han miss stays at zero when OR fallback is explicitly disabled"
    );
}

/// A repeated-only Han query is already a primary FTS hit: `simple_query`
/// tokenizes both characters to the same term, so it never enters fallback.
#[test]
fn repeated_han_units_stay_on_the_primary_fts_path() {
    let mut conn = setup();
    insert(
        &mut conn,
        "repeated-han-target",
        "哈运维诊断记录",
        &["哈", "诊断"],
    );

    let query = "哈哈";
    let primary = search_fts(&conn, query, 10, false, false, None, None, None, false).unwrap();
    assert!(
        primary.contains_key("repeated-han-target"),
        "duplicate Han query units match the same primary FTS term"
    );

    let opts = SearchOptions {
        top_k: 2,
        candidates_per_channel: 10,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 1.0,
            symbolic: 0.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let (results, receipt) = hybrid_search_with_receipt(&conn, query, &opts).unwrap();
    let candidates = receipt.candidates.expect("candidate phase ran");
    let fallback_groups: Vec<&FtsExpansionGroupReceipt> = candidates
        .fts_groups
        .iter()
        .filter(|group| group.is_fallback)
        .collect();
    assert!(
        fallback_groups.is_empty(),
        "a primary hit must not enter the OR fallback path"
    );
    assert!(results
        .iter()
        .any(|result| result.entry.id == "repeated-han-target" && result.score.fts > 0.0));
}

#[test]
fn hybrid_search_treats_unbalanced_parentheses_as_literal_noise() {
    let mut conn = setup();
    insert(
        &mut conn,
        "paren-noise-target",
        "AbsentToken survives a search query with unbalanced parentheses.",
        &["AbsentToken"],
    );

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 10,
        record_access: false,
        ..Default::default()
    };

    let results = hybrid_search(&conn, "))) AbsentToken (((", &opts)
        .expect("punctuation in user search text must not surface FTS5 syntax errors");

    assert!(
        results
            .iter()
            .any(|result| result.entry.id == "paren-noise-target"),
        "sanitized query should still find the lexical token"
    );
}

#[test]
fn hybrid_recovers_candidate_starved_partial_coverage_target_through_or_fallback() {
    let mut conn = setup();
    let mut target = memory_entry(
        "starved-target",
        "quartz beacon coverage repair note",
        &["quartz", "beacon"],
    );
    target.timestamp = "2026-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, target);

    for idx in 0..12 {
        let mut distractor = memory_entry(
            &format!("fresh-symbolic-{idx:02}"),
            "quartz scratch distractor",
            &["quartz"],
        );
        distractor.timestamp = format!("2026-01-02T00:00:{idx:02}Z");
        insert_entry(&mut conn, distractor);
    }

    let opts = SearchOptions {
        top_k: 1,
        candidates_per_channel: 1,
        weights: HybridWeights {
            semantic: 0.0,
            fts: 1.0,
            symbolic: 0.0,
            decay: 0.0,
            use_rrf: false,
        },
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "quartz beacon absent", &opts).unwrap();
    let top = results
        .first()
        .expect("OR fallback should supply a candidate despite conjunctive zero");
    assert_eq!(
        top.entry.id, "starved-target",
        "coverage-ranked OR fallback should rescue a target missing one query term"
    );
    assert!(
        top.score.fts > 0.0,
        "rescued target should enter via the FTS fallback stream"
    );
}

#[test]
fn hybrid_expands_acronym_queries_for_fts() {
    let mut conn = setup();
    insert(
        &mut conn,
        "expanded",
        "Model Context Protocol handshake serialization checklist",
        &["protocol"],
    );

    let opts = SearchOptions {
        top_k: 3,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "mcp handshake", &opts).unwrap();
    assert!(results.iter().any(|result| result.entry.id == "expanded"));
}

#[test]
fn hybrid_expands_phrase_queries_for_fts() {
    let mut conn = setup();
    insert(
        &mut conn,
        "acronym",
        "MCP handshake serialization checklist",
        &["mcp"],
    );

    let opts = SearchOptions {
        top_k: 3,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "model context protocol handshake", &opts).unwrap();
    assert!(results.iter().any(|result| result.entry.id == "acronym"));
}

#[test]
fn hybrid_keeps_exact_fts_match_above_expanded_match() {
    let mut conn = setup();
    insert(
        &mut conn,
        "exact",
        "MCP handshake serialization checklist",
        &["mcp"],
    );
    insert(
        &mut conn,
        "expanded",
        "Model Context Protocol handshake serialization checklist",
        &["protocol"],
    );

    let opts = SearchOptions {
        top_k: 3,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "mcp handshake", &opts).unwrap();
    assert_eq!(results[0].entry.id, "exact");
}

#[test]
fn mixed_acronym_fallback_recalls_complete_english_alias() {
    let mut conn = setup();
    insert(&mut conn, "adapter", "Model Context Protocol adapter", &[]);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    let query = "为什么 MCP 无法连接";
    let (candidates, _) =
        collect_candidates(&conn, query, &opts, false, None, false, None).unwrap();
    assert!(candidates.fts_scores.contains_key("adapter"));
    let hits = hybrid_search(&conn, query, &opts).unwrap();
    assert!(hits.iter().any(|hit| hit.entry.id == "adapter"));
}

#[test]
fn mixed_acronym_fragment_is_insufficient_without_literal_evidence() {
    let mut conn = setup();
    insert(&mut conn, "noise", "model 为样本评分", &[]);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    assert!(hybrid_search(&conn, "为什么 MCP 无法连接", &opts)
        .unwrap()
        .is_empty());
    let hits = hybrid_search(&conn, "为什么 MCP model 无法连接", &opts).unwrap();
    assert!(hits.iter().any(|hit| hit.entry.id == "noise"));
}

#[test]
fn a_standalone_synonym_remains_evidence_when_an_alias_overlaps_it() {
    let mut conn = setup();
    insert(&mut conn, "index", "search 为索引分词", &[]);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    // "search" is also the standalone expansion of "recall".
    let hits = hybrid_search(&conn, "为什么 FTS recall 失败", &opts).unwrap();
    assert!(hits.iter().any(|hit| hit.entry.id == "index"));
}

#[test]
fn mixed_acronym_does_not_replace_other_explicit_terms_with_a_broad_alias() {
    let mut conn = setup();
    insert(
        &mut conn,
        "unrelated",
        "Retrieval augmented generation overview",
        &[],
    );
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    for query in [
        "如何修复 RAG reranker",
        "如何修复 RAG #427",
        "如何修复 RAG #7",
        "如何修复 x/RAG",
    ] {
        let (candidates, _) =
            collect_candidates(&conn, query, &opts, false, None, false, None).unwrap();
        assert!(!candidates.fts_scores.contains_key("unrelated"), "{query}");
    }
}

#[test]
fn mixed_acronym_at_the_expansion_limit_still_needs_the_complete_group() {
    let mut conn = setup();
    insert(
        &mut conn,
        "adapter",
        "Model Context Protocol 为插件提供适配器",
        &[],
    );
    insert(&mut conn, "fragment", "Model Context 为插件提供适配器", &[]);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    // Only the first two words of MCP fit in the symbolic expansion budget.
    let hits = hybrid_search(&conn, "为什么 MMR CI RAG FTS MCP", &opts).unwrap();
    assert!(hits.iter().any(|hit| hit.entry.id == "adapter"));
    assert!(hits.iter().all(|hit| hit.entry.id != "fragment"));
}

#[test]
fn mixed_language_technical_subject_survives_dense_cjk_distractor_pool() {
    let mut conn = setup();
    for idx in 0..55 {
        insert(
            &mut conn,
            &format!("zh-bg-{idx:02}"),
            &format!("系统归档索引定期巡检与存储快照报告，批次 {idx}"),
            &[],
        );
    }
    // Five selective Chinese boilerplate distractors (matching three bigrams
    // "为什", "什么", "服务" within `or_query`'s 8-term budget across 5/70 rows)
    // saturate `or_query`'s 5-row FTS cap ahead of single-term ASCII rows,
    // while carrying only one 3-Han span ("为什么").
    for idx in 0..5 {
        insert(
            &mut conn,
            &format!("zh-noise-{idx:02}"),
            &format!("为什么备份归档在夜间重启服务，现场排查记录 {idx}"),
            &[],
        );
    }
    for idx in 0..8 {
        insert(
            &mut conn,
            &format!("en-peer-{idx:02}"),
            &format!(
                "QuartzLedgerCutover recall_eval_gate MCP background appendix {idx} {}",
                "detail ".repeat(20)
            ),
            &[],
        );
    }
    for (id, text, keywords) in [
        (
            "quartz-en",
            "QuartzLedgerCutover connection retry guide",
            &["quartzledgercutover"][..],
        ),
        (
            "mcp-literal",
            "MCP adapter connection timeout handbook",
            &["mcp"][..],
        ),
        (
            "snake-en",
            "recall_eval_gate threshold configuration reference",
            &["recall_eval_gate"][..],
        ),
        (
            "generic-project",
            "Tachi architecture overview and module boundaries",
            &["tachi"][..],
        ),
    ] {
        insert(&mut conn, id, text, keywords);
    }

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 5,
        record_access: false,
        ..Default::default()
    };

    for (query, expected_id) in [
        (
            "为什么服务里的 QuartzLedgerCutover 在升级后连接失败",
            "quartz-en",
        ),
        ("为什么服务里的 MCP 在升级后连接失败", "mcp-literal"),
        (
            "为什么服务里的 recall_eval_gate 在升级后连接失败",
            "snake-en",
        ),
    ] {
        let (candidates, receipt) =
            collect_candidates(&conn, query, &opts, false, None, true, None).unwrap();
        assert!(
            candidates.fts_scores.contains_key(expected_id),
            "FTS starved {expected_id}: {query}"
        );
        assert!(
            candidates.candidate_ids.iter().any(|id| id == expected_id),
            "candidate pool starved {expected_id}: {query}"
        );
        let fallback_groups: Vec<_> = receipt
            .unwrap()
            .fts_groups
            .into_iter()
            .filter(|group| group.is_fallback)
            .collect();
        assert_eq!(
            fallback_groups
                .iter()
                .map(|group| group.idx)
                .collect::<Vec<_>>(),
            vec![0, 1],
            "both OR fallback and ASCII-subject rescue must execute for {query}"
        );
        let target_fts = candidates.fts_scores[expected_id];
        let min_distractor_fts = (0..5)
            .map(|idx| candidates.fts_scores[&format!("zh-noise-{idx:02}")])
            .reduce(f64::min)
            .expect("five selective Chinese distractors saturate OR fallback");
        assert!(
            target_fts < min_distractor_fts,
            "rescued subject score {target_fts} must stay below OR fallback floor {min_distractor_fts} for {query}"
        );
        let hits = hybrid_search(&conn, query, &opts).unwrap();
        assert!(
            hits.iter().any(|hit| hit.entry.id == expected_id),
            "hybrid search missed {expected_id}: {hits:?}"
        );
    }

    // An ordinary project/common noun in a mixed CJK query must still require
    // topical pair/CJK evidence rather than matching every English project row.
    let unrelated = hybrid_search(&conn, "Tachi 量子隐形传态原理", &opts).unwrap();
    assert!(
        unrelated.is_empty(),
        "generic noun leaked on negative control: {unrelated:?}"
    );
}

#[test]
fn mixed_language_camelcase_acronym_and_conjunctive_subjects_enforce_subject_presence() {
    let mut conn = setup();
    for idx in 0..55 {
        insert(
            &mut conn,
            &format!("zh-bg-{idx:02}"),
            &format!("系统归档索引定期巡检与存储快照报告，批次 {idx}"),
            &[],
        );
    }
    for idx in 0..5 {
        insert(
            &mut conn,
            &format!("zh-noise-{idx:02}"),
            &format!("为什么备份归档在夜间重启服务，现场排查记录 {idx}"),
            &[],
        );
    }
    insert(
        &mut conn,
        "zh-overlap",
        "记忆系统里多智能体协作与多会话状态同步的架构经验总结",
        &[],
    );
    insert(
        &mut conn,
        "opencode-en",
        "OpenCode session WAL checkpoint and sidecar isolation contract",
        &["opencode"],
    );
    insert(
        &mut conn,
        "wal-en",
        "WAL sidecar recovery requires an existing shared-memory index",
        &["wal"],
    );
    insert(
        &mut conn,
        "voyage-rerank-en",
        "Voyage rerank fallback preserves tie-break ordering on timeout",
        &["voyage", "rerank"],
    );

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 5,
        record_access: false,
        ..Default::default()
    };

    for (query, expected_id) in [
        ("为什么服务里的 OpenCode 在升级后连接失败", "opencode-en"),
        ("为什么服务里的 WAL 在升级后连接失败", "wal-en"),
        (
            "为什么服务里的 voyage rerank 在升级后连接失败",
            "voyage-rerank-en",
        ),
    ] {
        let hits = hybrid_search(&conn, query, &opts).unwrap();
        assert!(
            hits.iter().any(|hit| hit.entry.id == expected_id),
            "missed {expected_id} for {query}: {hits:?}"
        );
        assert!(
            hits.iter().all(|hit| hit.entry.id != "zh-overlap"),
            "unrelated Chinese overlap leaked on {query}: {hits:?}"
        );
    }

    // Absent MixedCase technical subject must abstain even when a Chinese record
    // shares multiple 3-Han phrases ("记忆系统里", "多会话状态同步").
    let absent = hybrid_search(&conn, "记忆系统里 MemGPT 的多会话状态同步怎么配置", &opts).unwrap();
    assert!(
        absent.is_empty(),
        "absent MixedCase subject leaked generic Chinese phrases: {absent:?}"
    );
}

#[test]
fn mixed_query_with_release_version_keeps_ascii_rescue_and_recalls_bare_release() {
    let mut conn = setup();
    for idx in 0..55 {
        insert(
            &mut conn,
            &format!("zh-bg-{idx:02}"),
            &format!("系统归档索引定期巡检与存储快照报告，批次 {idx}"),
            &[],
        );
    }
    for idx in 0..5 {
        insert(
            &mut conn,
            &format!("zh-noise-{idx:02}"),
            &format!("为什么备份归档在夜间重启服务，现场排查记录 {idx}"),
            &[],
        );
    }
    insert(
        &mut conn,
        "quartz-bare-release",
        "QuartzLedgerCutover 1.2.3 connection retry guide",
        &["quartzledgercutover"],
    );
    insert(
        &mut conn,
        "quartz-wrong-release",
        "QuartzLedgerCutover 1.2.4 connection retry guide",
        &["quartzledgercutover"],
    );
    insert(
        &mut conn,
        "snake-bare-release",
        "recall_eval_gate 1.2.3 threshold configuration reference",
        &["recall_eval_gate"],
    );

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 5,
        record_access: false,
        ..Default::default()
    };

    for (query, expected_id) in [
        (
            "为什么服务里的 QuartzLedgerCutover v1.2.3 在升级后连接失败",
            "quartz-bare-release",
        ),
        (
            "为什么服务里的 recall_eval_gate v1.2.3 在升级后连接失败",
            "snake-bare-release",
        ),
    ] {
        let (candidates, receipt) =
            collect_candidates(&conn, query, &opts, false, None, true, None).unwrap();
        assert!(
            candidates.fts_scores.contains_key(expected_id),
            "version digits starved ASCII FTS rescue for {expected_id}: {query}"
        );
        let fallback_groups: Vec<_> = receipt
            .unwrap()
            .fts_groups
            .into_iter()
            .filter(|group| group.is_fallback)
            .map(|group| group.idx)
            .collect();
        assert_eq!(
            fallback_groups,
            vec![0, 1],
            "ASCII-subject FTS rescue must still run when query carries vX.Y.Z: {query}"
        );
        let hits = hybrid_search(&conn, query, &opts).unwrap();
        let hit_ids: Vec<&str> = hits.iter().map(|hit| hit.entry.id.as_str()).collect();
        assert_eq!(
            hit_ids,
            vec![expected_id],
            "expected exact bare-release recall without wrong release or noise: {query}"
        );
    }
}

#[test]
fn mixed_multi_span_subject_outranks_ubiquitous_first_noun_cjk_distractors() {
    let mut conn = setup();
    for idx in 0..25 {
        let mut distractor = memory_entry(
            &format!("tachi-partial-{idx:02}"),
            &format!(
                "在 Tachi 里配置默认路径与后台运行服务架构决策纪要，说明怎么处理默认配置项与回退策略 {idx}"
            ),
            &["tachi"],
        );
        distractor.category = "decision".into();
        distractor.tier = "consolidated".into();
        distractor.importance = 0.92;
        insert_entry(&mut conn, distractor);
    }
    let mut target = memory_entry(
        "full-two-span-en",
        "Tachi quartzdaemon launchd plist socket path and daemon startup configuration reference",
        &["tachi", "quartzdaemon"],
    );
    target.category = "fact".into();
    target.tier = "raw".into();
    target.importance = 0.6;
    insert_entry(&mut conn, target);

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 10,
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let hits = hybrid_search(
        &conn,
        "在 Tachi 里怎么配置 quartzdaemon 的默认后台运行路径",
        &opts,
    )
    .unwrap();
    assert!(
        !hits.is_empty(),
        "expected conjunctive two-span target to recall"
    );
    assert_eq!(
        hits[0].entry.id, "full-two-span-en",
        "two-span English subject match must outrank single-noun CJK distractors: {hits:?}"
    );
}

#[test]
fn technical_translation_requires_two_whole_words_in_one_field_and_a_real_expansion() {
    let mut conn = setup();
    insert(&mut conn, "target", "Quartz uses a reverse proxy.", &[]);
    insert(&mut conn, "prefix", "Quartzite proxy", &[]);
    insert(&mut conn, "longer", "Quartz proxying", &[]);
    insert(&mut conn, "anchor", "Quartz alone", &[]);
    insert(&mut conn, "metadata", "Quartz alone", &["proxy"]);
    let mut split = memory_entry("split", "Quartz alone", &[]);
    split.summary = "proxy".into();
    insert_entry(&mut conn, split);
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    let query = "Quartz的反向代理怎么用？";
    let (hits, receipt) = hybrid_search_with_receipt(&conn, query, &opts).unwrap();
    assert_eq!(
        hits.iter().map(|h| h.entry.id.as_str()).collect::<Vec<_>>(),
        ["target"]
    );
    let groups = receipt.candidates.unwrap().fts_groups;
    assert_eq!(groups.len(), 4);
    assert!(groups[..3].iter().all(|group| !group.is_fallback));
    assert!(groups[3].is_fallback);
    assert!(groups[1].hit_count > 0);
    let limited = SearchOptions {
        recall_config: Some(RecallConfig {
            max_expanded_fts_queries: 1,
            ..Default::default()
        }),
        ..opts
    };
    let (hits, receipt) = hybrid_search_with_receipt(&conn, query, &limited).unwrap();
    assert!(hits.is_empty());
    assert!(receipt
        .candidates
        .unwrap()
        .fts_groups
        .iter()
        .any(|g| g.is_fallback && g.hit_count > 0));
}

#[test]
fn translation_is_bounded_by_concept_subject_and_ordinary_fts_precedence() {
    use super::super::expansion::search_fts_with_expansion_normalized_and_domain;
    let mut conn = setup();
    insert(
        &mut conn,
        "hit",
        "Quartz7 proxy server retrieval cache",
        &[],
    );
    insert(&mut conn, "primary", "Quartz7代理服务器", &[]);
    insert(&mut conn, "ordinary", "database 反向代理", &[]);
    let search = |query, vector, config: &RecallConfig| {
        search_fts_with_expansion_normalized_and_domain(
            &conn, query, 10, false, false, None, None, config, true, None, false, None, vector,
        )
        .unwrap()
    };
    let config = RecallConfig::default();
    let query = "Quartz7的代理服务器和反向代理在哪里？";
    let result = search(query, false, &config);
    assert!(result.translated.is_some());
    assert_eq!(result.groups.unwrap().len(), 4);
    assert!(result.scores.contains_key("hit"));
    assert!(
        result.scores.contains_key("primary"),
        "OR-only hit must survive"
    );
    let hits = hybrid_search(
        &conn,
        query,
        &SearchOptions {
            record_access: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(hits.iter().any(|hit| hit.entry.id == "primary"));
    assert!(hits.iter().any(|hit| hit.entry.id == "hit"));
    assert!(search(query, true, &config).translated.is_none());
    assert!(search(
        query,
        false,
        &RecallConfig {
            or_fallback_fts_score_factor: 0.0,
            ..config.clone()
        }
    )
    .scores
    .is_empty());
    for query in [
        "Quartz7代理服务器",
        "Quartz7缓存",
        "db反向代理",
        "Quartz7的混合检索在哪里",
        "Quartz7反向代理和服务器在哪里",
        "Quartz7如何反向代 理",
        "Quartz7 Alpha反向代理",
        "Quartz7 3反向代理",
        "123反向代理",
        "proxy反向代理在哪里",
        "auth认证在哪里",
    ] {
        let result = search(query, false, &config);
        let groups = result.groups.unwrap();
        assert!(result.translated.is_none(), "{query}");
        assert_eq!(
            groups.iter().filter(|g| !g.is_fallback).count(),
            if query.starts_with("db") || query.starts_with("auth") {
                3
            } else {
                1
            },
            "{query}"
        );
    }
    let miss = search("Quartz7的快照在哪里", false, &config);
    assert!(miss.groups.unwrap().last().unwrap().is_fallback);
    assert!(miss.scores.contains_key("hit"));
}

#[test]
fn split_decision_keeps_only_its_ordinary_or_score() {
    let mut conn = setup();
    let mut split = memory_entry("decision", "Quartz alone", &[]);
    split.summary = "proxy".into();
    split.category = "decision".into();
    split.importance = 0.9;
    insert_entry(&mut conn, split);
    let search = |budget| {
        hybrid_search(
            &conn,
            "Quartz的反向代理怎么用？",
            &SearchOptions {
                recall_config: Some(RecallConfig {
                    max_expanded_fts_queries: budget,
                    ..Default::default()
                }),
                record_access: false,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let ordinary = search(1);
    assert_eq!(ordinary.len(), 1);
    let expanded = search(6);
    assert_eq!(expanded.len(), 1);
    assert_eq!(expanded[0].score.fts, ordinary[0].score.fts);
    assert_eq!(expanded[0].score.symbolic, ordinary[0].score.symbolic);
}

#[test]
fn translated_pair_needs_one_distinct_row_across_complete_alias_groups() {
    use super::super::expansion::search_fts_with_expansion_normalized_and_domain;
    let mut conn = setup();
    insert(&mut conn, "one", "Quartz proxy and proxies", &[]);
    let query = "Quartz的反向代理怎么用？";
    let search = |conn: &Connection, budget, limit| {
        search_fts_with_expansion_normalized_and_domain(
            conn,
            query,
            limit,
            false,
            false,
            None,
            None,
            &RecallConfig {
                max_expanded_fts_queries: budget,
                ..Default::default()
            },
            true,
            None,
            false,
            None,
            false,
        )
        .unwrap()
    };
    assert!(search(&conn, 2, 10).translated.is_none());
    assert!(search(&conn, 3, 10).translated.is_some());
    let opts = SearchOptions {
        record_access: false,
        ..Default::default()
    };
    let hits = hybrid_search(&conn, query, &opts).unwrap();
    assert_eq!(hits[0].score.symbolic, 1.0);
    insert(&mut conn, "two", "Quartz proxies", &[]);
    for limit in [1, 10] {
        let ambiguous = search(&conn, 3, limit);
        assert!(ambiguous.translated.is_none());
        assert_eq!(ambiguous.scores, search(&conn, 1, limit).scores);
    }
    assert!(hybrid_search(&conn, query, &opts).unwrap().is_empty());
    insert(&mut conn, "one", "Quartz proxy", &[]);
    assert!(search(&conn, 3, 10).translated.is_none());
}

#[test]
fn kebab_digit_slug_requires_literal_identifier_evidence_without_blocking_plain_hyphens() {
    let mut conn = setup();
    insert(
        &mut conn,
        "other-card-1",
        "Dispatch ledger lane card: beta-worker seat",
        &["dispatch", "lane"],
    );
    insert(
        &mut conn,
        "other-card-2",
        "Dispatch ledger lane card: gamma-worker seat",
        &["dispatch", "lane"],
    );
    insert(
        &mut conn,
        "plain-hyphen",
        "Read only configuration note for multi project daemon",
        &["daemon"],
    );
    let opts = SearchOptions {
        top_k: 5,
        record_access: false,
        ..Default::default()
    };

    // Absent multi-segment kebab slug with digits must abstain even when
    // surrounding boilerplate matches multiple rows.
    let absent = hybrid_search(
        &conn,
        "Dispatch ledger lane card for cobalt-alpha-99-worker seat",
        &opts,
    )
    .unwrap();
    assert!(
        absent.is_empty(),
        "absent digit-bearing kebab slug must abstain, got {absent:?}"
    );

    // Ordinary all-alpha hyphenated words stay unconstrained by IdentifierEvidence.
    let plain =
        hybrid_search(&conn, "read-only multi-project daemon configuration", &opts).unwrap();
    assert_eq!(
        plain.first().map(|h| h.entry.id.as_str()),
        Some("plain-hyphen")
    );

    // Underscore/hyphen equivalent satisfies the structured slug constraint.
    insert(
        &mut conn,
        "matching-card",
        "Dispatch ledger lane card: cobalt_alpha_99_worker seat",
        &["cobalt-alpha-99-worker"],
    );
    let present = hybrid_search(
        &conn,
        "Dispatch ledger lane card for cobalt-alpha-99-worker seat",
        &opts,
    )
    .unwrap();
    assert_eq!(
        present
            .iter()
            .map(|h| h.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["matching-card"]
    );
}

#[test]
fn compound_versioned_hyphen_spans_preserve_mixed_subject_boost_and_fts_rescue() {
    let mut conn = setup();
    for idx in 0..25 {
        let mut distractor = memory_entry(
            &format!("cobalt-old-{idx:02}"),
            &format!(
                "关于 Cobalt 旧模型配置与免费额度切换和环境变量外部化排查记录，沿用 cobalt-3 方案 {idx}"
            ),
            &["cobalt", "cobalt-3"],
        );
        distractor.category = "decision".into();
        distractor.tier = "consolidated".into();
        distractor.importance = 0.9;
        insert_entry(&mut conn, distractor);
    }
    let mut target = memory_entry(
        "cobalt-v4-cutover",
        "Cobalt AI cutover from legacy cobalt-3 to cobalt-4 and rerank-3 with externalized env config",
        &["cobalt-4", "rerank-3"],
    );
    target.category = "fact".into();
    target.tier = "raw".into();
    target.importance = 0.7;
    insert_entry(&mut conn, target);

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 10,
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let hits = hybrid_search(
        &conn,
        "当 Cobalt AI 切换到 cobalt-4 和 rerank-3 后，环境变量外部化了哪些配置？",
        &opts,
    )
    .unwrap();
    assert_eq!(
        hits.first().map(|h| h.entry.id.as_str()),
        Some("cobalt-v4-cutover"),
        "compound versioned spans must rescue and lift the exact versioned target: {hits:?}"
    );
}

#[test]
fn multi_concept_bilingual_conjunction_rescues_english_target_without_breaking_abstention() {
    let mut conn = setup();
    for idx in 0..25 {
        let mut distractor = memory_entry(
            &format!("quartz-cjk-noise-{idx:02}"),
            &format!("Quartz 在 macOS 里的构建脚本与测试流程记录，说明如何配置本地检查项 {idx}"),
            &["quartz", "macos"],
        );
        distractor.category = "fact".into();
        distractor.tier = "raw".into();
        distractor.importance = 0.7;
        insert_entry(&mut conn, distractor);
    }
    let mut target = memory_entry(
        "quartz-launchagent-en",
        "Quartz installer configures a macOS LaunchAgent daemon service for automatic startup",
        &["quartz", "macos", "installer", "launchagent", "daemon"],
    );
    target.category = "fact".into();
    target.tier = "raw".into();
    target.importance = 0.7;
    insert_entry(&mut conn, target);

    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 10,
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };
    let hits = hybrid_search(
        &conn,
        "Quartz 安装脚本里的 macOS 开机自启守护进程是如何配置的",
        &opts,
    )
    .unwrap();
    assert_eq!(
        hits.first().map(|h| h.entry.id.as_str()),
        Some("quartz-launchagent-en"),
        "multi-concept bilingual conjunctive rescue must lift the English target: {hits:?}"
    );

    // An absent ASCII anchor must still return empty even when every Chinese
    // engineering concept is present in the corpus.
    let absent = hybrid_search(
        &conn,
        "AbsentEngine 安装脚本里的开机自启守护进程是如何配置的",
        &opts,
    )
    .unwrap();
    assert!(
        absent.is_empty(),
        "absent anchor must still abstain under multi-concept bilingual rescue: {absent:?}"
    );
}

#[test]
fn multi_concept_bilingual_compound_version_rejects_wrong_version_and_honors_underscore() {
    let opts = SearchOptions {
        top_k: 5,
        candidates_per_channel: 10,
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    };

    // 1. Wrong version only (plus a space-separated false-phrase trap): must abstain.
    let mut conn = setup();
    insert(
        &mut conn,
        "legacy",
        "Cobalt installer starts the daemon for cobalt-3 only.",
        &[],
    );
    insert(
        &mut conn,
        "space-trap",
        "Cobalt 4 notes: installer starts daemon for cobalt-3 only.",
        &[],
    );
    let wrong_only = hybrid_search(&conn, "cobalt-4 安装守护进程", &opts).unwrap();
    assert!(
        wrong_only.is_empty(),
        "wrong version and space-separated trap must abstain: {wrong_only:?}"
    );

    // 2. Wrong version + right version coexisting: only exact version returns.
    insert(
        &mut conn,
        "current",
        "Cobalt installer starts the daemon for cobalt-4.",
        &[],
    );
    let coexisting = hybrid_search(&conn, "cobalt-4 安装守护进程", &opts).unwrap();
    assert_eq!(
        coexisting
            .iter()
            .map(|h| h.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["current"],
        "only the exact cobalt-4 entry may pass bilingual multi-concept rescue: {coexisting:?}"
    );

    // 3. Underscore/hyphen equivalence in both directions.
    let mut conn_u = setup();
    insert(
        &mut conn_u,
        "legacy_u",
        "Cobalt installer starts the daemon for cobalt_3 only.",
        &[],
    );
    insert(
        &mut conn_u,
        "current_u",
        "Cobalt installer starts the daemon for cobalt_4.",
        &[],
    );
    let hyphen_to_underscore = hybrid_search(&conn_u, "cobalt-4 安装守护进程", &opts).unwrap();
    assert_eq!(
        hyphen_to_underscore
            .iter()
            .map(|h| h.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["current_u"],
        "cobalt-4 query must match cobalt_4 and reject cobalt_3: {hyphen_to_underscore:?}"
    );

    let underscore_to_hyphen = hybrid_search(&conn, "cobalt_4 安装守护进程", &opts).unwrap();
    assert_eq!(
        underscore_to_hyphen
            .iter()
            .map(|h| h.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["current"],
        "cobalt_4 query must match cobalt-4 and reject cobalt-3: {underscore_to_hyphen:?}"
    );
}
