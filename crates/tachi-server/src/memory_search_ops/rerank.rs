//! Search rerank policy + the rerank execution that backs it.
//!
//! This module owns the rerank decision layer: it decides *whether* to rerank
//! (policy gate on score gap / exact-token / row count) and, when it decides
//! yes, calls the configured rerank provider via `server.llm` and merges the
//! model's order with a hybrid-score floor (pure math in `memcore::search`).
//!
//! History:
//! - Lived in `foundry_runtime_ops::recall`; relocated here to cut the
//!   `memory_search_ops -> foundry_runtime_ops` dependency edge (#876).
//! - Pure RRF + hybrid-floor blend then moved into `memcore` so
//!   downstream portable builds can reuse it without product deps.
//!
//! The LLM call follows the same direct-`server.llm` pattern as
//! `search_memory/rows.rs` (`server.llm.embed_voyage`); no trait seam is
//! introduced because `MemoryServer` and its `llm` field are `pub(crate)`.

use serde_json::{json, Value};

use super::search_helpers::search_score;
use super::search_memory::high_confidence_exact_token_row_indices;
use crate::shared_defs::apply_aggregate_evidence_budget;
use crate::tool_params::{SearchMemoryParams, MAX_SEARCH_CANDIDATES_PER_CHANNEL};
use crate::utils::stable_hash;
use crate::MemoryServer;

// Portable kernel surface: hybrid-floor RRF blend (no LLM, no Foundry).
use memcore::merge_rerank_order_with_hybrid_floor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchRerankPolicy {
    Disabled,
    NotNeeded,
    SkippedExactToken,
    Applied,
    Fallback,
    ScoreGapTooWide,
}

impl SearchRerankPolicy {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NotNeeded => "not_needed",
            Self::SkippedExactToken => "skipped_exact_token",
            Self::Applied => "applied",
            Self::Fallback => "fallback",
            Self::ScoreGapTooWide => "score_gap_too_wide",
        }
    }
}

/// Apply the operator's opt-in only to interactive MCP memory reads.
/// Preserve explicit false and malformed values for normal schema validation.
pub(crate) fn default_interactive_rerank(
    tool: &str,
    args: &mut serde_json::Map<String, Value>,
    enabled: bool,
) {
    if !enabled || args.contains_key("enable_rerank") {
        return;
    }
    let interactive = match tool {
        "tachi_search" => true,
        "tachi_memory" => args
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|a| a.eq_ignore_ascii_case("search") || a.eq_ignore_ascii_case("ask")),
        _ => false,
    };
    if interactive {
        args.insert("enable_rerank".into(), Value::Bool(true));
    }
}

pub(crate) fn expand_search_params_for_rerank(params: &mut SearchMemoryParams, final_top_k: usize) {
    if !params.enable_rerank {
        return;
    }
    params.top_k = final_top_k.saturating_mul(3);
    params.candidates_per_channel = params
        .candidates_per_channel
        .max(params.top_k)
        .min(MAX_SEARCH_CANDIDATES_PER_CHANNEL);
}

/// Describe the post-filter candidates actually offered to the adaptive gate.
/// This is not the size of the underlying vector or lexical candidate pools.
pub(crate) fn search_rerank_diagnostics(rows: &[Value], top_k: usize) -> Value {
    let score_gap = (rows.len() >= 3).then(|| search_score(&rows[0]) - search_score(&rows[2]));
    json!({
        "candidate_count": rows.len(),
        "requested_top_k": top_k,
        "top_three_score_gap": score_gap,
    })
}

