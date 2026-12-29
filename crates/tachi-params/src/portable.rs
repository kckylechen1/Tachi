//! Canonical portable memory MCP wire parameters, defaults, and bounds.
//!
//! Shared by `portable-server` (with `tachi-params`'s `admin` feature off) and
//! `tachi-params::memory::search` so the portable and full profiles stay on
//! one definition of search defaults, bounds, and clamping.

use memcore::{HybridWeights, PortableMemoryPatch};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Deserializer};

/// Save an ordinary note or one immutable typed record. Ordinary fields stay
/// optional until routing so mixed typed/note payloads can be refused.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct SaveParams {
    /// Full text content, required for an ordinary note.
    #[serde(default)]
    pub text: Option<String>,
    /// Immutable typed input. Requires trusted startup configuration.
    #[serde(default)]
    pub typed_record: Option<serde_json::Value>,
    /// Optional predecessor for an atomic typed supersession append.
    #[serde(default)]
    pub predecessor: Option<String>,
    /// Optional stable id; when omitted a UUID v4 is generated. Reusing an id updates in place.
    #[serde(default)]
    pub id: Option<String>,
    /// Short summary (<=100 chars).
    #[serde(default)]
    pub summary: Option<String>,
    /// Hierarchical path, e.g. "/trading/notes".
    #[serde(default)]
    pub path: Option<String>,
    /// Category: "fact" | "decision" | "experience" | "preference" | "entity" | "other".
    #[serde(default)]
    pub category: Option<String>,
    /// Optional store selector ("global" or "project"); omit for default target store.
    #[serde(default)]
    pub scope: Option<String>,
    /// Domain scoping key (e.g. "domain-pack"); None = unscoped.
    #[serde(default)]
    pub domain: Option<String>,
    /// Retention policy: "ephemeral" | "durable" | "permanent" | "pinned".
    #[serde(default)]
    pub retention_policy: Option<String>,
    /// 0.0-1.0 importance score.
    #[serde(default)]
    pub importance: Option<f64>,
    /// Keyword tags for recall/FTS.
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Entity names mentioned by the memory. Downstream adapters use this for
    /// durable retrieval anchors; portable keeps it domain-neutral.
    #[serde(default)]
    pub entities: Option<Vec<String>>,
    /// Arbitrary caller metadata, preserved verbatim in the kernel entry.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

impl SaveParams {
    pub fn require_typed_only(&self) -> Result<(), String> {
        if self.text.is_some()
            || self.id.is_some()
            || self.summary.is_some()
            || self.path.is_some()
            || self.category.is_some()
            || self.scope.is_some()
            || self.domain.is_some()
            || self.retention_policy.is_some()
            || self.importance.is_some()
            || self.keywords.is_some()
            || self.entities.is_some()
            || self.metadata.is_some()
        {
            return Err("typed_record cannot be mixed with ordinary note fields or scope; typed writes use the configured global store".to_string());
        }
        Ok(())
    }
}

/// Default `top_k` when the caller omits it, matching `SearchOptions::default()`.
pub const DEFAULT_SEARCH_TOP_K: usize = 6;

/// Upper bound on `top_k` across the portable and full search surfaces.
pub const MAX_SEARCH_TOP_K: usize = 100;

/// Default and upper bound for candidate pool size per channel. Keep the
/// candidate pool bounded, but never below the requested result count: the
/// latter would silently make a valid `top_k` unattainable.
pub const DEFAULT_SEARCH_CANDIDATES_PER_CHANNEL: usize = 20;
pub const MAX_SEARCH_CANDIDATES_PER_CHANNEL: usize = 500;

/// Default MMR diversity threshold when omitted.
pub const DEFAULT_MMR_THRESHOLD: Option<f64> = Some(0.85);

/// Default graph expansion hop count when omitted.
pub const DEFAULT_GRAPH_EXPAND_HOPS: u32 = 1;

/// Clamp a caller-supplied `top_k` into `[1, MAX_SEARCH_TOP_K]`, defaulting to
/// `DEFAULT_SEARCH_TOP_K` when absent. An unbounded `top_k` would let a caller
/// force `hybrid_search` to rank/return an unbounded result set — a cheap DoS
/// lever over a store containing arbitrarily many rows.
pub fn normalized_top_k(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_SEARCH_TOP_K)
        .clamp(1, MAX_SEARCH_TOP_K)
}

pub fn normalized_candidates_per_channel(requested: Option<usize>, top_k: usize) -> usize {
    requested
        .unwrap_or(DEFAULT_SEARCH_CANDIDATES_PER_CHANNEL)
        .max(top_k)
        .min(MAX_SEARCH_CANDIDATES_PER_CHANNEL)
}

fn default_mmr_threshold() -> Option<f64> {
    DEFAULT_MMR_THRESHOLD
}

