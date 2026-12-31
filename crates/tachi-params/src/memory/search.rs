use crate::portable::{
    normalized_candidates_per_channel, normalized_top_k, DEFAULT_GRAPH_EXPAND_HOPS,
    DEFAULT_MMR_THRESHOLD, DEFAULT_SEARCH_CANDIDATES_PER_CHANNEL, DEFAULT_SEARCH_TOP_K,
};
pub use crate::portable::{MAX_SEARCH_CANDIDATES_PER_CHANNEL, MAX_SEARCH_TOP_K};
use memcore::{HybridWeights, RecallConfig, SearchOptions, TagMatch};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Tag matching mode for structured search and list filters (`any` = OR, `all` = AND).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TagMatchMode {
    #[default]
    Any,
    All,
}

impl From<TagMatchMode> for TagMatch {
    fn from(mode: TagMatchMode) -> Self {
        match mode {
            TagMatchMode::Any => TagMatch::Any,
            TagMatchMode::All => TagMatch::All,
        }
    }
}

fn default_top_k() -> usize {
    DEFAULT_SEARCH_TOP_K
}

fn default_candidates() -> usize {
    DEFAULT_SEARCH_CANDIDATES_PER_CHANNEL
}

fn default_mmr_threshold() -> Option<f64> {
    DEFAULT_MMR_THRESHOLD
}

fn default_graph_hops() -> u32 {
    DEFAULT_GRAPH_EXPAND_HOPS
}

fn default_find_similar_top_k() -> usize {
    5
}

fn default_weight_semantic() -> f64 {
    0.40
}

fn default_weight_fts() -> f64 {
    0.30
}

fn default_weight_symbolic() -> f64 {
    0.20
}

fn default_weight_decay() -> f64 {
    0.10
}

fn default_auto_conversation_scope() -> bool {
    true
}

fn default_multi_evidence_pack() -> bool {
    true
}

