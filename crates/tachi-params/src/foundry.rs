use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;

fn default_top_k() -> usize {
    6
}

fn default_scope() -> String {
    "project".to_string()
}

fn default_true() -> bool {
    true
}

fn default_recall_candidate_multiplier() -> usize {
    3
}

fn default_capture_min_chars() -> usize {
    24
}

fn default_section_layer() -> String {
    "session".to_string()
}

fn default_section_kind() -> String {
    "context".to_string()
}

fn default_section_cache_boundary() -> String {
    "session".to_string()
}

fn default_compact_session_scope() -> String {
    "project".to_string()
}

fn default_compact_session_importance() -> f64 {
    0.6
}

fn default_true_wiki() -> bool {
    true
}

fn default_wiki_top_k() -> usize {
    3
}

// ─── Recall ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct RecallContextParams {
    /// User or agent query that should be used to recall prior context
    pub query: String,

    /// Number of final results to keep after filtering / reranking
    #[serde(default = "default_top_k")]
    pub top_k: usize,

    /// Candidate expansion multiplier before reranking (default: 3)
    #[serde(default = "default_recall_candidate_multiplier")]
    pub candidate_multiplier: usize,

    /// Optional path prefix filter
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Optional agent id used to auto-scope path_prefix when not explicitly provided
    #[serde(default)]
    pub agent_id: Option<String>,

    /// Topic names to exclude from the final context block
    #[serde(default)]
    pub exclude_topics: Vec<String>,

    /// Optional minimum score threshold after ranking
    #[serde(
        default,
        deserialize_with = "super::coerce::opt_f64_from_string_or_number"
    )]
    #[schemars(schema_with = "super::coerce::opt_number_from_string_or_number_schema")]
    pub min_score: Option<f64>,

    /// Optional agent role for sandbox filtering
    #[serde(default)]
    pub agent_role: Option<String>,

    /// Optional named project DB
    #[serde(default)]
    pub project: Option<String>,

    /// Include Wiki hits in `prepend_context` (default: true).
    #[serde(default = "default_true_wiki")]
    pub include_wiki: bool,

    /// Maximum wiki entries to include when include_wiki is true (default: 3)
    #[serde(default = "default_wiki_top_k")]
    pub wiki_top_k: usize,

    /// Named-only Wiki store; omitted federates bound and shared stores.
    #[serde(default)]
    pub wiki_project: Option<String>,
}

// ─── Capture ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct CaptureSessionParams {
    /// Conversation identifier
    pub conversation_id: String,

    /// Turn identifier
    pub turn_id: String,

    /// Canonical agent id for pathing / provenance
    pub agent_id: String,

    /// Messages in the session window
    pub messages: Vec<super::Message>,

    /// Optional base path for written memories
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Scope: "user" | "project" | "general"
    #[serde(default = "default_scope")]
    pub scope: String,

    /// Optional named project DB
    #[serde(default)]
    pub project: Option<String>,

    /// #1114: see `SaveMemoryParams::project_explicit` — same signal, same
    /// wire key. `session_identity::enforce_session_project` stamps this on
    /// every bound-session tool call generically, so `capture_session`'s
    /// write-affinity scrutiny can distinguish a caller-supplied `project=`
    /// from a transport-injected session-binding default the same way the
    /// S1 gate already does for `save_memory`.
    #[serde(default, rename = "__tachi_project_explicit")]
    #[schemars(skip)]
    pub project_explicit: bool,

    /// Minimum combined character count before capture runs
    #[serde(default = "default_capture_min_chars")]
    pub min_chars: usize,

    /// Force capture even when the window is short
    #[serde(default)]
    pub force: bool,
}

// ─── Compact ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CompactSessionMemoryParams {
    /// Canonical agent id for pathing / provenance
    pub agent_id: String,

    /// Conversation identifier
    pub conversation_id: String,

    /// Window id or rollup id for idempotency
    pub window_id: String,

    /// Compact text block to preserve as a durable session artifact
    #[serde(default)]
    pub compacted_text: String,

    /// Salient topics derived from compaction
    #[serde(default)]
    pub salient_topics: Vec<String>,

    /// Durable signals derived from compaction
    #[serde(default)]
    pub durable_signals: Vec<String>,

    /// Optional base path for persisted artifacts
    #[serde(default)]
    pub path_prefix: Option<String>,

    /// Optional named project DB
    #[serde(default)]
    pub project: Option<String>,

    /// #1114: see `CaptureSessionParams::project_explicit` — same signal,
    /// same wire key. `session_identity::enforce_session_project` stamps
    /// this on every bound-session tool call generically, so
    /// `compact_session_memory`'s `resolve_capture_target` call can
    /// distinguish a caller-supplied `project=` from a transport-injected
    /// session-binding default (a genuine caller decision must win over an
    /// agent's manifest DB pin; a transport default must not).
    #[serde(default, rename = "__tachi_project_explicit")]
    #[schemars(skip)]
    pub project_explicit: bool,

    /// Scope for persisted memories
    #[serde(default = "default_compact_session_scope")]
    pub scope: String,

    /// Default importance for persisted compact artifacts
    #[serde(default = "default_compact_session_importance")]
    pub importance: f64,

    /// If true, queue Foundry maintenance jobs after persistence
    #[serde(default = "default_true")]
    pub queue_maintenance: bool,
}

// ─── Section Build ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SectionBuildParams {
    /// Logical section layer: static | session | live | other
    #[serde(default = "default_section_layer")]
    pub layer: String,

    /// Section kind: memory_recall | compact_rollup | capability_bundle | profile | other
    #[serde(default = "default_section_kind")]
    pub kind: String,

    /// Optional human-readable section title
    #[serde(default)]
    pub title: Option<String>,

    /// Optional primary body content
    #[serde(default)]
    pub content: Option<String>,

    /// Optional bullet items to append below the body
    #[serde(default)]
    pub items: Vec<String>,

    /// Optional cache boundary marker for host runtimes
    #[serde(default = "default_section_cache_boundary")]
    pub cache_boundary: String,

    /// Optional source refs or ids associated with the section
    #[serde(default)]
    pub source_refs: Vec<String>,

    /// Optional maximum token budget for the rendered block
    #[serde(default)]
    pub target_tokens: Option<usize>,
}
