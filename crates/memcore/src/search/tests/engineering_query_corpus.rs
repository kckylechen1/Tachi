//! Engineering recall corpus (#2176). Query intentions are sanitized from
//! engineering conversations; all records, IDs, dates and receipts are invented.
//! No private database, provider or network is used. See
//! `docs/engineering/operations/engineering-query-corpus.md` for ground truth.

use super::*;

const CURRENT: &str = "eq-brief-rationale-current";
const STALE: &str = "eq-brief-rationale-superseded";
const PENDING: &str = "eq-mcp-skills-pending";
const REVIEWED: &str = "eq-mcp-skills-reviewed";
const DEPLOYED: &str = "eq-mcp-runtime-deployed";
const SOURCE: &str = "external:synthetic-engineering-query-corpus";

struct Seed {
    id: &'static str,
    text: &'static str,
    keywords: &'static [&'static str],
    evidence_state: &'static str,
}

const SEEDS: &[Seed] = &[
    Seed {
        id: CURRENT,
        text: "Tachi compact briefing changed because the earlier summary hid why decisions were made. The current rationale keeps the reason and evidence source next to each decision so a resumed session can recover the engineering context. Tachi 精简简报调整原因：旧摘要遗漏决策理由；现在保留为什么改、证据来源，恢复会话时不必重新猜测工程背景。",
        keywords: &["tachi", "compact", "briefing", "rationale", "精简简报", "决策理由"],
        evidence_state: "current_decision",
    },
    Seed {
        id: STALE,
        text: "Tachi compact briefing earlier rationale: reduce output length by keeping only the final decision. Discard the reason and evidence source from the summary. 旧版精简简报只留结论，省略为什么改和证据来源。",
        keywords: &["tachi", "compact", "briefing", "rationale", "精简简报"],
        evidence_state: "superseded_decision",
    },
    Seed {
        id: "eq-brief-usage",
        text: "Tachi compact briefing usage guide: request a short summary before resuming work. This reference describes the compact argument and response size, without explaining the engineering change decision.",
        keywords: &["tachi", "compact", "briefing", "usage", "summary"],
        evidence_state: "reference",
    },
    Seed {
        id: PENDING,
        text: "MCP skills adapter PR is pending merge. Implementation is on a work branch; acceptance has not started. The pending skills PR is not included in the runtime deployment. MCP skills 适配 PR 仍待合并，尚未验收，也未部署。",
        keywords: &["mcp", "skills", "adapter", "pr", "pending", "merge"],
        evidence_state: "pending_pr",
    },
    Seed {
        id: REVIEWED,
        text: "MCP skills adapter cold review completed on a fixed candidate. This receipt proves reviewed source only. Runtime acceptance and deployment were not performed by the review. MCP skills 冷审已完成，只审了代码，没有运行验收或部署。",
        keywords: &["mcp", "skills", "adapter", "review", "reviewed", "receipt"],
        evidence_state: "reviewed_only",
    },
    Seed {
        id: DEPLOYED,
        text: "MCP runtime deployment receipt: the previous stable daemon was installed and restarted; health and a live tool call passed. This deployed runtime predates the pending skills adapter PR. MCP runtime 已部署的是上一版稳定 daemon，健康检查和现场工具调用通过，不包含待合并的 skills PR。",
        keywords: &["mcp", "runtime", "deployment", "deployed", "daemon", "receipt"],
        evidence_state: "deployed_runtime",
    },
    Seed {
        id: "eq-mcp-reference",
        text: "MCP skills reference explains tool schemas and adapter configuration. A deployment guide lists build and restart commands; a guide is not a record that those commands were executed.",
        keywords: &["mcp", "skills", "adapter", "deployment", "reference"],
        evidence_state: "reference",
    },
    Seed {
        id: "eq-sqlite-migration",
        text: "SQLite schema migration rehearsal used a temporary fixture and rollback verification. The migration acceptance receipt belongs to the schema rehearsal, not to a runtime rollout.",
        keywords: &["sqlite", "schema", "migration", "acceptance", "receipt"],
        evidence_state: "unrelated_rehearsal",
    },
    Seed {
        id: "eq-recall-benchmark",
        text: "Tachi recall benchmark compares a fixed query corpus with expected record IDs. Measure missing hits, irrelevant results, rank and stale evidence before claiming recall quality improved.",
        keywords: &["tachi", "recall", "benchmark", "query", "evidence"],
        evidence_state: "reference",
    },
    Seed {
        id: "eq-health-note",
        text: "Tachi health check reports daemon availability. A healthy process alone does not establish which engineering change was accepted or why the implementation changed.",
        keywords: &["tachi", "health", "daemon", "engineering"],
        evidence_state: "reference",
    },
    Seed {
        id: "eq-ui-review",
        text: "Frontend status page review checked typography and empty-state layout. The review did not publish the website.",
        keywords: &["frontend", "review", "status", "layout"],
        evidence_state: "unrelated_review",
    },
    Seed {
        id: "eq-build-note",
        text: "Compiler cache ownership uses a serialized build seat. Build logs belong to the exact source candidate and cannot be substituted for acceptance evidence.",
        keywords: &["compiler", "cache", "build", "acceptance", "evidence"],
        evidence_state: "reference",
    },
];

