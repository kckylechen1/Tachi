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
    rows: Vec<Value>,
    top_k: usize,
    enable_rerank: bool,
) -> (Vec<Value>, SearchRerankPolicy) {
    apply_rerank(
        server,
        query,
        rows,
        top_k,
        enable_rerank,
        Evidence::Standard,
    )
    .await
}

/// The ordinary gate also serves Wiki, Foundry and explicitly scoped reads.
/// Only a default workspace query may use the additional evidence rules.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Evidence {
    Standard,
    Workspace,
    Translation,
}

pub(super) async fn apply_rerank(
    server: &MemoryServer,
    query: &str,
    mut rows: Vec<Value>,
    top_k: usize,
    enable_rerank: bool,
    evidence: Evidence,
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

    let (reranked, outcome) = rerank_full_rows(server, query, rows, top_k, evidence).await;
    let reranked = finish_reranked_rows(reranked, top_k);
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
const MARGINAL_SCORE: std::ops::Range<f64> = 0.40..RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR;
const RUNNER_UP_RATIO: f64 = 0.90;
pub(crate) const CLOSE_VECTOR_RATIO: f64 = 0.95;
const RERANK_CROSS_SCRIPT_SUBJECT_ABSTENTION_FLOOR: f64 = 0.45;

/// Below even the more permissive cross-script floor. A missing provider
/// score says nothing about relevance.
pub(crate) fn low_rerank_score(row: &Value) -> bool {
    row["rerank_score"]
        .as_f64()
        .is_some_and(|score| score < RERANK_CROSS_SCRIPT_SUBJECT_ABSTENTION_FLOOR)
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

    if rows.len() > top_k || rows.first().is_some_and(weak_lexical_match) {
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

// A translation can have little literal overlap. A mixed query must still
// establish its ASCII subject through the normal lexical gate.
pub(super) fn single_script_is_han(query: &str) -> Option<bool> {
    let han = query.chars().any(is_cjk_char);
    let latin = query.chars().any(|ch| ch.is_ascii_alphabetic());
    (han != latin && (!han || !query.chars().any(|ch| ch.is_ascii_digit()))).then_some(han)
}

pub(crate) fn translated_body(han: bool, body: &str) -> bool {
    body.chars().any(is_cjk_char) != han
        && (!han || body.chars().any(|ch| ch.is_ascii_alphabetic()))
}

// Comparing the stores is useful when two semantic hits are close and
// the reranker narrowly prefers a different hit from the vector search.
pub(crate) fn contested_vector(rows: &[Value], best_vector: f64) -> bool {
    let floor = memcore::RecallConfig::get().vector_only_similarity_floor;
    let mut vector_leader_score = 0.0_f64;
    let mut best_model = 0.0;
    let mut winning_vector = 0.0_f64;
    for row in rows {
        let Some(model) = row["rerank_score"].as_f64() else {
            continue;
        };
        let Some(v) = row["score"]["vector"].as_f64() else {
            continue;
        };
        if v == best_vector {
            vector_leader_score = vector_leader_score.max(model);
        }
        // Keyword hits can win the rerank without passing the vector floor.
        // Check the actual winner, including all tied scores, before comparing.
        if model > best_model {
            best_model = model;
            winning_vector = v;
        } else if model == best_model {
            winning_vector = winning_vector.min(v);
        }
    }
    winning_vector > 0.0
        && winning_vector >= floor
        && best_model >= RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR
        && vector_leader_score < best_model
        && vector_leader_score > best_model * RUNNER_UP_RATIO
}

pub(crate) fn marginal_translation(query: &str, row: &Value) -> Option<bool> {
    let score = row["rerank_score"].as_f64()?;
    if !MARGINAL_SCORE.contains(&score) {
        return None;
    }
    let han = single_script_is_han(query)?;
    translated_body(han, complete_body(row)?).then_some(han)
}

// Require a complete comparison of the screened documents and a 10% model
// lead. Below the vector floor only a strong translation can be returned.
// For weaker scores require a normal vector match plus either a translation
// or a clear vector lead independent of the model's order.
fn corroborated_winner(
    query: &str,
    rows: &[Value],
    docs: &[String],
    scores: &std::collections::HashMap<usize, f64>,
    evidence: Evidence,
) -> Option<usize> {
    if evidence == Evidence::Standard || scores.len() < 2 {
        return None;
    }
    let (&index, &score) = scores.iter().max_by(|a, b| a.1.total_cmp(b.1))?;
    if !score.is_finite()
        || docs
            .iter()
            .enumerate()
            .any(|(i, d)| !d.trim().is_empty() && !scores.contains_key(&i))
        || scores
            .iter()
            .any(|(&i, &s)| !s.is_finite() || (i != index && s > score * RUNNER_UP_RATIO))
        || docs[index].trim().is_empty()
        || rows[index]["graph_injected"] == true
    {
        return None;
    }
    let translated = translated_body(single_script_is_han(query)?, &docs[index]);
    if evidence == Evidence::Translation {
        return (translated && score >= RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR).then_some(index);
    }
    let vector = rows[index]["score"]["vector"].as_f64()?;
    if !MARGINAL_SCORE.contains(&score)
        || !weak_lexical_match(&rows[index])
        || vector < memcore::RecallConfig::get().vector_only_similarity_floor
        || vector <= 0.0
    {
        return None;
    }
    let distinct = vector >= 0.50
        && rows.iter().enumerate().all(|(i, row)| {
            i == index
                || row["score"]["vector"]
                    .as_f64()
                    .is_some_and(|v| v <= vector * CLOSE_VECTOR_RATIO)
        });
    (distinct || translated).then_some(index)
}

pub(crate) fn weak_lexical_match(row: &Value) -> bool {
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
    let (rows, outcome) = rerank_full_rows(server, query, rows, top_k, Evidence::Standard).await;
    (finish_reranked_rows(rows, top_k), outcome)
}

async fn rerank_full_rows(
    server: &MemoryServer,
    query: &str,
    rows: Vec<Value>,
    top_k: usize,
    evidence: Evidence,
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
            let winner = corroborated_winner(query, &rows, &docs, &provider_scores, evidence);
            let mut surviving_rows = Vec::with_capacity(rows.len());
            let mut new_index_of = vec![None; rows.len()];
            for (orig_idx, row) in rows.iter().enumerate() {
                if evidence == Evidence::Translation && winner != Some(orig_idx) {
                    continue;
                }
                let floor = if cross_script_ascii_subject_covered(query, &docs[orig_idx]) {
                    RERANK_CROSS_SCRIPT_SUBJECT_ABSTENTION_FLOOR
                } else {
                    RERANK_WEAK_LEXICAL_ABSTENTION_FLOOR
                };
                let abstain = winner != Some(orig_idx)
                    && weak_lexical_match(row)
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

pub(crate) fn complete_body(row: &Value) -> Option<&str> {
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
        return None;
    }
    // Old cache rows may only retain the remember child path.
    let legacy_child = row["path"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .and_then(|leaf| leaf.strip_prefix('c'))
        .is_some_and(|digits| digits.len() == 3 && digits.bytes().all(|b| b.is_ascii_digit()));
    if legacy_child {
        return None;
    }
    row["text"].as_str().filter(|s| !s.is_empty())
}

fn build_rerank_document(row: &Value) -> String {
    let Some(body) = complete_body(row) else {
        return String::new();
    };
    if tachi_runtime_core::secret_scan::contains_secret_like(body) {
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
        let mut server = crate::tests::make_server();
        let provider = install_rerank(&mut server, app).await;
        (server, provider)
    }

    async fn install_rerank(
        server: &mut crate::tests::TestServer,
        app: Router,
    ) -> tokio::task::AbortHandle {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/rerank", listener.local_addr().unwrap());
        let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let unused = ChatLaneConfig {
            base_url: "https://unused.test/v1/chat/completions".into(),
            model: "unused".into(),
            api_key_envs: vec![],
        };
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
        provider.abort_handle()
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
    async fn corroborated_winner_needs_independent_evidence_and_a_clear_model_lead() {
        let app = Router::new().route(
            "/rerank",
            post(|| async {
                Json(json!({"data": [
                    {"index": 1, "relevance_score": 0.43},
                    {"index": 0, "relevance_score": 0.31}
                ]}))
            }),
        );
        let (server, provider) = server_with_local_rerank(app).await;
        let rows = |text: &str, vector: f64| {
            vec![
                json!({"id":"weak","text":"weekly build report",
                "score":{"final":1.0,"vector":0.47,"symbolic":0.2}}),
                json!({"id":"manual","text":text,
                "score":{"final":0.7,"vector":vector,"symbolic":0.1}}),
            ]
        };
        let query = "How should I recover my workspace?";
        for (text, score, keep) in [
            ("工作目录恢复说明", 0.46, true),
            ("工作目录恢复说明", 0.38, false),
            ("older restoration notes", 0.46, false),
            ("older restoration notes", 0.56, true),
        ] {
            let (out, policy) = apply_rerank(
                &server,
                query,
                rows(text, score),
                5,
                true,
                Evidence::Workspace,
            )
            .await;
            assert_eq!(policy, SearchRerankPolicy::Applied);
            assert_eq!(out.len(), usize::from(keep), "{text} @ {score}");
            if keep {
                assert_eq!(out[0]["id"], "manual");
                assert_eq!(out[0]["rerank_score"], 0.43);
            }
        }
        let mut candidates = rows("工作目录恢复说明", 0.46);
        let (standard, _) =
            apply_search_rerank_policy(&server, query, candidates.clone(), 5, true).await;
        assert!(standard.is_empty());
        let docs = candidates
            .iter()
            .map(build_rerank_document)
            .collect::<Vec<_>>();
        for scores in [vec![(1, 0.43), (0, 0.41)], vec![(1, 0.43)]] {
            assert_eq!(
                corroborated_winner(
                    query,
                    &candidates,
                    &docs,
                    &scores.into_iter().collect(),
                    Evidence::Workspace
                ),
                None
            );
        }
        // A wide vector lead cannot supply a missing named subject.
        let (mixed, _) = apply_rerank(
            &server,
            "如何恢复 Proxima 工作区",
            rows("older restoration notes", 0.56),
            5,
            true,
            Evidence::Workspace,
        )
        .await;
        assert!(mixed.is_empty());
        candidates[1]["graph_injected"] = json!(true);
        let (graph, _) =
            apply_rerank(&server, query, candidates, 5, true, Evidence::Workspace).await;
        assert!(graph.is_empty());
        provider.abort();
    }

    #[tokio::test]
    async fn workspace_recall_rechecks_translations_read_only_and_rejects_a_tie() {
        use crate::memory_search_ops::{routing_config::RecallSource, search_memory_in_store};
        use crate::tool_params::StoreRef;
        let (mut server, _db) = crate::tests::make_server_with_project_fixture("translations");
        let source = RecallSource {
            store: StoreRef::BoundProject,
            memory: true,
            wiki: false,
            record_access: true,
            local_only: false,
        };
        let mut query_vec = vec![0.0f32; 1024];
        query_vec[0] = 1.0;
        server
            .with_project_store(|store| {
                for (index, (text, similarity)) in [
                    ("monthly spending", 0.48f32),
                    ("yearly budget", 0.46),
                    ("restore previous workspace", 0.44),
                    ("documents folder", 0.43),
                    ("archived files", 0.38),
                ]
                .into_iter()
                .enumerate()
                {
                    let mut entry = crate::tests::make_entry(text);
                    entry.text = text.into();
                    let mut v = vec![0.0f32; 1024];
                    v[0] = 1.0 - 2.0 * (1.0 - similarity).powi(2);
                    v[index + 1] = (1.0 - v[0] * v[0]).sqrt();
                    entry.vector = Some(v);
                    store.upsert(&entry).map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let app =
            Router::new()
                .route(
                    "/rerank",
                    post(
                        |State(sent): State<Arc<Mutex<Vec<Vec<String>>>>>,
                         Json(body): Json<Value>| async move {
                            let docs: Vec<String> =
                                serde_json::from_value(body["documents"].clone()).unwrap();
                            sent.lock().unwrap().push(docs.clone());
                            let data: Vec<_> = docs
                                .iter()
                                .enumerate()
                                .map(|(index, text)| {
                                    let score = if text.starts_with("restore") {
                                        0.64
                                    } else if text.starts_with("documents")
                                        && body["query"].as_str().unwrap().contains("其他")
                                    {
                                        0.63
                                    } else {
                                        0.2
                                    };
                                    json!({"index":index,"relevance_score":score})
                                })
                                .collect();
                            Json(json!({"data":data}))
                        },
                    ),
                )
                .with_state(sent.clone());
        let provider = install_rerank(&mut server, app).await;
        let params: SearchMemoryParams = serde_json::from_value(json!({
            "query":"如何找回工作目录", "query_vec":query_vec, "top_k":5, "enable_rerank":true,
            "auto_conversation_scope":false,"graph_expand_hops":0,"format":"json"
        }))
        .unwrap();
        let page = search_memory_in_store(&server, params.clone(), &source, None, true)
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1, "{:?}", sent.lock().unwrap());
        assert_eq!(page.rows[0]["text"], "restore previous workspace");
        assert_eq!(page.rows[0]["rerank_score"], 0.64);
        let calls = sent.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].len(), 2);
        assert_eq!(calls[1].len(), 2);
        assert!(!calls[0].iter().any(|doc| doc.starts_with("restore")));
        let mut other = params.clone();
        other.query = "其他工作目录".into();
        let tied = search_memory_in_store(&server, other, &source, None, true)
            .await
            .unwrap();
        assert!(tied.rows.is_empty());
        assert_eq!(sent.lock().unwrap().len(), 4);
        server
            .with_project_store(|store| {
                assert_eq!(
                    store
                        .get("restore previous workspace")
                        .unwrap()
                        .unwrap()
                        .access_count,
                    0
                );
                // One missing vector puts coverage at 5/6, below 90%.
                store
                    .upsert(&crate::tests::make_entry("awaiting embedding"))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let degraded = search_memory_in_store(&server, params, &source, None, true)
            .await
            .unwrap();
        assert!(degraded.rows.is_empty());
        assert_eq!(sent.lock().unwrap().len(), 5, "no translation recheck");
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
