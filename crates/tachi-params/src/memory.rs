#[cfg(feature = "admin")]
use jiff::Timestamp;
#[cfg(feature = "admin")]
use memcore::MemoryEntry;
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;

mod ingest;
mod search;
mod wiki;
pub use ingest::{ExtractFactsParams, IngestEventParams, IngestSourceParams, Message};
pub use search::{
    FindSimilarMemoryParams, HybridWeightsParam, SearchMemoryParams, TagMatchMode,
    MAX_SEARCH_CANDIDATES_PER_CHANNEL, MAX_SEARCH_TOP_K,
};
pub use wiki::{
    StoreRef, TachiWikiIngestParams, WikiBrowseParams, WikiLintParams, WikiReadPlan,
    WikiSearchParams, WikiWriteParams, LOGICAL_SHARED_WIKI_PROJECT,
};

fn default_path() -> String {
    "/".to_string()
}

fn default_importance() -> f64 {
    0.7
}

fn default_category() -> String {
    "fact".to_string()
}

fn default_scope() -> String {
    "project".to_string()
}

fn default_auto_link() -> bool {
    true
}

fn default_limit() -> usize {
    100
}

fn default_true() -> bool {
    true
}

fn default_sync_limit() -> usize {
    100
}

// ─── Save / Update ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct SaveMemoryParams {
    /// Full text content of the memory
    pub text: String,

    /// Short summary (≤100 chars)
    #[serde(default)]
    pub summary: String,

    /// Hierarchical path, e.g. "/openclaw/agent-main"
    #[serde(default = "default_path")]
    pub path: String,

    /// 0.0–1.0 importance score
    #[serde(default = "default_importance")]
    pub importance: f64,

    /// Category: "fact" | "decision" | "experience" | "preference" | "entity" | "other"
    #[serde(default = "default_category")]
    pub category: String,

    /// Topic / subject area
    #[serde(default)]
    pub topic: String,

    /// Tags for recall/FTS (wire alias: `indexed_tags`)
    #[serde(default, alias = "indexed_tags")]
    pub keywords: Vec<String>,

    /// Legacy OpenClaw wire field. Accepted for old clients; new writes fold it into `entities`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persons: Vec<String>,

    /// Entity names mentioned
    #[serde(default)]
    pub entities: Vec<String>,

    /// Legacy OpenClaw wire field. Accepted for old clients; new writes preserve it in metadata.
    #[serde(default)]
    pub location: String,

    /// Scope: "user" | "project" | "general"
    #[serde(default = "default_scope")]
    pub scope: String,

    /// Optional embedding vector (if provided, skip embedding generation)
    #[serde(default)]
    pub vector: Option<Vec<f32>>,

    /// Optional entry ID (for updates)
    #[serde(default)]
    pub id: Option<String>,

    /// Bypass noise filter and force-save text
    #[serde(default)]
    pub force: bool,

    /// Auto-link: create graph edges to memories sharing the same entities (default: true)
    #[serde(default = "default_auto_link")]
    pub auto_link: bool,

    /// Optional project name to target a specific project DB (e.g. "hapi", "sigil").
    /// If omitted, uses the default project DB configured at startup.
    #[serde(default)]
    pub project: Option<String>,

    /// #1041 F2: internal-only signal — true when `project` reflects the
    /// CALLER's own explicit placement decision, never set by an outside
    /// client directly. `session_identity::enforce_session_project` stamps
    /// this on the raw request JSON (wire key
    /// `__tachi_project_explicit`) BEFORE deserialization, distinguishing a
    /// caller-supplied `project=` from a transport-injected session-binding
    /// default. The #1041 S1 write-affinity gate only treats `project` as
    /// an override signal when this is `true` — see `write_affinity.rs`'s
    /// module doc. Hidden from the published tool schema
    /// (`#[schemars(skip)]`); callers that construct `SaveMemoryParams`
    /// programmatically (not from raw client JSON) should set this to
    /// `project.is_some()` to preserve pre-#1041-F2 behavior exactly.
    #[serde(default, rename = "__tachi_project_explicit")]
    #[schemars(skip)]
    pub project_explicit: bool,

    /// Retention policy: "ephemeral" | "durable" | "permanent" | "pinned".
    /// NULL/omitted = durable (default).
    #[serde(default)]
    pub retention_policy: Option<String>,

    /// Domain this memory belongs to (e.g. "code-review", "sigil").
    /// Legacy wire alias: `domain_key`.
    #[serde(default, alias = "domain_key")]
    pub domain: Option<String>,

    /// Optional timestamp override.
    #[serde(default)]
    pub timestamp: Option<String>,

    /// When this memory became true/effective. Defaults to timestamp.
    #[serde(default)]
    pub valid_from: Option<String>,

    /// When this memory stopped being true/effective. None = still valid.
    #[serde(default)]
    pub valid_until: Option<String>,

    /// Arbitrary metadata payload merged before provenance injection.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,

    /// Also append a typed continuity ledger event for this save.
    /// Default is false so ordinary memory writes do not unexpectedly become
    /// pattern/outcome projections.
    #[serde(default)]
    pub emit_continuity: bool,

    /// Prior memory ids this save supersedes/invalidates (tachi#2126).
    /// After the new row commits, each listed id gets `superseded_by=<new id>`
    /// and `valid_until` closed (COALESCE) via the checked immutable claim —
    /// default search hides them; `get(id)` and `include_superseded` still
    /// surface history. Empty = no explicit supersession.
    #[serde(default)]
    pub supersedes: Vec<String>,
}