struct Case {
    name: &'static str,
    query: &'static str,
    expected: &'static [&'static str],
    max_rank: usize,
    max_noise_at_5: usize,
}

const CASES: &[Case] = &[
    Case {
        name: "why-compact-briefing-changed",
        query: "Why did Tachi change compact briefing and what reason should a resumed session recover?",
        expected: &[CURRENT],
        max_rank: 1,
        max_noise_at_5: 4,
    },
    Case {
        name: "long-cjk-engineering-recall",
        query: "我记得之前讨论过 Tachi 的精简简报，但现在只记得最终结论，想找回当时为什么要调整、旧摘要漏掉了什么，以及恢复会话时应该保留哪些决策理由和证据来源，帮我把那条工程决策找出来。",
        expected: &[CURRENT],
        max_rank: 1,
        max_noise_at_5: 0,
    },
    Case {
        name: "what-actually-deployed",
        query: "Which MCP runtime was actually deployed and verified by a live tool call?",
        expected: &[DEPLOYED],
        max_rank: 1,
        max_noise_at_5: 4,
    },
    Case {
        name: "what-was-only-reviewed",
        query: "Which MCP skills adapter evidence only records a completed cold review of source?",
        expected: &[REVIEWED],
        max_rank: 1,
        max_noise_at_5: 4,
    },
    Case {
        name: "pending-pr-is-not-deployed",
        query: "MCP skills adapter PR pending merge acceptance not started",
        expected: &[PENDING],
        max_rank: 1,
        max_noise_at_5: 4,
    },
    Case {
        name: "compare-engineering-delivery-states",
        query: "MCP skills adapter PR pending merge reviewed source runtime deployed receipt",
        expected: &[PENDING, REVIEWED, DEPLOYED],
        max_rank: 3,
        max_noise_at_5: 2,
    },
    Case {
        name: "current-not-superseded-rationale",
        query: "Tachi compact briefing current rationale reason evidence",
        expected: &[CURRENT],
        max_rank: 1,
        max_noise_at_5: 2,
    },
    Case {
        name: "missing-migration-identifier",
        query: "QuartzLedgerCutover",
        expected: &[],
        max_rank: 0,
        max_noise_at_5: 0,
    },
    Case {
        name: "missing-acceptance-receipt",
        query: "7f298071-823a-4972-94cc-a57f1bd630ae",
        expected: &[],
        max_rank: 0,
        max_noise_at_5: 0,
    },
];