fn default_graph_expand_hops() -> Option<u32> {
    Some(DEFAULT_GRAPH_EXPAND_HOPS)
}

/// Params for the `search` tool.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Optional store selector ("global" or "project"); omit to search all attached stores.
    #[serde(default)]
    pub scope: Option<String>,
    /// Query string (hybrid text + FTS + optional vector).
    pub query: String,
    /// Max results to return. Defaults to 6, clamped to at most 100.
    #[serde(default)]
    pub top_k: Option<usize>,
    /// Optional path-prefix filter, e.g. "/trading".
    #[serde(default)]
    pub path: Option<String>,
    /// Quant/full-Tachi spelling for `path`; takes precedence when both are
    /// supplied so a caller can migrate without rewriting its request shape.
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub domains: Option<Vec<String>>,
    #[serde(default)]
    pub include_archived: bool,
    /// Include explicitly marked synthetic/test-fixture memories in recall.
    #[serde(default)]
    pub include_test: bool,
    #[serde(default)]
    pub candidates_per_channel: Option<usize>,
    /// MMR diversity threshold. Omission keeps Quant's 0.85 default; explicit
    /// null disables MMR, matching the downstream wire contract.
    #[serde(default = "default_mmr_threshold")]
    pub mmr_threshold: Option<f64>,
    /// Graph expansion defaults to one hop in the Quant/full-Tachi contract.
    #[serde(default = "default_graph_expand_hops")]
    pub graph_expand_hops: Option<u32>,
    #[serde(default)]
    pub graph_relation_filter: Option<String>,
    #[serde(default)]
    pub weights: Option<HybridWeightsParams>,
    #[serde(default)]
    pub context_symbols: Vec<String>,
    #[serde(default)]
    pub query_vec: Option<Vec<f32>>,
    #[serde(default)]
    pub as_of: Option<String>,
}

/// Sparse caller override for the kernel's hybrid scorer. Omitted fields keep
/// the portable kernel defaults rather than becoming accidental zero weights.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct HybridWeightsParams {
    #[serde(default)]
    pub semantic: Option<f64>,
    #[serde(default)]
    pub fts: Option<f64>,
    #[serde(default)]
    pub symbolic: Option<f64>,
    #[serde(default)]
    pub decay: Option<f64>,
    #[serde(default)]
    pub use_rrf: Option<bool>,
}

impl HybridWeightsParams {
    pub fn apply_to(self, mut weights: HybridWeights) -> HybridWeights {
        if let Some(value) = self.semantic {
            weights.semantic = value;
        }
        if let Some(value) = self.fts {
            weights.fts = value;
        }
        if let Some(value) = self.symbolic {
            weights.symbolic = value;
        }
        if let Some(value) = self.decay {
            weights.decay = value;
        }
        if let Some(value) = self.use_rrf {
            weights.use_rrf = value;
        }
        weights
    }
}

impl SearchParams {
    pub fn resolved_path_prefix(&self) -> Option<String> {
        self.path_prefix.clone().or_else(|| self.path.clone())
    }

    pub fn query_with_context_symbols(&self) -> String {
        let symbols = self
            .context_symbols
            .iter()
            .map(|symbol| symbol.trim())
            .filter(|symbol| !symbol.is_empty())
            .collect::<Vec<_>>();
        if symbols.is_empty() {
            self.query.clone()
        } else {
            format!("{} {}", self.query, symbols.join(" "))
        }
    }
}

/// Params for the `get` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetParams {
    /// Entry id to fetch.
    pub id: String,
    /// Optional store selector ("global" or "project"); omit to search global then attached stores.
    #[serde(default)]
    pub scope: Option<String>,
    /// Read the configured global typed-record table instead of ordinary notes.
    #[serde(default)]
    pub typed: bool,
}

/// Params for the `status` tool (no arguments).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct StatusParams {}

/// Params for the downstream `hapi_memory` / `tachi_memory` aliases.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct MemoryActionParams {
    pub action: String,
    #[serde(default)]
    pub expected_revision: Option<i64>,
    #[serde(default)]
    pub typed_record: Option<serde_json::Value>,
    #[serde(default)]
    pub predecessor: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub domains: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_option")]
    pub retention_policy: Option<Option<String>>,
    #[serde(default)]
    pub importance: Option<f64>,
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    #[serde(default)]
    pub entities: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub top_k: Option<usize>,
    #[serde(default)]
    pub path_prefix: Option<String>,
    #[serde(default)]
    pub include_archived: Option<bool>,
    #[serde(default)]
    pub include_test: Option<bool>,
    #[serde(default)]
    pub candidates_per_channel: Option<usize>,
    #[serde(default, deserialize_with = "present_option")]
    pub mmr_threshold: Option<Option<f64>>,
    #[serde(default, deserialize_with = "present_option")]
    pub graph_expand_hops: Option<Option<u32>>,
    #[serde(default)]
    pub graph_relation_filter: Option<String>,
    #[serde(default)]
    pub weights: Option<HybridWeightsParams>,
    #[serde(default)]
    pub context_symbols: Option<Vec<String>>,
    #[serde(default)]
    pub query_vec: Option<Vec<f32>>,
    #[serde(default)]
    pub as_of: Option<String>,
}