// ─── Search ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct HybridWeightsParam {
    /// Semantic (vector) weight (default: 0.4)
    #[serde(default = "default_weight_semantic")]
    pub semantic: f64,
    /// Full-text search weight (default: 0.3)
    #[serde(default = "default_weight_fts")]
    pub fts: f64,
    /// Symbolic weight (default: 0.2)
    #[serde(default = "default_weight_symbolic")]
    pub symbolic: f64,
    /// Decay weight (default: 0.1)
    #[serde(default = "default_weight_decay")]
    pub decay: f64,
    /// Use Reciprocal Rank Fusion instead of linear weighted blending.
    #[serde(default)]
    pub use_rrf: bool,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct SearchMemoryParams {
    /// Search query text (optional when structured filters such as tags, category, after, or before are set)
    #[serde(default)]
    pub query: String,

    /// Optional query embedding vector; when provided, enables vector channel
    #[serde(default)]
    pub query_vec: Option<Vec<f32>>,

    /// Number of results to return (default: 6)
    #[serde(default = "default_top_k")]
    pub top_k: usize,

    /// Optional path prefix filter
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Include training/distillation corpus entries such as `/sft/...`.
    /// Defaults to false so normal agent recall stays focused on live memory.
    /// Explicit `/sft` path_prefix searches are always treated as opt-in.
    #[serde(default)]
    pub include_training: bool,

    /// Whether to include archived entries
    #[serde(default)]
    pub include_archived: bool,

    /// Number of candidates per channel
    #[serde(default = "default_candidates")]
    pub candidates_per_channel: usize,

    /// MMR diversity threshold (0.0-1.0), set to null to disable
    #[serde(
        default = "default_mmr_threshold",
        deserialize_with = "crate::coerce::opt_f64_from_string_or_number"
    )]
    #[schemars(schema_with = "crate::coerce::opt_number_from_string_or_number_schema")]
    pub mmr_threshold: Option<f64>,

    /// Graph expand hops (0 = disabled, default = 1)
    #[serde(default = "default_graph_hops")]
    pub graph_expand_hops: u32,

    /// Optional relation filter for graph expansion
    #[serde(default)]
    pub graph_relation_filter: Option<String>,

    /// Optional scoring weights override {semantic, fts, symbolic, decay}
    #[serde(default)]
    pub weights: Option<HybridWeightsParam>,

    /// Optional caller-supplied context tokens used to bias recall without
    /// overwriting the original query. Kept as `context_symbols` for
    /// compatibility with HyperMemory adapters, but values are domain-neutral.
    #[serde(default)]
    pub context_symbols: Vec<String>,

    /// Optional agent role for sandbox filtering (e.g. "domain-pack", "code-review")
    #[serde(default)]
    pub agent_role: Option<String>,

    /// Optional project name to search a specific project DB (e.g. "hapi", "sigil").
    /// If omitted, searches the default project DB configured at startup.
    #[serde(default)]
    pub project: Option<String>,

    /// Domain filter — only return memories belonging to this domain.
    /// NULL means no domain filtering.
    #[serde(default)]
    pub domain: Option<String>,

    /// Optional current file path for guide/context-aware retrieval.
    #[serde(default)]
    pub file_context: Option<String>,

    /// Optional current error text for guide/context-aware retrieval.
    #[serde(default)]
    pub error_context: Option<String>,

    /// Enable adaptive Voyage reranking when top hybrid scores are close.
    #[serde(default)]
    pub enable_rerank: bool,

    /// Optional conversation/thread path scope (tachi#2124). When set and
    /// `path_prefix` is empty, applied as the SQL path prefix. When both are
    /// set, the more specific compatible prefix wins; on conflict this scope
    /// wins so multi-hop packing stays inside the intended thread.
    #[serde(default)]
    pub conversation_scope: Option<String>,

    /// Soft-infer conversation scope from dominant parent path among top hits
    /// (tachi#2124). Default on; never hard-drops out-of-scope hits without an
    /// explicit `conversation_scope` / `path_prefix`.
    #[serde(default = "default_auto_conversation_scope")]
    pub auto_conversation_scope: bool,

    /// Assemble a path-leaf-diverse multi-evidence pack from an inflated
    /// candidate window down to `top_k` (tachi#2124). Default on. Set false to
    /// preserve raw hybrid rank order.
    #[serde(default = "default_multi_evidence_pack")]
    pub multi_evidence_pack: bool,

    /// Point-in-time validity filter (ISO 8601). Returns only memories valid at this time.
    #[serde(default)]
    pub as_of: Option<String>,

    /// When true, include superseded (historical) memories in search results
    /// (tachi#2126). Default false — current facts only. History remains
    /// available via `get(id)` without this flag.
    #[serde(default)]
    pub include_superseded: bool,

    /// Include synthetic/test rows in recall. Defaults false.
    #[serde(default)]
    pub include_test: bool,

    /// Optional tag filter matched against stored keywords (alias: keywords, indexed_tags).
    #[serde(default, alias = "keywords", alias = "indexed_tags")]
    pub tags: Vec<String>,

    /// Tag matching mode when `tags` is non-empty: "any" (default) or "all".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_match: Option<TagMatchMode>,

    /// Optional category filter (case-insensitive exact match).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,

    /// Inclusive lower bound on memory timestamp (ISO-8601 date or timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,

    /// Inclusive upper bound on memory timestamp (ISO-8601 date or timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,

    /// Optional pagination limit override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,

    /// Optional zero-based pagination offset.
    #[serde(default)]
    pub offset: usize,

    /// When true, include the full `metadata` blob on each result row. Off by
    /// default to keep token usage tight; the kanban board sets this so it can
    /// surface `a2a_state`, `eval_ledger_id`, `agent`, etc.
    #[serde(default)]
    pub include_metadata: bool,

    /// Response shape for the raw `search_memory` MCP tool. Omitted, empty,
    /// or anything other than "json" renders a compact human-readable
    /// markdown digest (tachi#1201 k3); pass "json" explicitly to get the
    /// full JSON row array, byte-identical to the pre-k3 unconditional
    /// shape. NOTE the default polarity here is the OPPOSITE of the
    /// `tachi_memory`/`tachi_search` facade's `format` field (that one
    /// defaults an omitted value to JSON) — this field only governs the raw
    /// `search_memory` tool, not the higher-level facades.
    #[serde(default)]
    pub format: Option<String>,
}

impl SearchMemoryParams {
    pub fn has_structured_filters(&self) -> bool {
        self.tags.iter().any(|t| !t.trim().is_empty())
            || self
                .category
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            || self.after.is_some()
            || self.before.is_some()
    }

    pub fn normalized_top_k(&self) -> usize {
        normalized_top_k(Some(self.limit.unwrap_or(self.top_k)))
    }