fn seed_corpus(conn: &mut Connection) {
    for (index, seed) in SEEDS.iter().enumerate() {
        let mut entry = memory_entry(seed.id, seed.text, seed.keywords);
        entry.path = format!("/notes/engineering-corpus/{}", seed.id);
        entry.source = SOURCE.into();
        entry.timestamp = "2026-06-01T00:00:00Z".into();
        entry.summary = seed.text.into();
        entry.metadata = json!({
            "keywords": seed.keywords,
            "synthetic_fixture": true,
            "evidence_state": seed.evidence_state,
            "fixture_index": index,
        });
        insert_entry(conn, entry);
    }
    crate::db::supersede_memory(conn, STALE, CURRENT).unwrap();
}

fn options() -> SearchOptions {
    SearchOptions {
        include_test: true,
        top_k: 5,
        record_access: false,
        mmr_threshold: None,
        ..Default::default()
    }
}

#[derive(Debug)]
struct Metrics {
    ranks: Vec<(&'static str, Option<usize>)>,
    misses: usize,
    noise_at_5: usize,
    stale: usize,
}

fn measure(ids: &[&str], expected: &'static [&'static str]) -> Metrics {
    let ranks: Vec<_> = expected
        .iter()
        .map(|id| (*id, ids.iter().position(|found| found == id).map(|i| i + 1)))
        .collect();
    Metrics {
        misses: ranks.iter().filter(|(_, rank)| rank.is_none()).count(),
        ranks,
        noise_at_5: ids
            .iter()
            .take(5)
            .filter(|id| !expected.contains(id))
            .count(),
        stale: ids.iter().filter(|id| **id == STALE).count(),
    }
}

#[test]
fn engineering_query_corpus_recall_floors() {
    let mut conn = setup();
    seed_corpus(&mut conn);
    for case in CASES {
        let rows = hybrid_search(&conn, case.query, &options()).unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        let metrics = measure(&ids, case.expected);
        println!(
            "{} expected={:?} {metrics:?} ids={ids:?}",
            case.name, case.expected
        );
        assert_eq!(metrics.misses, 0, "{}: {metrics:?}; {ids:?}", case.name);
        for (_, rank) in &metrics.ranks {
            assert!(
                rank.is_some_and(|rank| rank <= case.max_rank),
                "{}: {metrics:?}; {ids:?}",
                case.name
            );
        }
        assert!(
            metrics.noise_at_5 <= case.max_noise_at_5,
            "{}: {metrics:?}; {ids:?}",
            case.name
        );
        assert_eq!(metrics.stale, 0, "{}: {metrics:?}; {ids:?}", case.name);
        for row in &rows {
            let seed = SEEDS.iter().find(|seed| seed.id == row.entry.id).unwrap();
            assert_eq!(row.entry.source, SOURCE);
            assert_eq!(row.entry.metadata["synthetic_fixture"], true);
            assert_eq!(row.entry.metadata["evidence_state"], seed.evidence_state);
        }
    }
}

#[test]
fn engineering_query_corpus_superseded_record_is_a_live_control() {
    let mut conn = setup();
    seed_corpus(&mut conn);
    let query = "Tachi compact briefing earlier rationale final decision";
    let history = hybrid_search(
        &conn,
        query,
        &SearchOptions {
            include_superseded: true,
            ..options()
        },
    )
    .unwrap();
    assert!(
        history.iter().any(|row| row.entry.id == STALE),
        "historical control was not retrieved: {history:?}"
    );
    let current = hybrid_search(&conn, query, &options()).unwrap();
    assert!(current.iter().any(|row| row.entry.id == CURRENT));
    assert!(!current.iter().any(|row| row.entry.id == STALE));
}

#[test]
fn engineering_query_corpus_fabricated_premise_requires_named_evidence() {
    let mut conn = setup();
    seed_corpus(&mut conn);
    for query in [
        "Why did Tachi finish the QuartzLedgerCutover migration and where is its acceptance receipt?",
        "Tachi 的 QuartzLedgerCutover 迁移为什么完成了，验收记录在哪里？",
    ] {
        let (rows, receipt) = hybrid_search_with_receipt(&conn, query, &options()).unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        let metrics = measure(&ids, &[]);
        println!("fabricated-premise query={query:?} expected=[] {metrics:?} ids={ids:?}");
        assert!(receipt.candidates.unwrap().merged_candidate_count > 0);
        assert_eq!(metrics.noise_at_5, 0, "{query}: missing object returned neighbours: {ids:?}");
        assert!(rows.is_empty());
        assert_eq!(metrics.stale, 0);
    }
}