// ─── Remember shortcut ──────────────────────────────────────────────────────

/// Low-friction write surface for IDE / human use. Infers `path`, `category`,
/// and `importance` so callers only need to supply text. Internally delegates
/// to `handle_save_memory`, so the capture gate, noise filter, provenance, and
/// enrichment pipeline all run identically to a `save_memory` call.
#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct RememberParams {
    /// Full text content to remember.
    pub text: String,

    /// Optional short summary (≤100 chars). If omitted, the enrichment pipeline
    /// will generate one asynchronously.
    #[serde(default)]
    pub summary: String,

    /// Optional tags (forwarded as `keywords` to save_memory).
    #[serde(default)]
    pub tags: Vec<String>,

    /// Optional explicit topic / subject area.
    #[serde(default)]
    pub topic: String,

    /// Importance score 0.0–1.0. Defaults to 0.6 (slightly below save_memory's
    /// 0.7) since `remember` is intended for casual notes.
    #[serde(
        default,
        deserialize_with = "super::coerce::opt_f64_from_string_or_number"
    )]
    #[schemars(schema_with = "super::coerce::opt_number_from_string_or_number_schema")]
    pub importance: Option<f64>,

    /// Scope: "user" | "project" | "general". Defaults to "project".
    #[serde(default)]
    pub scope: Option<String>,

    /// Optional named project DB target.
    #[serde(default)]
    pub project: Option<String>,

    /// #1041 F2: see `SaveMemoryParams::project_explicit` — same signal,
    /// same wire key, threaded through `handle_remember`'s internal
    /// `SaveMemoryParams` construction.
    #[serde(default, rename = "__tachi_project_explicit")]
    #[schemars(skip)]
    pub project_explicit: bool,

    /// Optional path override. If omitted, defaults to `/notes/{YYYY-MM-DD}`.
    #[serde(default)]
    pub path: Option<String>,

    /// Optional category override. Defaults to "fact".
    #[serde(default)]
    pub category: Option<String>,

    /// Optional domain (e.g. "domain-pack", "code-review").
    #[serde(default)]
    pub domain: Option<String>,

    /// Optional retention policy.
    #[serde(default)]
    pub retention_policy: Option<String>,

    /// When this memory became true/effective. Defaults to timestamp.
    #[serde(default)]
    pub valid_from: Option<String>,

    /// When this memory stopped being true/effective. None = still valid.
    #[serde(default)]
    pub valid_until: Option<String>,

    /// Bypass noise filter (forwarded to save_memory). Defaults to false.
    #[serde(default)]
    pub force: bool,

    /// Prior memory ids this remember supersedes/invalidates (tachi#2126).
    /// Forwarded to save_memory; see SaveMemoryParams::supersedes.
    #[serde(default)]
    pub supersedes: Vec<String>,

    /// Optional verified evidence references (`owner/repo#N`, URL, path, or `tachi-history://v1/...`).
    #[serde(default)]
    pub references: Vec<String>,
}