pub(crate) async fn apply_search_rerank_policy(
    server: &MemoryServer,
    query: &str,
    mut rows: Vec<Value>,
    top_k: usize,
    enable_rerank: bool,
) -> (Vec<Value>, SearchRerankPolicy) {
    if !enable_rerank {
        rows.truncate(top_k);
        return (rows, SearchRerankPolicy::Disabled);
    }

    if rows.len() < 2 {
        return (
            finish_reranked_rows(rows, top_k),
            SearchRerankPolicy::NotNeeded,
        );
    }

    match rerank_gate_decision(
        &rows,
        &high_confidence_exact_token_row_indices(&rows, query),
        top_k,
    ) {
        RerankGate::SkipExactToken => {
            if let Some(obj) = rows.first_mut().and_then(serde_json::Value::as_object_mut) {
                obj.insert("rerank_policy".into(), json!("skipped_exact_token"));
            }
            return (
                finish_reranked_rows(rows, top_k),
                SearchRerankPolicy::SkippedExactToken,
            );
        }
        RerankGate::Throttled => {
            return (
                finish_reranked_rows(rows, top_k),
                SearchRerankPolicy::ScoreGapTooWide,
            );
        }
        RerankGate::Proceed => {}
    }

    let (reranked, outcome) = rerank_rows_with_outcome(server, query, rows, top_k).await;
    let policy = match outcome {
        RerankOutcome::Applied => SearchRerankPolicy::Applied,
        RerankOutcome::Fallback => {
            eprintln!(
                "[search_memory] rerank fail-open: query_hash={} top_k={}",
                stable_hash(query),
                top_k
            );
            SearchRerankPolicy::Fallback
        }
        RerankOutcome::NotNeeded => SearchRerankPolicy::NotNeeded,
    };
    (reranked, policy)
}

/// Pure rerank gate decision (#2305 finding 2). Kept free of I/O so the
/// skip/throttle/proceed contract is unit-testable against synthetic rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RerankGate {
    /// The first row is a high-confidence exact-token leader with no close
    /// high-confidence exact competitor: keep the skip.
    SkipExactToken,
    /// The top two scores are clearly apart: keep the cost/confidence throttle.
    Throttled,
    /// Ambiguous at the top (or a close exact-token competitor pair): the
    /// model should order the candidates.
    Proceed,
}

const RERANK_AMBIGUITY_GAP: f64 = 0.15;
const RERANK_THROTTLE_SYMBOLIC_FLOOR: f64 = 0.50;
const RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR: f64 = 0.55;
const RERANK_CROSS_SCRIPT_SUBJECT_ABSTENTION_FLOOR: f64 = 0.45;

fn leader_has_strong_lexical_grounding(rows: &[Value]) -> bool {
    let Some(leader) = rows.first() else {
        return true;
    };
    if leader.get("match_type").and_then(Value::as_str) == Some("exact_token") {
        return true;
    }
    let Some(score) = leader.get("score").and_then(Value::as_object) else {
        return true;
    };
    if !score.contains_key("symbolic")
        && !score.contains_key("vector")
        && !score.contains_key("fts")
    {
        return true;
    }
    let symbolic = score.get("symbolic").and_then(Value::as_f64).unwrap_or(0.0);
    symbolic >= RERANK_THROTTLE_SYMBOLIC_FLOOR
}