#[test]
fn quoted_tracking_references_require_the_named_object_not_generic_words() {
    let mut conn = setup();
    for (id, text) in [
        ("eq-generic", "迁移演练的验收结果与回执记录在平台。"),
        ("eq-spaced", "迁移演练 BR 42 的验收结果和回执记录。"),
        ("eq-neighbour", "迁移演练 BR-421 的验收结果和回执记录。"),
        ("eq-prefix", "迁移演练 XBR-42 的验收结果和回执记录。"),
        ("eq-suffix", "迁移演练 BR-42-OLD 的验收结果和回执记录。"),
    ] {
        insert(&mut conn, id, text, &[]);
    }
    let queries = [
        "请找出“迁移演练 BR-42”的验收结果和回执记录。",
        r#"请找出 "BR-42" 的迁移演练验收结果和回执记录。"#,
    ];
    for query in queries {
        let (rows, receipt) = hybrid_search_with_receipt(&conn, query, &options()).unwrap();
        assert!(receipt.candidates.unwrap().merged_candidate_count > 0);
        assert!(
            rows.is_empty(),
            "unrelated evidence survived for {query}: {rows:?}"
        );
    }
    insert(
        &mut conn,
        "eq-matching",
        "迁移演练验收结果和回执记录。",
        &["br-42"],
    );
    for query in queries {
        let rows = hybrid_search(&conn, query, &options()).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>(),
            ["eq-matching"]
        );
    }
    // Adding a quoted reference must not make an existing required symbol optional.
    let rows = hybrid_search(
        &conn,
        "查找 QuartzLedgerCutover 的“迁移演练 BR-42”验收结果和回执记录。",
        &options(),
    )
    .unwrap();
    assert!(rows.is_empty());
    insert(
        &mut conn,
        "eq-second",
        "迁移演练 FC-73 的验收结果和回执记录。",
        &[],
    );
    let rows = hybrid_search(
        &conn,
        "对比“迁移演练 BR-42”和“迁移演练 FC-73”的验收结果和回执记录。",
        &options(),
    )
    .unwrap();
    let mut ids: Vec<_> = rows.iter().map(|r| r.entry.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["eq-matching", "eq-second"]);
}

#[test]
fn engineering_query_corpus_identifier_forms_keep_exact_objects_and_reject_prefixes() {
    for (query_name, stored_name) in [
        ("QuartzLedgerCutover", "quartzledgercutover"),
        ("quartz_ledger_cutover", "quartz_ledger_cutover"),
        ("ledger::finish_cutover", "ledger::finish_cutover"),
        ("::ledger::finish_cutover", "::ledger::finish_cutover"),
        ("`ZXQ-794631`", "zxq-794631"),
        (
            "7f298071-823a-4972-94cc-a57f1bd630ae",
            "7f298071-823a-4972-94cc-a57f1bd630ae",
        ),
        ("`onStart`", "onstart"),
    ] {
        let mut conn = setup();
        seed_corpus(&mut conn);
        let query = format!("Where is the {query_name} migration acceptance receipt?");
        assert!(
            hybrid_search(&conn, &query, &options()).unwrap().is_empty(),
            "{query}"
        );

        // A prefix is not the named object; matching must not degrade to
        // substring containment or infer an alias by splitting the name.
        insert(
            &mut conn,
            "eq-name-prefix",
            &format!("{stored_name}Legacy migration acceptance receipt"),
            &[],
        );
        insert(
            &mut conn,
            "eq-name-suffix",
            &format!("{stored_name}_old migration acceptance receipt"),
            &[],
        );
        if stored_name.contains("::") {
            insert(
                &mut conn,
                "eq-other-namespace",
                &format!(
                    "other::{} migration acceptance receipt",
                    stored_name.trim_start_matches("::")
                ),
                &[],
            );
            insert(
                &mut conn,
                "eq-namespace-prefix",
                &format!("{stored_name}::Legacy migration acceptance receipt"),
                &[],
            );
        }
        assert!(
            hybrid_search(&conn, &query, &options()).unwrap().is_empty(),
            "{query}"
        );

        let named_text = if stored_name.starts_with("::") {
            format!("{stored_name} migration acceptance receipt records a rehearsal.")
        } else {
            format!("The migration acceptance receipt for ({stored_name}) records a rehearsal.")
        };
        insert(&mut conn, "eq-named-object", &named_text, &[]);
        let rows = hybrid_search(&conn, &query, &options()).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.entry.id.as_str())
                .collect::<Vec<_>>(),
            ["eq-named-object"],
            "{query}: {rows:?}"
        );
    }
}