    pub fn normalized_candidates_per_channel(&self) -> usize {
        let requested = (self.candidates_per_channel != 0).then_some(self.candidates_per_channel);
        normalized_candidates_per_channel(requested, self.normalized_top_k())
    }

    /// Build SearchOptions from params, only differing by vec_available per DB.
    pub fn to_search_options(&self, vec_available: bool) -> SearchOptions {
        self.to_search_options_with_recall_config(vec_available, None)
    }

    /// Build SearchOptions with an optional per-call recall config override for
    /// read-only simulation/eval surfaces.
    pub fn to_search_options_with_recall_config(
        &self,
        vec_available: bool,
        recall_config: Option<RecallConfig>,
    ) -> SearchOptions {
        let weights = match &self.weights {
            Some(w) => HybridWeights {
                semantic: w.semantic,
                fts: w.fts,
                symbolic: w.symbolic,
                decay: w.decay,
                use_rrf: w.use_rrf,
            },
            None => HybridWeights::default(),
        };
        SearchOptions {
            top_k: self.normalized_top_k(),
            path_prefix: self.effective_path_prefix(),
            query_vec: self.query_vec.clone(),
            include_archived: self.include_archived,
            candidates_per_channel: self.normalized_candidates_per_channel(),
            mmr_threshold: self.mmr_threshold,
            graph_expand_hops: self.graph_expand_hops,
            graph_relation_filter: self.graph_relation_filter.clone(),
            vec_available,
            weights,
            // Keep search path read-only so multiple search requests can run concurrently.
            record_access: false,
            domain: self.domain.clone(),
            as_of: self.as_of.clone(),
            tags: self.tags.clone(),
            tag_match: self.tag_match.map(Into::into).unwrap_or_default(),
            category: self.category.clone(),
            after: self.after.clone(),
            before: self.before.clone(),
            include_superseded: self.include_superseded,
            include_test: self.include_test,
            recall_config,
            ..Default::default()
        }
    }

    /// Path prefix used for SQL filtering after merging `conversation_scope`
    /// (tachi#2124). Prefer the more specific compatible prefix; on conflict
    /// `conversation_scope` wins.
    pub fn effective_path_prefix(&self) -> Option<String> {
        merge_conversation_path_prefix(
            self.path_prefix.as_deref(),
            self.conversation_scope.as_deref(),
        )
    }

    /// Candidate window size when multi-evidence packing is enabled.
    pub fn multi_evidence_candidate_window(&self) -> usize {
        let top_k = self.normalized_top_k();
        if !self.multi_evidence_pack {
            return top_k;
        }
        // Inflate to min(top_k*3, 30), but never shrink below the requested top_k
        // (clamp(top_k, 30) panics when top_k > 30).
        if top_k >= 30 {
            top_k
        } else {
            top_k.saturating_mul(3).min(30)
        }
    }
}