// ─── Get / List / Delete / Archive ──────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct GetMemoryParams {
    /// Memory entry ID
    pub id: String,

    /// Whether to include archived entries
    #[serde(default)]
    pub include_archived: bool,

    /// Optional project name to search a specific project DB (e.g. "hapi", "sigil").
    /// If omitted, searches the default project DB configured at startup.
    #[serde(default)]
    pub project: Option<String>,

    /// Point-in-time validity filter (ISO 8601). When set and the row is outside
    /// its `valid_from`/`valid_until` window, get returns a clear miss with
    /// `reason=outside_validity_window` (tachi#2125). Without `as_of`, get remains
    /// an id fetch (history preserved).
    #[serde(default)]
    pub as_of: Option<String>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, JsonSchema)]
pub struct ListMemoriesParams {
    /// Path prefix to filter
    #[serde(default = "default_path")]
    pub path_prefix: String,

    /// Maximum number of entries to return
    #[serde(default = "default_limit")]
    pub limit: usize,

    /// Zero-based pagination offset
    #[serde(default)]
    pub offset: usize,

    /// Whether to include archived entries
    #[serde(default)]
    pub include_archived: bool,

    /// Optional project name to list a specific project DB.
    #[serde(default)]
    pub project: Option<String>,

    /// Optional category filter (case-insensitive exact match).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,

    /// Optional tag filter matched against stored keywords (alias: keywords, indexed_tags).
    #[serde(default, alias = "keywords", alias = "indexed_tags")]
    pub tags: Vec<String>,

    /// Tag matching mode when `tags` is non-empty: "any" (default) or "all".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_match: Option<TagMatchMode>,

    /// Inclusive lower bound on memory timestamp (ISO-8601 date or timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,

    /// Inclusive upper bound on memory timestamp (ISO-8601 date or timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,

    /// Optional agent role for sandbox filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_role: Option<String>,