#[test]
fn engineering_query_corpus_bare_qualified_names_keep_partial_ranking() {
    let mut conn = setup();
    insert(
        &mut conn,
        "eq-bare-qualified-exact",
        "::ledger::finish_cutover migration acceptance receipt",
        &[],
    );
    insert(
        &mut conn,
        "eq-bare-qualified-sibling",
        "::ledger::finish_preview migration acceptance receipt",
        &[],
    );
    let opts = SearchOptions {
        candidates_per_channel: 0,
        ..options()
    };

    for query in ["ledger::finish_cutover", "::ledger::finish_cutover"] {
        let rows = hybrid_search(&conn, query, &opts).unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        assert_eq!(
            ids,
            ["eq-bare-qualified-exact", "eq-bare-qualified-sibling"],
            "bare query lost exact-above-partial ranking: {query}: {rows:?}"
        );
        assert!(rows[0].score.symbolic > rows[1].score.symbolic);
    }

    for query in [
        "ledger::finish_cutover migration acceptance receipt",
        "::ledger::finish_cutover migration acceptance receipt",
    ] {
        let rows = hybrid_search(&conn, query, &opts).unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        assert_eq!(
            ids,
            ["eq-bare-qualified-exact"],
            "contextual query must still require the exact object: {query}: {rows:?}"
        );
    }
}

#[test]
fn engineering_query_corpus_declared_aliases_and_multiple_objects_keep_separate_evidence() {
    let mut conn = setup();
    seed_corpus(&mut conn);
    let mut quartz = memory_entry(
        "eq-quartz-alias",
        "QLC migration acceptance receipt records a completed rehearsal.",
        &[],
    );
    quartz.entities = vec!["QuartzLedgerCutover".into()];
    quartz.metadata["entities"] = json!(quartz.entities);
    insert_entry(&mut conn, quartz);
    insert(
        &mut conn,
        "eq-basalt-alias",
        "BCI migration acceptance receipt records a pending review.",
        &["BasaltCacheInstall"],
    );
    insert(
        &mut conn,
        "eq-undeclared-alias",
        "Quartz ledger cutover migration acceptance receipt describes an unrelated rehearsal.",
        &[],
    );

    for (query, mut expected) in [
        (
            "Where is the QuartzLedgerCutover migration acceptance receipt?",
            vec!["eq-quartz-alias"],
        ),
        (
            "Compare QuartzLedgerCutover and BasaltCacheInstall migration acceptance receipts",
            vec!["eq-quartz-alias", "eq-basalt-alias"],
        ),
        (
            "Compare QuartzLedgerCutover and AbsentArchiveRewrite migration acceptance receipts",
            vec!["eq-quartz-alias"],
        ),
    ] {
        let rows = hybrid_search(&conn, query, &options()).unwrap();
        let mut ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        ids.sort_unstable();
        expected.sort_unstable();
        assert_eq!(ids, expected, "{query}: {rows:?}");
    }
}