pub(crate) fn rerank_gate_decision(
    rows: &[Value],
    exact_hc_indices: &[usize],
    top_k: usize,
) -> RerankGate {
    // Ambiguity is the gap between the two largest scores on a sorted score
    // view — the order WITHIN top_k is caller-visible, so "every candidate
    // fits" is not "no need to rerank", but the display array itself may be
    // pack-reordered and is not score-sorted, so rows[0]/rows[1] positions
    // cannot measure it.
    let mut score_view: Vec<f64> = rows.iter().map(search_score).collect();
    score_view.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let ambiguous = score_view.len() >= 2 && score_view[0] - score_view[1] < RERANK_AMBIGUITY_GAP;

    // Exact-token protection, keyed on the FIRST row (the pre-#2305
    // contract): a high-confidence exact-token leader keeps the skip. The
    // skip is released ONLY when another high-confidence exact-token
    // candidate sits within the ambiguity band OF THE LEADER — ambiguity
    // among non-exact rows must not lift the leader's protection, and a
    // lone exact candidate in the back must not swallow a useful rerank.
    if exact_hc_indices.first() == Some(&0) {
        let leader = search_score(&rows[0]);
        let exact_competitor_close = exact_hc_indices
            .iter()
            .skip(1)
            .any(|&index| (leader - search_score(&rows[index])).abs() < RERANK_AMBIGUITY_GAP);
        if !exact_competitor_close {
            return RerankGate::SkipExactToken;
        }
    }

    if rows.len() > top_k || !leader_has_strong_lexical_grounding(rows) {
        return RerankGate::Proceed;
    }

    if !ambiguous {
        return RerankGate::Throttled;
    }
    RerankGate::Proceed
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn interactive_defaults_respect_operator_and_caller_opt_out() {
        for (tool, action, expected) in [
            ("tachi_search", "", true),
            ("tachi_memory", "search", true),
            ("tachi_memory", "ask", true),
            ("tachi_memory", "briefing", false),
            ("tachi_memory", "save", false),
            ("tachi_task", "search", false),
        ] {
            let mut args = json!({"action":action, "query":"synthetic"});
            let map = args.as_object_mut().unwrap();
            default_interactive_rerank(tool, map, false);
            assert!(!map.contains_key("enable_rerank"));
            default_interactive_rerank(tool, map, true);
            assert_eq!(
                map.get("enable_rerank").and_then(Value::as_bool),
                expected.then_some(true)
            );
            for supplied in [json!(false), json!(true), Value::Null] {
                map.insert("enable_rerank".into(), supplied.clone());
                default_interactive_rerank(tool, map, true);
                assert_eq!(map["enable_rerank"], supplied);
            }
        }
    }

    #[test]
    fn rerank_payload_scrubs_before_clipping_unicode_candidates() {
        let token = "a".repeat(40);
        let row = json!({"text": format!("{} Authorization: Bearer {token}", "中".repeat(995))});
        let doc = build_rerank_document(&row);
        assert!(doc.is_empty());
        assert!(!doc.contains("aaaa"));
        assert_eq!(
            build_rerank_document(&json!({"text":"中".repeat(2000)}))
                .chars()
                .count(),
            1024
        );
    }

    #[test]
    fn rerank_never_sends_unscreenable_body_fragments() {
        for row in [
            json!({"summary":"safe", "excerpt":"partial"}),
            json!({"text":"-----BEGIN PRIVATE KEY-----\nexample"}),
            json!({"text":"unmarked tail", "path":"/notes/test/c001"}),
            json!({"text":"unmarked tail", "text_fragment":true}),
            json!({"summary":"safe", "excerpt":"partial", "text_omitted_budget":true}),
            json!({"summary":"safe", "text":"partial...", "text_truncated":true}),
        ] {
            assert!(build_rerank_document(&row).is_empty());
        }
    }

    #[test]
    fn capture_summary_cannot_reintroduce_a_partial_credential() {
        let body = format!(
            "{} Authorization: Bearer {}",
            "中".repeat(72),
            "a".repeat(40)
        );
        let summary = body.chars().take(100).collect::<String>();
        assert!(summary.ends_with("aaaa"));
        let mut row = json!({"text":body,"summary":summary,"keywords":[summary],"topic":summary,"excerpt":summary});
        assert!(!build_rerank_document(&row).contains("aaaa"));
        row["text"] = json!("complete clean body");
        assert_eq!(build_rerank_document(&row), "complete clean body");
        row.as_object_mut().unwrap().remove("text");
        row["text_omitted_budget"] = json!(true);
        assert!(build_rerank_document(&row).is_empty());
    }

    fn row(final_score: f64) -> Value {
        json!({"id": final_score.to_string(), "score": {"final": final_score}})
    }

    #[test]
    fn exact_leader_with_distant_exact_tail_keeps_the_skip() {
        // #2305 review counterexample: ambiguity between the exact leader
        // (1.0) and a NON-exact row (0.98) must not release the skip when
        // the only other exact row is far away (0.40).
        let rows = [row(1.0), row(0.98), row(0.40)];
        assert_eq!(
            rerank_gate_decision(&rows, &[0, 2], 3),
            RerankGate::SkipExactToken
        );
    }

    #[test]
    fn lone_exact_candidate_in_the_back_does_not_swallow_rerank() {
        // #2305 review counterexample: only the LAST row is high-confidence
        // exact. The first row is not the exact leader, so the old rerank
        // path must proceed (previously this shape wrongly skipped and
        // dropped the exact row).
        let rows = [row(1.0), row(0.97), row(0.94)];
        assert_eq!(rerank_gate_decision(&rows, &[2], 3), RerankGate::Proceed);
    }

    #[test]
    fn close_exact_pair_releases_the_skip() {
        let rows = [row(0.571), row(0.571), row(0.2)];
        assert_eq!(rerank_gate_decision(&rows, &[0, 1], 3), RerankGate::Proceed);
    }

    #[test]
    fn clear_leader_keeps_the_throttle() {
        let rows = [row(1.0), row(0.6), row(0.55)];
        assert_eq!(rerank_gate_decision(&rows, &[], 3), RerankGate::Throttled);
    }

    #[test]
    fn near_tie_without_exact_rows_proceeds() {
        let rows = [row(0.9), row(0.88), row(0.5)];
        assert_eq!(rerank_gate_decision(&rows, &[], 3), RerankGate::Proceed);
    }

    #[test]
    fn overflow_tail_or_weak_lexical_leader_proceeds_to_rerank() {
        let overflow = [row(1.0), row(0.6), row(0.55), row(0.54)];
        assert_eq!(
            rerank_gate_decision(&overflow, &[], 3),
            RerankGate::Proceed,
            "expanded tail candidates beyond top_k must reach rerank for promotion"
        );
        let weak_leader = [
            json!({"id": "a", "score": {"final": 1.0, "vector": 0.46, "fts": 0.25, "symbolic": 0.18}}),
            json!({"id": "b", "score": {"final": 0.65, "vector": 0.44, "fts": 0.0, "symbolic": 0.0}}),
        ];
        assert_eq!(
            rerank_gate_decision(&weak_leader, &[], 5),
            RerankGate::Proceed,
            "normalized leader with weak lexical symbolic coverage must reach cross-encoder check"
        );
    }
}