    /// Optional domain filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

impl Default for ListMemoriesParams {
    fn default() -> Self {
        Self {
            path_prefix: default_path(),
            limit: default_limit(),
            offset: 0,
            include_archived: false,
            project: None,
            category: None,
            tags: Vec::new(),
            tag_match: None,
            after: None,
            before: None,
            agent_role: None,
            domain: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ArchiveMemoryParams {
    /// Memory entry ID to archive
    pub id: String,

    /// Optional project name to archive in a specific project DB.
    #[serde(default)]
    pub project: Option<String>,
}

// ─── Sync ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SyncMemoriesParams {
    /// Unique agent identifier for tracking known state
    pub agent_id: String,
    /// Optional path prefix to scope the sync (e.g. "/project")
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Maximum entries to return (default: 100)
    #[serde(default = "default_sync_limit")]
    pub limit: usize,
}

pub const MIN_FACT_CHAR_COUNT: usize = 30;

/// Build a MemoryEntry from a JSON fact value (shared by extract_facts and ingest_event).
///
/// Lossy wrapper around [`fact_to_entry_with_reason`]: returns `None` when the
/// capture gate rejects the fact. Callers that need to surface *why* a fact was
/// dropped (e.g. `extract_facts`, so `facts_extracted` vs `facts_saved` gaps are
/// explainable) should call [`fact_to_entry_with_reason`] instead.
#[cfg(feature = "admin")]
pub fn fact_to_entry(
    fact: &serde_json::Value,
    source: &str,
    metadata: serde_json::Value,
) -> Option<MemoryEntry> {
    fact_to_entry_with_reason(fact, source, metadata).ok()
}

/// Stable capture-gate rejection reasons surfaced to callers. Kept as `&'static
/// str` so they can be embedded directly in JSON responses.
pub const FACT_DROP_EMPTY: &str = "empty_text";
pub const FACT_DROP_TOO_SHORT: &str = "too_short";
pub const FACT_DROP_NOISE: &str = "noise";

/// Build a MemoryEntry from a JSON fact value, or return the capture-gate
/// rejection reason. This is the single source of truth for the gate; keep
/// `fact_to_entry`'s behavior identical by routing it through here.
#[cfg(feature = "admin")]
pub fn fact_to_entry_with_reason(
    fact: &serde_json::Value,
    source: &str,
    metadata: serde_json::Value,
) -> Result<MemoryEntry, &'static str> {
    let mut entry = fact_to_entry_candidate_with_reason(fact, source, metadata)?;
    entry.id = uuid::Uuid::new_v4().to_string();
    Ok(entry)
}

/// Build the accepted fact shape without assigning an identity.
///
/// Canonical insert-once callers use this seam so the capture gate and field
/// defaults remain shared with legacy callers while identity is assigned only
/// after persisted-value normalization. Callers that want the historical
/// random identity should continue using [`fact_to_entry_with_reason`].
#[cfg(feature = "admin")]
pub fn fact_to_entry_candidate_with_reason(
    fact: &serde_json::Value,
    source: &str,
    metadata: serde_json::Value,
) -> Result<MemoryEntry, &'static str> {
    fn string_list(value: &serde_json::Value) -> Vec<String> {
        value
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::trim))
                    .filter(|item| !item.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    let text = fact["text"].as_str().unwrap_or("").to_string();
    if text.is_empty() {
        return Err(FACT_DROP_EMPTY);
    }
    let force = metadata
        .get("force")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !force {
        let char_count = text.chars().count();
        if char_count < MIN_FACT_CHAR_COUNT {
            tracing::warn!(
                "[capture_gate] Fact rejected: text too short ({} < {} chars). Text: {:?}",
                char_count,
                MIN_FACT_CHAR_COUNT,
                text
            );
            return Err(FACT_DROP_TOO_SHORT);
        }
        if memcore::is_noise_text(&text) {
            tracing::warn!(
                "[capture_gate] Fact rejected: noise assessment failed. Text: {:?}",
                text
            );
            return Err(FACT_DROP_NOISE);
        }
    }
    let topic = fact["topic"].as_str().unwrap_or("").to_string();
    let importance = fact["importance"].as_f64().unwrap_or(0.7).clamp(0.0, 1.0);
    let keywords = string_list(&fact["keywords"]);
    let mut entities = string_list(&fact["entities"]);
    memcore::types::fold_person_names_into_entities(&mut entities, string_list(&fact["persons"]));
    let scope_raw = fact["scope"].as_str().unwrap_or("general");
    let scope = match scope_raw {
        "user" | "project" | "general" => scope_raw.to_string(),
        _ => "general".to_string(),
    };
    let summary = text.chars().take(100).collect::<String>();
    Ok(MemoryEntry {
        id: String::new(),
        path: format!("/{}/{}", scope, topic.replace(' ', "_")),
        summary,
        text,
        importance,
        timestamp: crate::time_compat::rfc3339_compat(Timestamp::now()),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".to_string(),
        topic,
        keywords,
        persons: Vec::new(),
        entities,
        location: String::new(),
        source: source.to_string(),
        scope,
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata,
        vector: None,
        retention_policy: None,
        domain: None,
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    })
}