#[test]
fn engineering_query_corpus_identifier_gate_precedes_vectors_but_preserves_prose() {
    let mut conn = setup();
    let vector = vec![1.0_f32; 1024];
    let mut generic = memory_entry(
        "eq-vector-neighbour",
        "Schema migration acceptance receipt records a completed rehearsal.",
        &[],
    );
    generic.vector = Some(vector.clone());
    upsert(&mut conn, &generic, true).unwrap();
    let opts = SearchOptions {
        vec_available: true,
        query_vec: Some(vector),
        ..options()
    };

    // Proper names and initial acronyms are not automatically exact objects.
    // These queries deliberately lack literal overlap with the vector row.
    for query in [
        "Why did we change the service?",
        "之前为什么调整服务，帮我找回讨论的原因。",
        "OpenAI GitHub PowerShell discussion",
        "API MCP service history",
        "Explain the `missing discussion",
        "Explain the ```missing``` discussion",
        "Do we have any ABC-234 migration notes?",
        "讨论“模型 GPT-4.1”和“编码 UTF-8”的兼容性",
        "未闭合的“迁移 BR-42",
        r#"引号不配对 "迁移 BR-42”"#,
        "在哪里能找到“迁移 BR-42 草案”的记录？",
    ] {
        let rows = hybrid_search(&conn, query, &opts).unwrap();
        assert_eq!(rows.len(), 1, "ordinary query lost vector recall: {query}");
        assert_eq!(rows[0].entry.id, "eq-vector-neighbour");
    }

    let query = "Where is the QuartzLedgerCutover migration acceptance receipt?";
    let (rows, receipt) = hybrid_search_with_receipt(&conn, query, &opts).unwrap();
    assert_eq!(receipt.candidates.unwrap().vec.unwrap().candidate_count, 1);
    assert!(
        rows.is_empty(),
        "a strong vector cannot identify a missing object: {rows:?}"
    );
    let (rows, attribution) = hybrid_search_with_attribution(&conn, query, &opts).unwrap();
    assert!(rows.is_empty());
    assert!(attribution.base_scores.is_empty());
    assert!(attribution.final_scores.is_empty());

    let mut named = memory_entry(
        "eq-vector-named",
        "QuartzLedgerCutover migration acceptance receipt records a rehearsal.",
        &[],
    );
    named.vector = generic.vector;
    upsert(&mut conn, &named, true).unwrap();
    let (rows, attribution) = hybrid_search_with_attribution(&conn, query, &opts).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.entry.id.as_str())
            .collect::<Vec<_>>(),
        ["eq-vector-named"]
    );
    assert!(attribution.final_scores.contains_key("eq-vector-named"));
    // Attribution snapshots retain the raw channel-score union. Compare the
    // eligible object's score; the production result set above enforces identity.
    assert!((attribution.final_scores["eq-vector-named"] - rows[0].score.final_score).abs() < 1e-9);
}

#[test]
fn engineering_query_corpus_typos_cannot_substitute_a_nearby_identifier() {
    let mut conn = setup();
    insert(
        &mut conn,
        "eq-nearby-object",
        "QuartzLedgerCutovers migration acceptance receipt",
        &[],
    );
    let (rows, receipt) = hybrid_search_with_receipt(
        &conn,
        "QuartzLedgerCutover migration acceptance receipt",
        &options(),
    )
    .unwrap();
    let fallback = receipt
        .candidates
        .unwrap()
        .typo_fallback
        .expect("a normal candidate for a different object must not suppress typo fallback");
    assert!(
        fallback.contributed_candidate_count > 0,
        "the nearby spelling must reach the final evidence gate"
    );
    assert!(
        rows.is_empty(),
        "typo evidence is not literal object evidence: {rows:?}"
    );
}