// ─── Rerank execution (relocated from the foundry recall module) ─────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RerankOutcome {
    Applied,
    Fallback,
    NotNeeded,
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x30000..=0x3134F
    )
}

fn extract_ascii_identifier_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            cur.push(ch.to_ascii_lowercase());
        } else {
            if cur.len() >= 2 {
                out.push(cur.clone());
            }
            cur.clear();
        }
    }
    out
}

/// Mixed CJK + ASCII queries targeting a non-CJK record artificially dilute
/// `score.symbolic` because Han query units cannot match an English document
/// even when 100% of the query's ASCII technical subject tokens are present.
fn cross_script_ascii_subject_covered(query: &str, doc: &str) -> bool {
    if !query.chars().any(is_cjk_char) || doc.chars().any(is_cjk_char) {
        return false;
    }
    let query_tokens = extract_ascii_identifier_tokens(query);
    if query_tokens.is_empty()
        || !query_tokens
            .iter()
            .any(|t| t.len() >= 4 && t.chars().any(|c| c.is_ascii_alphabetic()))
    {
        return false;
    }
    let doc_tokens: std::collections::HashSet<String> =
        extract_ascii_identifier_tokens(doc).into_iter().collect();
    query_tokens.iter().all(|t| doc_tokens.contains(t))
}

fn row_requires_cross_encoder_floor(row: &Value) -> bool {
    if row.get("match_type").and_then(Value::as_str) == Some("exact_token") {
        return false;
    }
    let Some(score) = row.get("score").and_then(Value::as_object) else {
        return false;
    };
    if !score.contains_key("symbolic")
        && !score.contains_key("vector")
        && !score.contains_key("fts")
    {
        return false;
    }
    let symbolic = score.get("symbolic").and_then(Value::as_f64).unwrap_or(0.0);
    symbolic < RERANK_THROTTLE_SYMBOLIC_FLOOR
}