/// Preserve an omitted field separately from an explicit null. Alias search
/// defaults are applied only after routing, so typed saves can reject even
/// explicitly supplied ordinary defaults without changing search semantics.
fn present_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone)]
pub struct UpdateParams {
    pub id: String,
    pub expected_revision: i64,
    pub scope: Option<String>,
    pub domain: Option<String>,
    pub domains: Option<Vec<String>>,
    pub patch: PortableMemoryPatch,
}

impl MemoryActionParams {
    pub fn update_params(self) -> Result<UpdateParams, String> {
        if self.typed_record.is_some() || self.predecessor.is_some() {
            return Err("typed_record and predecessor are available only with action=save".into());
        }
        let id = self
            .id
            .filter(|id| !id.is_empty() && id.trim() == id)
            .ok_or("update requires id without leading or trailing whitespace")?;
        let expected_revision = self
            .expected_revision
            .filter(|rev| *rev >= 1)
            .ok_or("update requires expected_revision >= 1")?;
        let patch = PortableMemoryPatch {
            text: self.text,
            summary: self.summary,
            path: self.path,
            category: self.category,
            importance: self.importance,
            keywords: self.keywords,
            entities: self.entities,
            retention_policy: self.retention_policy,
            metadata: self.metadata,
        };
        if patch.is_empty() {
            return Err("update requires at least one patch field".into());
        }
        Ok(UpdateParams {
            id,
            expected_revision,
            scope: self.scope,
            domain: self.domain,
            domains: self.domains,
            patch,
        })
    }

    pub fn save_params(self) -> Result<SaveParams, String> {
        if self.expected_revision.is_some() {
            return Err("expected_revision requires action=update".into());
        }
        if self.typed_record.is_some()
            && (self.domains.is_some()
                || self.query.is_some()
                || self.top_k.is_some()
                || self.path_prefix.is_some()
                || self.include_archived.is_some()
                || self.include_test.is_some()
                || self.candidates_per_channel.is_some()
                || self.mmr_threshold.is_some()
                || self.graph_expand_hops.is_some()
                || self.graph_relation_filter.is_some()
                || self.weights.is_some()
                || self.context_symbols.is_some()
                || self.query_vec.is_some()
                || self.as_of.is_some())
        {
            return Err("typed_record cannot be mixed with search fields".to_string());
        }
        let text = if self.typed_record.is_some() {
            self.text
        } else {
            Some(
                self.text
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| "hapi_memory action=save requires text".to_string())?,
            )
        };
        Ok(SaveParams {
            text,
            typed_record: self.typed_record,
            predecessor: self.predecessor,
            id: self.id,
            summary: self.summary,
            path: self.path,
            category: self.category,
            scope: self.scope,
            domain: self.domain,
            retention_policy: self.retention_policy.flatten(),
            importance: self.importance,
            keywords: self.keywords,
            entities: self.entities,
            metadata: self.metadata,
        })
    }

    pub fn search_params(self) -> Result<SearchParams, String> {
        let query = self
            .query
            .filter(|query| !query.trim().is_empty())
            .ok_or_else(|| "hapi_memory action=search requires query".to_string())?;
        Ok(SearchParams {
            scope: self.scope,
            query,
            top_k: self.top_k,
            path: self.path,
            path_prefix: self.path_prefix,
            domain: self.domain,
            domains: self.domains,
            include_archived: self.include_archived.unwrap_or(false),
            include_test: self.include_test.unwrap_or(false),
            candidates_per_channel: self.candidates_per_channel,
            mmr_threshold: self.mmr_threshold.unwrap_or_else(default_mmr_threshold),
            graph_expand_hops: self
                .graph_expand_hops
                .unwrap_or_else(default_graph_expand_hops),
            graph_relation_filter: self.graph_relation_filter,
            weights: self.weights,
            context_symbols: self.context_symbols.unwrap_or_default(),
            query_vec: self.query_vec,
            as_of: self.as_of,
        })
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LifecycleParams {
    pub id: String,
    pub scope: Option<String>,
    pub domain: Option<String>,
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EmbeddingParams {
    pub scope: Option<String>,
    pub domain: Option<String>,
    pub domains: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BackfillParams {
    #[serde(flatten)]
    pub selection: EmbeddingParams,
    pub dry_run: Option<bool>,
    #[serde(default)]
    pub reembed_mismatched: Option<bool>,
}