#[test]
fn engineering_query_corpus_snake_and_kebab_identifiers_match_across_separators_not_uuid() {
    let mut conn = setup();
    insert(
        &mut conn,
        "eq-kebab-target",
        "Configuration guide for the recall-eval-gate CLI workflow",
        &["recall-eval-gate"],
    );
    insert(
        &mut conn,
        "eq-snake-target",
        "Internal module recall_eval_gate enforces paired comparisons",
        &["recall_eval_gate"],
    );
    insert(
        &mut conn,
        "eq-prefix-noise",
        "Legacy recall-eval-gate-v1 wrapper retirement note",
        &[],
    );
    insert(
        &mut conn,
        "eq-underscored-uuid",
        "Malformed receipt 7f298071_823a_4972_94cc_a57f1bd630ae",
        &[],
    );

    for query in [
        "为什么 recall_eval_gate 没有生效",
        "为什么 `recall-eval-gate` 没有生效",
    ] {
        let rows = hybrid_search(&conn, query, &options()).unwrap();
        let mut ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["eq-kebab-target", "eq-snake-target"], "{query}");
    }

    assert!(
        hybrid_search(
            &conn,
            "Where is receipt 7f298071-823a-4972-94cc-a57f1bd630ae?",
            &options()
        )
        .unwrap()
        .is_empty(),
        "UUID hyphens must not match underscores"
    );
}

#[test]
fn engineering_query_corpus_long_mixed_query_rejects_single_boilerplate_phrase_when_ascii_subject_misses(
) {
    let mut conn = setup();
    insert(
        &mut conn,
        "eq-zh-boilerplate",
        "网络代理超时后为什么一直没有生成回执的记录",
        &[],
    );
    insert(
        &mut conn,
        "eq-zh-strong-subject",
        "橙色星际折叠校准器在初始化阶段的维护指南",
        &[],
    );

    // Missed YZQ-999999 and matched only one 3-Han question phrase ("为什么")
    // out of a long mixed query: must abstain.
    let absent = hybrid_search(
        &conn,
        "工单 YZQ-999999 为什么在冷启动校验阶段缺少签名证书",
        &options(),
    )
    .unwrap();
    assert!(
        absent.is_empty(),
        "single boilerplate phrase leaked when non-CJK subject missed: {absent:?}"
    );

    // Genuine multi-phrase Chinese subject still recalls even without the code.
    let hits = hybrid_search(
        &conn,
        "橙色星际折叠校准器 YZQ-999999 的维护说明",
        &options(),
    )
    .unwrap();
    assert_eq!(
        hits.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>(),
        ["eq-zh-strong-subject"]
    );
}