/// Rows searched with `enable_rerank` arrive with complete bodies. Spend the
/// evidence budget on the order the caller will actually see.
fn finish_reranked_rows(mut rows: Vec<Value>, top_k: usize) -> Vec<Value> {
    rows.truncate(top_k);
    apply_aggregate_evidence_budget(&mut rows);
    rows
}

/// Run the configured rerank provider over `rows` and merge its ordering with a
/// hybrid-score floor so the top-K always contains the strongest lexical
/// candidates. Returns the reranked rows (truncated to `top_k`, within the
/// evidence budget) and whether the model's order was applied, fell back, or
/// was not needed. Search the rows with `enable_rerank` so bodies are complete.
pub(crate) async fn rerank_rows_with_outcome(
    server: &MemoryServer,
    query: &str,
    rows: Vec<Value>,
    top_k: usize,
) -> (Vec<Value>, RerankOutcome) {
    let (rows, outcome) = rerank_full_rows(server, query, rows, top_k).await;
    (finish_reranked_rows(rows, top_k), outcome)
}

async fn rerank_full_rows(
    server: &MemoryServer,
    query: &str,
    rows: Vec<Value>,
    top_k: usize,
) -> (Vec<Value>, RerankOutcome) {
    if rows.len() <= 1 || tachi_runtime_core::secret_scan::contains_secret_like(query) {
        return (
            rows.into_iter().take(top_k).collect(),
            RerankOutcome::NotNeeded,
        );
    }

    let docs = rows.iter().map(build_rerank_document).collect::<Vec<_>>();
    // Both adapters drop empty documents and map scores back to the original indices.
    if docs
        .iter()
        .filter(|doc| !doc.trim().is_empty())
        .take(2)
        .count()
        < 2
    {
        return (
            rows.into_iter().take(top_k).collect(),
            RerankOutcome::NotNeeded,
        );
    }
    match server.llm.rerank(query, &docs, docs.len()).await {
        Ok(order) => {
            if !order.iter().any(|&(index, _)| index < rows.len()) {
                return (
                    rows.into_iter().take(top_k).collect(),
                    RerankOutcome::Fallback,
                );
            }
            let mut provider_scores: std::collections::HashMap<usize, f64> =
                std::collections::HashMap::with_capacity(order.len());
            for &(index, score) in &order {
                if index < rows.len() {
                    provider_scores.entry(index).or_insert(score);
                }
            }
            let mut surviving_rows = Vec::with_capacity(rows.len());
            let mut new_index_of = vec![None; rows.len()];
            for (orig_idx, row) in rows.iter().enumerate() {
                let floor = if cross_script_ascii_subject_covered(query, &docs[orig_idx]) {
                    RERANK_CROSS_SCRIPT_SUBJECT_ABSTENTION_FLOOR
                } else {
                    RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR
                };
                let abstain = row_requires_cross_encoder_floor(row)
                    && provider_scores
                        .get(&orig_idx)
                        .is_some_and(|&score| score < floor);
                if !abstain {
                    new_index_of[orig_idx] = Some(surviving_rows.len());
                    surviving_rows.push(row.clone());
                }
            }
            if surviving_rows.is_empty() {
                return (Vec::new(), RerankOutcome::Applied);
            }
            let remapped_order: Vec<(usize, f64)> = order
                .iter()
                .filter_map(|&(orig_idx, score)| {
                    let mapped = new_index_of.get(orig_idx).copied().flatten()?;
                    Some((mapped, score))
                })
                .collect();
            let out = merge_rerank_order_with_hybrid_floor(&surviving_rows, &remapped_order, top_k);
            if out.is_empty() {
                (
                    rows.into_iter().take(top_k).collect(),
                    RerankOutcome::Fallback,
                )
            } else {
                (out, RerankOutcome::Applied)
            }
        }
        Err(err) => {
            // Runtime provider errors keep graceful hybrid fallback, but the
            // response must carry a degraded marker (config errors fail at
            // LlmClient construction and never reach this path).
            tracing::warn!("[rerank] failed, falling back to hybrid ranking: {err}");
            let mut fallback_rows: Vec<Value> = rows.into_iter().take(top_k).collect();
            // Rides #926's recall_degradation plumbing (lexical_only wins if both apply).
            super::attach_rerank_fallback_degraded(&mut fallback_rows, &err);
            (fallback_rows, RerankOutcome::Fallback)
        }
    }
}