/// Merge explicit path_prefix with conversation_scope for SQL / pack preference.
pub fn merge_conversation_path_prefix(
    path_prefix: Option<&str>,
    conversation_scope: Option<&str>,
) -> Option<String> {
    let prefix = path_prefix.map(str::trim).filter(|s| !s.is_empty());
    let scope = conversation_scope.map(str::trim).filter(|s| !s.is_empty());
    match (prefix, scope) {
        (None, None) => None,
        (Some(p), None) => Some(p.to_string()),
        (None, Some(s)) => Some(s.to_string()),
        (Some(p), Some(s)) => {
            let p_norm = p.trim_end_matches('/');
            let s_norm = s.trim_end_matches('/');
            if s_norm.starts_with(p_norm) || p_norm.starts_with(s_norm) {
                if s_norm.len() >= p_norm.len() {
                    Some(s.to_string())
                } else {
                    Some(p.to_string())
                }
            } else {
                // Conflict: conversation scope wins for thread-local packing.
                Some(s.to_string())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct FindSimilarMemoryParams {
    /// Query embedding vector (same dimension as stored embeddings)
    pub query_vec: Vec<f32>,

    /// Number of results to return (default: 5)
    #[serde(default = "default_find_similar_top_k")]
    pub top_k: usize,

    /// Optional path prefix filter
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Optional project name to search a specific project DB.
    #[serde(default)]
    pub project: Option<String>,

    /// Whether to include archived entries
    #[serde(default)]
    pub include_archived: bool,

    /// Include isolated SFT/training-seed memories in vector similarity results.
    /// Defaults to false; callers may also opt in with path_prefix="/sft".
    #[serde(default)]
    pub include_training: bool,

    /// Number of candidates pulled from vector channel (default: 20)
    #[serde(default = "default_candidates")]
    pub candidates_per_channel: usize,
}

impl FindSimilarMemoryParams {
    pub fn normalized_top_k(&self) -> usize {
        normalized_top_k(Some(self.top_k))
    }

    pub fn normalized_candidates_per_channel(&self) -> usize {
        let requested = (self.candidates_per_channel != 0).then_some(self.candidates_per_channel);
        normalized_candidates_per_channel(requested, self.normalized_top_k())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_params(top_k: usize, candidates_per_channel: usize) -> SearchMemoryParams {
        SearchMemoryParams {
            query: "probe".to_string(),
            query_vec: None,
            top_k,
            path_prefix: None,
            include_training: false,
            include_archived: false,
            candidates_per_channel,
            mmr_threshold: None,
            graph_expand_hops: 0,
            graph_relation_filter: None,
            weights: None,
            context_symbols: Vec::new(),
            agent_role: None,
            project: None,
            domain: None,
            file_context: None,
            error_context: None,
            enable_rerank: false,
            conversation_scope: None,
            auto_conversation_scope: true,
            multi_evidence_pack: true,
            as_of: None,
            include_superseded: false,
            include_test: false,
            tags: Vec::new(),
            tag_match: None,
            category: None,
            after: None,
            before: None,
            limit: None,
            offset: 0,
            include_metadata: false,
            format: None,
        }
    }

    #[test]
    fn search_memory_limits_are_capped_before_db_query() {
        let params = search_params(10_000, 50_000);
        let opts = params.to_search_options(false);

        assert_eq!(params.normalized_top_k(), MAX_SEARCH_TOP_K);
        assert_eq!(
            params.normalized_candidates_per_channel(),
            MAX_SEARCH_CANDIDATES_PER_CHANNEL
        );
        assert_eq!(opts.top_k, MAX_SEARCH_TOP_K);
        assert_eq!(
            opts.candidates_per_channel,
            MAX_SEARCH_CANDIDATES_PER_CHANNEL
        );
    }

    #[test]
    fn search_memory_limits_keep_candidates_at_least_top_k() {
        let params = search_params(75, 1);
        let opts = params.to_search_options(false);

        assert_eq!(opts.top_k, 75);
        assert_eq!(opts.candidates_per_channel, 75);
    }

    #[test]
    fn find_similar_limits_are_capped_before_db_query() {
        let params = FindSimilarMemoryParams {
            query_vec: vec![0.1, 0.2],
            top_k: 10_000,
            path_prefix: None,
            project: None,
            include_archived: false,
            include_training: false,
            candidates_per_channel: 50_000,
        };

        assert_eq!(params.normalized_top_k(), MAX_SEARCH_TOP_K);
        assert_eq!(
            params.normalized_candidates_per_channel(),
            MAX_SEARCH_CANDIDATES_PER_CHANNEL
        );
    }

    #[test]
    fn merge_conversation_path_prefix_prefers_specific_scope() {
        assert_eq!(
            merge_conversation_path_prefix(None, Some("/facts/locomo/conv-26")),
            Some("/facts/locomo/conv-26".into())
        );
        assert_eq!(
            merge_conversation_path_prefix(Some("/facts/locomo"), Some("/facts/locomo/conv-26")),
            Some("/facts/locomo/conv-26".into())
        );
        assert_eq!(
            merge_conversation_path_prefix(Some("/facts/other"), Some("/facts/locomo/conv-26")),
            Some("/facts/locomo/conv-26".into())
        );
    }

    #[test]
    fn multi_evidence_candidate_window_inflates_when_enabled() {
        let mut params = search_params(10, 20);
        assert_eq!(params.multi_evidence_candidate_window(), 30);
        params.multi_evidence_pack = false;
        assert_eq!(params.multi_evidence_candidate_window(), 10);
    }

    #[test]
    fn multi_evidence_candidate_window_does_not_shrink_large_top_k() {
        // Regression: `.clamp(top_k, 30)` panics when top_k > 30.
        let params = search_params(100, 20);
        assert_eq!(params.multi_evidence_candidate_window(), 100);
        let params30 = search_params(30, 20);
        assert_eq!(params30.multi_evidence_candidate_window(), 30);
        let params5 = search_params(5, 20);
        assert_eq!(params5.multi_evidence_candidate_window(), 15);
    }
}