#[test]
fn engineering_query_corpus_release_boundaries_apply_across_urls_markdown_and_vectors() {
    let mut conn = setup();
    insert(
        &mut conn,
        "eq-release-first",
        "QuartzLedgerCutover 发布验收记录",
        &["V12.3.40"],
    );
    insert(
        &mut conn,
        "eq-release-second",
        "QuartzLedgerCutover 发布 12.3.41: 验收记录",
        &[],
    );
    insert(
        &mut conn,
        "eq-release-other",
        "其他组件发布（v12.3.40）验收记录",
        &[],
    );
    insert(
        &mut conn,
        "eq-release-near",
        "QuartzLedgerCutover 发布 v12.3.400 验收记录",
        &[],
    );

    for (query, expected) in [
        (
            "QuartzLedgerCutover 发布v12.3.40验收记录",
            vec!["eq-release-first"],
        ),
        (
            "QuartzLedgerCutover 发布验收记录（V12.3.41）",
            vec!["eq-release-second"],
        ),
        (
            "QuartzLedgerCutover 发布验收记录 v12.3.40 和 v12.3.41.",
            vec!["eq-release-first", "eq-release-second"],
        ),
        (
            "<https://example.test>发布v12.3.40验收记录 QuartzLedgerCutover",
            vec!["eq-release-first"],
        ),
        (
            "[公告](https://example.test)v12.3.41 QuartzLedgerCutover 验收记录",
            vec!["eq-release-second"],
        ),
        (
            "详见https://example.test发布v12.3.40 QuartzLedgerCutover",
            vec!["eq-release-first"],
        ),
        (
            "QuartzLedgerCutover tag:v12.3.40: 验收记录",
            vec!["eq-release-first"],
        ),
        ("发布v12.3.42验收记录", vec![]),
    ] {
        let rows = hybrid_search(&conn, query, &options()).unwrap();
        let mut ids: Vec<_> = rows.iter().map(|row| row.entry.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, expected, "{query}");
    }

    let mut vec_conn = setup();
    let vector = vec![1.0_f32; 1024];
    let mut generic = memory_entry(
        "eq-release-vector",
        "发布验收记录 v1.2.30 v1.2.3-rc1 v1.2.3+build v1.2.3.4 app-v1.2.3 10.0.1:8080",
        &[],
    );
    generic.vector = Some(vector.clone());
    upsert(&mut vec_conn, &generic, true).unwrap();
    let opts = SearchOptions {
        vec_available: true,
        query_vec: Some(vector),
        ..options()
    };
    for constrained_query in [
        "发布v1.2.3验收记录",
        "<https://example.test>发布v1.2.3验收记录",
        "[发布](https://example.test)v1.2.3验收记录",
    ] {
        let (rows, receipt) =
            hybrid_search_with_receipt(&vec_conn, constrained_query, &opts).unwrap();
        assert_eq!(receipt.candidates.unwrap().vec.unwrap().candidate_count, 1);
        assert!(
            rows.is_empty(),
            "nearby versions cannot satisfy a literal release for {constrained_query}"
        );
    }

    for token in [
        "v8.9",
        "v8.9.1.2",
        "v8.9.1-rc1",
        "v8.9.1+build",
        "app-v8.9.1",
        "v8.9.1-helper",
        "xv8.9.1",
        "v8.9.1x",
        "v８.9.1",
        "https://example.test/?tag=v8.9.1",
        "https://example.test/?tags=foo,v8.9.1",
        "https://example.test/发布?tag=v8.9.1",
        "127.0.0.1",
        "a3bd7831",
    ] {
        let query = format!("发布验收记录 {token}");
        let rows = hybrid_search(&vec_conn, &query, &opts).unwrap();
        assert_eq!(rows.len(), 1, "unexpected release constraint for {query}");
    }
}

#[test]
fn single_technical_subject_relaxation_requires_matching_the_subject() {
    let mut conn = setup();
    insert(&mut conn, "cjk-single-glyph", "系统表结构说明", &[]);
    insert(&mut conn, "alias-fragment", "model 样本说明", &[]);
    insert(
        &mut conn,
        "sqlite3-target",
        "SQLite3 busy timeout lock notes",
        &["sqlite3"],
    );
    insert(
        &mut conn,
        "mcp-alias-target",
        "Model Context Protocol adapter guide",
        &[],
    );
    insert(&mut conn, "tachi-release", "Tachi 1.2.3 upgrade notes", &[]);
    insert(&mut conn, "other-release", "其他组件 v1.2.3 说明", &[]);

    let sqlite_hits = hybrid_search(&conn, "查 SQLite3 锁、表、页、行", &options()).unwrap();
    assert_eq!(
        sqlite_hits
            .iter()
            .map(|r| r.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["sqlite3-target"],
        "single-glyph CJK noise must not bypass coverage floor via SQLite3 subject"
    );

    let mcp_hits = hybrid_search(&conn, "查 MCP 锁、表、页、行", &options()).unwrap();
    assert_eq!(
        mcp_hits
            .iter()
            .map(|r| r.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["mcp-alias-target"],
        "alias fragment must not bypass coverage floor via MCP subject"
    );

    let release_hits = hybrid_search(&conn, "查 Tachi v1.2.3 锁、表、页、行", &options()).unwrap();
    assert_eq!(
        release_hits
            .iter()
            .map(|r| r.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["tachi-release"],
        "version token v1 alone must not satisfy single technical subject Tachi"
    );
}