fn build_rerank_document(row: &Value) -> String {
    // Derived fields (including capture_session's 100-character summary)
    // can contain fragments that no longer match a credential detector.
    // Never reconstruct missing evidence from them, even for legacy rows.
    if [
        "text_truncated",
        "text_omitted_budget",
        "text_fragment",
        "text_budget_truncated",
    ]
    .iter()
    .any(|key| row[*key] == true)
    {
        return String::new();
    }
    let Some(body) = row.get("text").and_then(Value::as_str) else {
        return String::new();
    };
    // Old cache rows may only retain the remember child path.
    let legacy_child = row["path"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .and_then(|leaf| leaf.strip_prefix('c'))
        .is_some_and(|digits| digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit()));
    if legacy_child || tachi_runtime_core::secret_scan::contains_secret_like(body) {
        return String::new();
    }
    body.chars().take(1024).collect()
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};
    use tachi_llm::llm::{ChatLaneConfig, ProviderRuntimeConfig};
    use tachi_llm::{LlmClient, RerankConfig, RerankProviderKind};

    async fn server_with_local_rerank(
        app: Router,
    ) -> (crate::tests::TestServer, tokio::task::AbortHandle) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/rerank", listener.local_addr().unwrap());
        let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let unused = ChatLaneConfig {
            base_url: "https://unused.test/v1/chat/completions".into(),
            model: "unused".into(),
            api_key_envs: vec![],
        };
        let mut server = crate::tests::make_server();
        server.replace_llm(
            LlmClient::new_with_config(
                ProviderRuntimeConfig {
                    extract: unused.clone(),
                    summary: unused.clone(),
                    reasoning: unused.clone(),
                    distill: unused,
                    rerank: RerankConfig {
                        provider: RerankProviderKind::Local,
                        local_endpoint: Some(endpoint),
                    },
                },
                None,
            )
            .unwrap(),
        );
        (server, provider.abort_handle())
    }

    /// Every candidate must compete, however long: the evidence budget trims
    /// the answer, not the reranker's input. Bodies are still screened whole.
    #[tokio::test]
    async fn long_candidates_reach_the_reranker_and_the_budget_follows_its_order() {
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/rerank",
                post(
                    |State(sent): State<Arc<Mutex<Vec<String>>>>, Json(body): Json<Value>| async move {
                        let docs: Vec<String> =
                            serde_json::from_value(body["documents"].clone()).unwrap();
                        let mut data: Vec<Value> = docs
                            .iter()
                            .enumerate()
                            .map(|(index, doc)| {
                                let winner = doc.contains("winning");
                                json!({"index": index,
                                    "relevance_score": if winner { 0.99 } else { 0.6 }})
                            })
                            .collect();
                        // Providers answer best first.
                        data.sort_by_key(|item| item["relevance_score"] != 0.99);
                        *sent.lock().unwrap() = docs;
                        Json(json!({ "data": data }))
                    },
                ),
            )
            .with_state(sent.clone());
        let (server, provider) = server_with_local_rerank(app).await;
        let secret = format!("Authorization: Bearer {}", "a".repeat(40));
        server
            .with_global_store(|store| {
                for i in 0..10 {
                    let mut entry = crate::tests::make_entry(&format!("long-{i}"));
                    entry.path = format!("/notes/long-{i}");
                    // Fewer matches push the last ones past the budget's head.
                    let hits = "longcandidate ".repeat(12 - i);
                    let topic = if i == 8 { "winning" } else { "ordinary" };
                    let tail = if i == 9 { secret.as_str() } else { "" };
                    entry.text = format!("{hits}{topic} {i} {} {tail}", "body ".repeat(2400));
                    store.upsert(&entry).map_err(|error| error.to_string())?;
                }
                Ok(())
            })
            .unwrap();

        let params: SearchMemoryParams = serde_json::from_value(json!({
            "query": "longcandidate", "top_k": 5, "enable_rerank": true, "format": "json",
            "auto_conversation_scope": false,
        }))
        .unwrap();
        let raw = crate::memory_search_ops::handle_search_memory(&server, params, false)
            .await
            .unwrap();
        provider.abort();

        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 9, "all but the credential-bearing body");
        assert!(sent.iter().all(|doc| doc.chars().count() == 1024));
        assert!(!sent.iter().any(|doc| doc.contains("ordinary 9")));

        let rows: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(rows.len(), 5, "{raw}");
        let ids: Vec<_> = rows.iter().map(|row| row["id"].clone()).collect();
        let winner = rows.iter().find(|row| row["id"] == "long-8");
        let winner = winner.unwrap_or_else(|| panic!("promoted row missing: {ids:?}"));
        assert!(winner["text"].as_str().unwrap().len() > 1200, "{winner}");
        let total: usize = rows
            .iter()
            .filter_map(|row| row["text"].as_str())
            .map(|text| text.chars().count())
            .sum();
        assert_eq!(total, 48_000, "the answer still honours the budget");
    }

    #[tokio::test]
    async fn unusable_provider_result_preserves_hybrid_rows_and_reports_fallback() {
        let response = Arc::new(Mutex::new(json!({"data": []})));
        let app = Router::new()
            .route(
                "/rerank",
                post(|State(body): State<Arc<Mutex<Value>>>| async move {
                    Json(body.lock().unwrap().clone())
                }),
            )
            .with_state(response.clone());
        let (server, provider) = server_with_local_rerank(app).await;
        let rows = vec![
            json!({"id": "a", "text": "first candidate", "score": {"final": 0.9},
                "relevance": 0.8, "recall_quality": {"vector_coverage": 1.0}}),
            json!({"id": "b", "text": "second candidate", "score": {"final": 0.88},
                "relevance": 0.7, "recall_quality": {"status": "degraded",
                    "degraded": "lexical_only: unavailable embedding"}}),
            json!({"id": "c", "text": "third candidate", "score": {"final": 0.4}}),
        ];
        let (local, outcome) =
            rerank_rows_with_outcome(&server, "-----BEGIN PRIVATE KEY-----", rows.clone(), 2).await;
        assert_eq!(outcome, RerankOutcome::NotNeeded);
        assert_eq!(local, rows[..2]);
        for body in [
            json!({"data": []}),
            json!({"data": [{"index": 3, "relevance_score": 0.9}]}),
        ] {
            *response.lock().unwrap() = body;
            let (actual, policy) =
                apply_search_rerank_policy(&server, "choose candidates", rows.clone(), 2, true)
                    .await;
            assert_eq!(policy, SearchRerankPolicy::Fallback);
            assert_eq!(actual.len(), 2);
            for (row, original) in actual.iter().zip(&rows) {
                let mut expected = original.clone();
                expected["recall_quality"] = row["recall_quality"].clone();
                assert_eq!(
                    row, &expected,
                    "fallback must preserve every non-quality field"
                );
            }
            assert_eq!(actual[0]["recall_quality"]["status"], "degraded");
            assert_eq!(actual[0]["recall_quality"]["vector_coverage"], 1.0);
            assert!(actual[0]["recall_quality"]["degraded"]
                .as_str()
                .unwrap()
                .starts_with("rerank_fallback:"));
            assert_eq!(actual[1]["recall_quality"], rows[1]["recall_quality"]);
        }
        provider.abort();
    }

    #[tokio::test]
    async fn weak_lexical_candidates_below_cross_encoder_floor_abstain_cleanly() {
        let response = Arc::new(Mutex::new(json!({
            "data": [
                {"index": 0, "relevance_score": 0.42},
                {"index": 1, "relevance_score": 0.38}
            ]
        })));
        let app = Router::new()
            .route(
                "/rerank",
                post(|State(body): State<Arc<Mutex<Value>>>| async move {
                    Json(body.lock().unwrap().clone())
                }),
            )
            .with_state(response.clone());
        let (server, provider) = server_with_local_rerank(app).await;
        let weak_rows = vec![
            json!({
                "id": "noise-a",
                "summary": "Unrelated note A",
                "text": "Unrelated memory text A",
                "score": {"final": 1.0, "vector": 0.48, "fts": 0.25, "symbolic": 0.18}
            }),
            json!({
                "id": "noise-b",
                "summary": "Unrelated note B",
                "text": "Unrelated memory text B",
                "score": {"final": 0.65, "vector": 0.45, "fts": 0.0, "symbolic": 0.0}
            }),
        ];
        let (abstained, policy) = apply_search_rerank_policy(
            &server,
            "fabricated out of corpus premise query",
            weak_rows.clone(),
            5,
            true,
        )
        .await;
        assert_eq!(policy, SearchRerankPolicy::Applied);
        assert!(
            abstained.is_empty(),
            "weak-lexical candidates scored < 0.55 by cross-encoder must abstain: {abstained:?}"
        );

        // When an abstained head-floor candidate is dropped pre-merge, valid tail candidates fill top_k.
        let head_noise_plus_tail = vec![
            json!({
                "id": "head-noise",
                "text": "Unrelated head row",
                "score": {"final": 1.0, "vector": 0.48, "fts": 0.1, "symbolic": 0.1}
            }),
            json!({
                "id": "valid-1",
                "text": "Relevant row 1",
                "score": {"final": 0.9, "vector": 0.46, "fts": 0.1, "symbolic": 0.1}
            }),
            json!({
                "id": "valid-2",
                "text": "Relevant row 2",
                "score": {"final": 0.5, "vector": 0.45, "fts": 0.0, "symbolic": 0.1}
            }),
        ];
        *response.lock().unwrap() = json!({
            "data": [
                {"index": 2, "relevance_score": 0.82},
                {"index": 1, "relevance_score": 0.74},
                {"index": 0, "relevance_score": 0.41}
            ]
        });
        let (promoted, policy2) = apply_search_rerank_policy(
            &server,
            "cross lingual semantic query",
            head_noise_plus_tail,
            2,
            true,
        )
        .await;
        assert_eq!(policy2, SearchRerankPolicy::Applied);
        assert_eq!(
            promoted
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["valid-1", "valid-2"],
            "abstained head candidate must not consume a top_k slot"
        );

        // Cross-script mixed CJK + ASCII query targeting a pure-English record that covers
        // 100% of the query's ASCII technical subject survives at >= 0.45 while missing
        // subject candidates still abstain below 0.55.
        let cross_script_rows = vec![
            json!({
                "id": "en-full-subject",
                "text": "Preference: always isolate recall_simulate evaluation runs in temporary directories.",
                "score": {"final": 1.0, "vector": 0.49, "fts": 0.43, "symbolic": 0.125}
            }),
            json!({
                "id": "en-missing-subject",
                "text": "Unrelated English note about temporary directories.",
                "score": {"final": 0.37, "vector": 0.44, "fts": 0.10, "symbolic": 0.08}
            }),
        ];
        *response.lock().unwrap() = json!({
            "data": [
                {"index": 0, "relevance_score": 0.50},
                {"index": 1, "relevance_score": 0.50}
            ]
        });
        let (cross_kept, policy3) = apply_search_rerank_policy(
            &server,
            "为什么在评测时需要隔离 recall_simulate 的运行目录",
            cross_script_rows,
            5,
            true,
        )
        .await;
        assert_eq!(policy3, SearchRerankPolicy::Applied);
        assert_eq!(
            cross_kept
                .iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["en-full-subject"],
            "cross-script candidate covering 100% of ASCII subject tokens must use 0.45 floor while missing-subject row abstains"
        );
        provider.abort();
    }
}
