// search.rs — Hybrid search orchestration
//
// Runs Vec + FTS + Symbolic channels, merges scores in Rust, returns top K.
// Optional graph expansion augments results with memory-graph neighbors.
// This is the hottest path: all computation stays in Rust, zero JS/Python overhead.

use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{
    db::record_access_with_updates,
    error::MemoryError,
    namespace::Surface,
    recall_config::RecallConfig,
    scorer::{DecayPolicy, HybridWeights, PrecisionMatcher, DEFAULT_DECAY_POLICY},
    types::SearchResult,
};

mod candidates;
mod expansion;
mod filtering;
mod graph_expansion;
mod ranking;
mod rerank_blend;

#[cfg(test)]
use self::expansion::search_fts_with_expansion_config;
pub(crate) use self::expansion::token_expansion_variants;
#[cfg(feature = "admin")]
use self::filtering::env_truthy;
#[cfg(test)]
use self::filtering::{is_search_noise_entry, quality_multiplier, valid_at};
pub use rerank_blend::{
    apply_blend_relevance, merge_rerank_order_with_hybrid_floor, HYBRID_HEAD_FRACTION,
};

/// Content-free evidence that one observed row entered each normal candidate leg.
///
/// This reports membership only. It deliberately excludes query text, memory
/// content, vectors, and channel scores so offline coverage can explain a miss
/// without widening the production search result schema. The additive typo
/// fallback is deliberately excluded so a RED fixture can prove that recovery
/// was absent from vector, FTS, symbolic, and exact-ID retrieval first.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct CandidateLegEvidence {
    pub vector: bool,
    pub fts: bool,
    pub symbolic: bool,
    pub exact_id: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DomainFilter {
    #[default]
    AllAuthorized,
    One(String),
    AnyOf(Vec<String>),
}
impl DomainFilter {
    pub fn validate(&self) -> Result<(), MemoryError> {
        if self
            .names()
            .is_some_and(|v| v.is_empty() || v.iter().any(|s| s.trim().is_empty()))
        {
            return Err(MemoryError::InvalidArg(
                "domains must contain nonempty names".into(),
            ));
        }
        Ok(())
    }
    pub fn normalized(mut self) -> Result<Self, MemoryError> {
        self.validate()?;
        if let Self::AnyOf(names) = &mut self {
            let mut seen = HashSet::new();
            names.retain(|n| seen.insert(n.clone()));
            if names.len() == 1 {
                return Ok(Self::One(names.remove(0)));
            }
        }
        Ok(self)
    }
    pub fn allows(&self, domain: Option<&str>) -> bool {
        self.names()
            .is_none_or(|names| names.iter().any(|n| Some(n.as_str()) == domain))
    }
    pub(crate) fn names(&self) -> Option<&[String]> {
        match self {
            Self::AllAuthorized => None,
            Self::One(n) => Some(std::slice::from_ref(n)),
            Self::AnyOf(ns) => Some(ns),
        }
    }
}

// A bound JSON array keeps statement text stable across different set sizes.
pub(crate) fn domain_json(names: &[String]) -> String {
    serde_json::to_string(names).expect("string array")
}
impl SearchOptions {
    fn domain_names(&self) -> Option<&[String]> {
        self.domains
            .as_ref()
            .and_then(DomainFilter::names)
            .or_else(|| self.domain.as_ref().map(std::slice::from_ref))
    }
    fn allows_domain(&self, domain: Option<&str>) -> bool {
        self.domains
            .as_ref()
            .is_none_or(|filter| filter.allows(domain))
            && self
                .domain
                .as_ref()
                .is_none_or(|name| Some(name.as_str()) == domain)
    }

    pub fn has_structured_filters(&self) -> bool {
        self.tags.iter().any(|t| !t.trim().is_empty())
            || self
                .category
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            || self.after.is_some()
            || self.before.is_some()
    }

    pub(crate) fn matches_structured_filters(&self, entry: &crate::types::MemoryEntry) -> bool {
        if !crate::db::matches_category_filter(&entry.category, self.category.as_deref()) {
            return false;
        }
        if !crate::db::matches_tag_filter(&entry.keywords, &self.tags, self.tag_match) {
            return false;
        }
        if self.after.is_some() || self.before.is_some() {
            let after_utc = self
                .after
                .as_deref()
                .and_then(|v| crate::db::parse_iso_bound(v, false).ok());
            let before_utc = self
                .before
                .as_deref()
                .and_then(|v| crate::db::parse_iso_bound(v, true).ok());
            if !crate::db::matches_date_range(
                &entry.timestamp,
                after_utc.as_deref(),
                before_utc.as_deref(),
            ) {
                return false;
            }
        }
        true
    }
}

/// Options for a hybrid search query.
pub struct SearchOptions {
    /// Number of candidates to pull from each channel before merging.
    pub candidates_per_channel: usize,
    /// Final top-K to return after scoring.
    pub top_k: usize,
    /// Scoring weights.
    pub weights: HybridWeights,
    /// Optionally restrict results to a path prefix (e.g. "/openclaw")
    pub path_prefix: Option<String>,
    /// Optionally restrict results to a specific domain (e.g. "domain-pack")
    pub domain: Option<String>,
    /// Mutually exclusive with the legacy single-domain selector.
    pub domains: Option<DomainFilter>,
    /// Optionally scope results to a retrieval surface (Memory vs. Docs; see
    /// [`crate::namespace::Surface`]). `None` (the default) applies no
    /// surface predicate at all -- today's fused ranking pool, unchanged.
    /// This is memcore ranking rework Phase 2 PIECE 1: the foundation only,
    /// ranking itself stays fused until a later piece opts in.
    pub surface: Option<Surface>,
    /// Whether this search is reading the Wiki corpus database.
    ///
    /// tachi#1569: the internal-row gate in the three retrieval legs is a fact
    /// about the *store*, not about the request. Set by
    /// [`crate::MemoryStore::search`] / `search_with_receipt` from
    /// [`crate::MemoryStore::is_wiki_corpus_store`] — the one layer where both
    /// the store and the options are in scope. Bare-connection callers
    /// (`hybrid_search` on a raw `&Connection`) must set it themselves or
    /// state, by leaving it `false`, that they are not reading the Wiki store.
    ///
    /// Default `false` reproduces the pre-#1569 query text byte for byte: the
    /// gate then fires on `path_prefix` alone, exactly as before.
    pub wiki_corpus_store: bool,
    /// tachi#1561 residual: when `true`, suppresses the Wiki-lifecycle
    /// backstop ([`crate::namespace::is_non_default_retrievable_wiki_row`],
    /// applied at the same call sites as [`Self::wiki_corpus_store`]'s
    /// namespace-noise backstop) that otherwise drops a `/wiki` row whose
    /// derived lifecycle is not default-retrievable (drafts, superseded,
    /// etc.).
    ///
    /// Set by the Wiki search leg (`tachi-server`'s
    /// `search_wiki_store_candidates`), which already applies its own
    /// `requested_lifecycle`-scoped gate downstream
    /// (`wiki_entry_matches_lifecycle_scope`) — including the explicit
    /// `lifecycle=pending_review` / `lifecycle=all` escape hatches canon doc
    /// §7 requires for browsing drafts. Without this bypass, the backstop
    /// would drop a non-Active row before that downstream gate ever saw it,
    /// making the explicit-scope escape hatch unreachable. Default `false`:
    /// every ordinary caller (`search_memory`, `list_memories`,
    /// `tachi_search`'s Memory leg) gets the new default-retrievable-only
    /// behavior; the Wiki leg is the sole intended `true` caller.
    ///
    /// Invariant (tachi#1561 review round): `true` ONLY for a caller that
    /// re-filters on `WikiLifecycleV1` downstream of this options struct — a
    /// new `true` caller that does not is a lifecycle-gate bypass bug, not a
    /// valid use of this escape hatch.
    pub bypass_wiki_lifecycle_gate: bool,
    /// Pre-computed query embedding; if None, skip vector channel.
    pub query_vec: Option<Vec<f32>>,
    /// Whether the sqlite-vec extension is available for vector search.
    pub vec_available: bool,
    /// Whether to bump `access_count` after retrieval (disable in bulk/bench mode).
    ///
    /// tachi#1459: this switch is the *inner* narrowing of what those counters
    /// observe. They already observe the search path only — reads through
    /// path-listing routes do not increment them — and setting this false
    /// removes a search from that view too. Internal searches do set it false
    /// (similarity lookup, auto-link, contradiction scan, auto-ingest,
    /// capture), which is intended, but it means `access_count` is not even a
    /// complete count of searches that returned the row.
    pub record_access: bool,
    /// Whether to include archived entries in query results.
    pub include_archived: bool,
    /// Explicit fixture reads. Does not bypass other eligibility or access rules.
    pub include_test: bool,
    /// Whether to include entries superseded by a newer memory.
    pub include_superseded: bool,
    /// MMR diversity threshold: cosine similarity > threshold → defer to end.
    /// Set to None to disable MMR. Default: Some(0.85).
    pub mmr_threshold: Option<f64>,
    /// Graph expand hops: 0 = disabled, 1-2 = expand through memory_edges after ranking.
    /// Expanded entries are appended after the ranked results (lower priority).
    pub graph_expand_hops: u32,
    /// Optional filter for graph edges: "causes", "follows", "related_to", etc.
    /// None = traverse all relation types.
    pub graph_relation_filter: Option<String>,
    /// Point-in-time validity filter. When set, only memories valid at this ISO
    /// timestamp are returned.
    pub as_of: Option<String>,
    /// Optional tags filter matched against `MemoryEntry::keywords`.
    pub tags: Vec<String>,
    /// Matching mode when `tags` is non-empty: `Any` (OR, default) or `All` (AND).
    pub tag_match: crate::TagMatch,
    /// Optional category filter (case-insensitive exact match on `MemoryEntry::category`).
    pub category: Option<String>,
    /// Optional inclusive lower bound on `MemoryEntry::timestamp` (ISO-8601 date or timestamp).
    pub after: Option<String>,
    /// Optional inclusive upper bound on `MemoryEntry::timestamp` (ISO-8601 date or timestamp).
    pub before: Option<String>,
    /// Domain-specific precision boosters injected by the caller. The generic
    /// engine applies only `generic_precision_multiplier`; each matcher here can
    /// additionally multiply an entry's score when it judges the (query, entry)
    /// pair an exact match in its domain. Default: empty (fully generic).
    pub precision_matchers: Vec<Arc<dyn PrecisionMatcher>>,
    /// Optional per-call recall config override for simulation/eval. Production
    /// callers normally leave this unset so the process-wide config is used.
    pub recall_config: Option<RecallConfig>,
    /// Library-specific decay policy injected by the caller (MemCore portable
    /// hook). When `None`, the engine uses [`DEFAULT_DECAY_POLICY`]. Downstream
    /// products (HyperMemory trading half-lives, chat affect decay) supply an
    /// `Arc<dyn DecayPolicy>` without forking the kernel scorer.
    pub decay_policy: Option<Arc<dyn DecayPolicy>>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            candidates_per_channel: 20,
            top_k: 6,
            weights: HybridWeights::default(),
            path_prefix: None,
            domain: None,
            domains: None,
            surface: None,
            wiki_corpus_store: false,
            bypass_wiki_lifecycle_gate: false,
            query_vec: None,
            vec_available: false,
            record_access: true,
            include_archived: false,
            include_test: false,
            include_superseded: false,
            mmr_threshold: Some(0.85),
            graph_expand_hops: 0,
            graph_relation_filter: None,
            as_of: None,
            tags: Vec::new(),
            tag_match: crate::TagMatch::Any,
            category: None,
            after: None,
            before: None,
            precision_matchers: Vec::new(),
            recall_config: None,
            decay_policy: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedRowIdentity {
    pub revision: i64,
    pub content_sha256: [u8; 32],
}

pub(crate) struct PreparedRowFields<'a> {
    pub revision: i64,
    pub domain: Option<&'a str>,
    pub path: &'a str,
    pub category: &'a str,
    pub timestamp: &'a str,
    pub importance: f64,
    pub text: &'a str,
    pub summary: &'a str,
}

impl PreparedRowIdentity {
    pub(crate) fn from_fields(fields: PreparedRowFields<'_>) -> Self {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        let importance_bits = if fields.importance == 0.0 {
            0.0_f64.to_bits()
        } else {
            fields.importance.to_bits()
        };
        hash.update(importance_bits.to_be_bytes());
        for part in [
            fields.domain.unwrap_or_default(),
            fields.path,
            fields.category,
            fields.timestamp,
            fields.text,
            fields.summary,
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        Self {
            revision: fields.revision,
            content_sha256: hash.finalize().into(),
        }
    }

    fn from_entry(entry: &crate::MemoryEntry) -> Self {
        Self::from_fields(PreparedRowFields {
            revision: entry.revision,
            domain: entry.domain.as_deref(),
            path: &entry.path,
            category: &entry.category,
            timestamp: &entry.timestamp,
            importance: entry.importance,
            text: &entry.text,
            summary: &entry.summary,
        })
    }
}

#[derive(Default)]
pub(crate) struct AccessConstraints<'a> {
    pub domains: Option<&'a [String]>,
    pub expected_identities: Option<&'a HashMap<String, PreparedRowIdentity>>,
}

/// Prepared evidence for a merged search. Constructed only by the store's
/// prepare method and consumed once by that same store's finalize method.
#[derive(Debug)]
pub struct SearchAccessPlan {
    pub(crate) store_instance_id: u64,
    pub(crate) physical_db_identity: Option<String>,
    pub(crate) writable: bool,
    pub(crate) query: String,
    pub(crate) local_display_ids: Vec<String>,
    pub(crate) prepared_identities: Option<HashMap<String, PreparedRowIdentity>>,
    pub(crate) domains: Option<Vec<String>>,
    pub(crate) scored_ids: Vec<String>,
    pub(crate) fts_hit_ids: Vec<String>,
    pub(crate) recall_config: RecallConfig,
    pub(crate) impression: Option<crate::recall_impressions::RecallImpressionPayload>,
}

impl SearchAccessPlan {
    fn empty(query: &str, opts: &SearchOptions, writable: bool) -> Self {
        Self {
            store_instance_id: 0,
            physical_db_identity: None,
            writable,
            query: query.to_string(),
            local_display_ids: Vec::new(),
            prepared_identities: None,
            domains: None,
            scored_ids: Vec::new(),
            fts_hit_ids: Vec::new(),
            recall_config: recall_config(opts).clone(),
            impression: None,
        }
    }
}

pub(super) fn recall_config(opts: &SearchOptions) -> &RecallConfig {
    opts.recall_config
        .as_ref()
        .unwrap_or_else(|| RecallConfig::get())
}

/// Resolve the decay policy for this search call (caller inject or default).
pub(super) fn decay_policy(opts: &SearchOptions) -> &dyn DecayPolicy {
    opts.decay_policy
        .as_ref()
        .map(|p| p.as_ref() as &dyn DecayPolicy)
        .unwrap_or(&DEFAULT_DECAY_POLICY)
}

/// Whether an injected decay policy or precision matcher may read
/// `entry.vector` while ranking, in which case every candidate row is fetched
/// with its embedding. Otherwise only the MMR frontier and the returned rows
/// get theirs (audit B4).
pub(super) fn ranking_reads_entry_vectors(opts: &SearchOptions) -> bool {
    decay_policy(opts).reads_entry_vector()
        || opts
            .precision_matchers
            .iter()
            .any(|matcher| matcher.reads_entry_vector())
}

pub(super) fn resolve_weights(opts: &SearchOptions) -> HybridWeights {
    if opts.weights != HybridWeights::default() {
        return opts.weights.clone();
    }

    let path = opts.path_prefix.as_deref().unwrap_or("");
    recall_config(opts).weights_for_path(path)
}

/// Process-wide override for intentionally including superseded rows in search.
///
/// Keep this environment read here: callers that need to preserve a stricter
/// search contract can ask whether the override is active without re-parsing
/// its truthy vocabulary.
///
/// `admin`-gated (kckylechen1/Sigil#1585 review): an ambient
/// `TACHI_SEARCH_INCLUDE_SUPERSEDED` set on the host process would otherwise
/// silently loosen search behavior for a `not(admin)` portable-kernel
/// embedder too — env reads are a Tachi-adapter concern, not something a
/// portable-kernel host process should be able to steer without going
/// through `KernelPolicy`. Under `not(admin)` the override is always
/// inactive: zero env reads, pure.
#[cfg(feature = "admin")]
pub(crate) fn include_superseded_env_override_active() -> bool {
    env_truthy("TACHI_SEARCH_INCLUDE_SUPERSEDED")
}

/// See the `admin`-gated `include_superseded_env_override_active` above:
/// under `not(admin)` the override can never be active.
#[cfg(not(feature = "admin"))]
pub(crate) fn include_superseded_env_override_active() -> bool {
    false
}

/// Portable-kernel pin (kckylechen1/Sigil#1585 review): under `not(admin)`,
/// `include_superseded_env_override_active()` must ignore
/// `TACHI_SEARCH_INCLUDE_SUPERSEDED` entirely and stay `false` — unlike
/// `RecallConfig::load`, this function's `admin` arm has no `cfg!(test)`
/// escape hatch, so (unlike that pin) this one really does distinguish the
/// two arms: with the env var set to a truthy sentinel, the `admin` arm would
/// return `true` here. Only runs under `--no-default-features`, which the
/// build seat runs.
#[cfg(all(test, not(feature = "admin")))]
mod include_superseded_portable_tests {
    use super::include_superseded_env_override_active;

    #[test]
    fn include_superseded_override_stays_inactive_under_not_admin_even_with_env_set() {
        std::env::set_var("TACHI_SEARCH_INCLUDE_SUPERSEDED", "1");
        assert!(
            !include_superseded_env_override_active(),
            "not(admin) must ignore the env var and report the override inactive"
        );
        std::env::remove_var("TACHI_SEARCH_INCLUDE_SUPERSEDED");
    }
}

// ---------------------------------------------------------------------------
// tachi#1097 PERF-T3 S1 — Phase-attribution receipts.
//
// Pure observation: this surface adds *no* new scoring, expansion, access, or
// quality logic. Its sole job is to break the wall time of one
// `hybrid_search_with_receipt` call down by phase so a benchmark/eval fixture
// can attribute slow runs to candidate retrieval, ranking DB I/O, graph
// expansion, or the access-recording write — and pair that with the recall
// quality result for the same call.
//
// Honesty rules (issue #1097 D5 / D8, mirroring `db::open::retry_memory_locked`'s
// "we do not report SQLite's own busy_timeout because it is opaque to rusqlite"):
//
//   * Only the whitelisted counters below are ever populated. Raw query text,
//     memory content/summaries, DB file paths, credentials, embedding vectors,
//     and entity names are NEVER placed in the receipt or any log.
//   * `pool_wait` is [`LayerAvailability::Unavailable`] on the path
//     `hybrid_search` can see — it takes a bare `&Connection`, so the
//     read-pool checkout receipt (whose type lives in
//     `memory-server-runtime::ReadPoolCheckoutReceipt`) is owned by a higher
//     layer. We refuse to fake a zero (#1097 D1). #1125 adds a
//     [`LayerAvailability::Measured`] form that the tachi-server recall path
//     injects AFTER checkout: `hybrid_search` itself never produces it (it
//     cannot — the pool is above it), so any receipt still holding
//     `Unavailable` here honestly means "no higher layer measured it for this
//     call" (the bare `hybrid_search_with_receipt` entry point, and any
//     unsampled path).
//   * `sqlite_retry` is [`LayerAvailability::NotApplicable`] —
//     `retry_memory_locked` is wired only into write paths
//     (db::memory_crud::{crud, derived, enrichment, open}); the read path the
//     receipt measures never enters it, so any value here would always be a
//     literal zero. We mark it not-applicable instead of pretending to have
//     measured one (#1097 D1, D8).
//   * No trace/operation/request id is minted — the whole codebase has zero
//     precedent for them, and a benchmark/fixture pairs the receipt with its
//     quality result in the same call (#1097 D2).
// ---------------------------------------------------------------------------

/// Honest classification for a layer this receipt cannot measure. Mirrors the
/// "we don't report it rather than mislabel it" style of `db::open` (see the
/// `retry_memory_locked` doc on SQLite's own `busy_timeout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayerAvailability {
    /// Default. The owning receipt field was not populated (e.g. sampling was
    /// off, so no layer classification happened at all).
    #[default]
    NotSampled,
    /// The layer exists in the codebase but is not reachable from the call
    /// path that produced this receipt — measuring it would have to happen in
    /// a different layer (e.g. pool checkout happens above `hybrid_search`).
    Unavailable,
    /// The layer does not apply to this call path at all (e.g. the SQLite
    /// BUSY/LOCKED retry loop is wired only into write paths; recall is
    /// read-only, so the retry counter would always read zero here).
    NotApplicable,
    /// #1125: the layer WAS measured at the owning layer and the value is
    /// carried down here. The read-pool checkout wait is measured by
    /// `ReadStorePool::with_store_recording` (memory-server-runtime), which
    /// lives ABOVE `hybrid_search` — a bare `&Connection` cannot observe the
    /// pool. The tachi-server recall path threads that measured `Duration`
    /// out of the checkout and injects it into `pool_wait`; the bare
    /// `hybrid_search_with_receipt` path (no pool above it) keeps reporting
    /// [`LayerAvailability::Unavailable`]. `Duration` (not a magic number) is
    /// the honest unit: zero is a real measurement here, distinct from
    /// `Unavailable`'s admission that no measurement happened.
    Measured(Duration),
}

/// One retrieval channel's wall-time + count snapshot.
#[derive(Debug, Clone)]
pub struct ChannelPhaseReceipt {
    pub elapsed: Duration,
    pub candidate_count: usize,
}

/// Per-FTS-query-group timing and raw hit count before eligibility checks.
/// Index zero denotes the original query or its OR fallback (`is_fallback`).
/// Positive indices denote ordinary expansions, then optional translation
/// probes. When ordinary queries miss, translation never displaces OR fallback.
#[derive(Debug, Clone)]
pub struct FtsExpansionGroupReceipt {
    pub idx: usize,
    pub is_fallback: bool,
    pub elapsed: Duration,
    pub hit_count: usize,
}

/// Candidate-collection phase receipt (normal legs plus optional typo fallback).
#[derive(Debug, Clone)]
pub struct CandidatePhaseReceipt {
    pub total_elapsed: Duration,
    pub vec_available: bool,
    /// `None` (rather than `Some({0 elapsed, 0 count})`) when the vector
    /// channel was structurally off — `vec_available == false` OR
    /// `query_vec.is_none()`. The branch is candidates.rs:30-31. Honest
    /// "channel did not run" rather than "channel ran and matched zero".
    pub vec: Option<ChannelPhaseReceipt>,
    /// One entry per executed FTS group, in execution order. Empty when the
    /// FTS subcall ran zero iterations (e.g. empty query).
    pub fts_groups: Vec<FtsExpansionGroupReceipt>,
    pub fts_candidate_count: usize,
    pub symbolic: ChannelPhaseReceipt,
    /// `None` means the eligibility/weak-leg gate did not open. `Some` means
    /// the bounded character fallback executed, including honest zero-result
    /// work when its trigram prefilter or character filter contributed nothing.
    pub typo_fallback: Option<TypoFallbackPhaseReceipt>,
    /// Deduplicated union of vec + fts + symbolic + exact-id + typo fallback
    /// across all channels — the size of the candidate set that flows into
    /// fetch/rank.
    pub merged_candidate_count: usize,
}

/// Bounded work and latency for one executed character-level typo fallback.
#[derive(Debug, Clone)]
pub struct TypoFallbackPhaseReceipt {
    pub elapsed: Duration,
    pub prefilter_candidate_count: usize,
    pub compared_candidate_count: usize,
    pub token_comparison_count: usize,
    pub edit_cell_count: usize,
    pub contributed_candidate_count: usize,
}

/// Content-free fallback facts threaded into sampled #1447 impressions.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TypoFallbackAttribution {
    pub(super) activated: bool,
    pub(super) prefilter_candidate_count: usize,
    pub(super) compared_candidate_count: usize,
    pub(super) token_comparison_count: usize,
    pub(super) edit_cell_count: usize,
    pub(super) contributed_candidate_count: usize,
}

/// Bulk-fetch-by-id phase receipt (`db::fetch_by_ids`).
///
/// On a typo-eligible query the typo-fallback activation gate already fetched
/// every candidate row during the candidates phase; this phase then hands
/// those rows on without a second read (audit B4), so `elapsed` covers no DB
/// read while `fetched_count` still counts the rows given to ranking.
#[derive(Debug, Clone)]
pub struct FetchPhaseReceipt {
    pub elapsed: Duration,
    pub fetched_count: usize,
}

/// Rank + MMR phase receipt. Per #1097 D3 the two DB I/Os are timed
/// individually so a "rank is slow" report can distinguish DB reads from
/// scoring math; MMR itself is NOT separately timed because splitting it out
/// would mean restructuring `rank_candidate_entries` — a quality change, out
/// of scope for an instrumentation leaf.
///
/// #1097 r1 codex review ② (honest "phase executed"): the rank phase begins
/// with `get_superseded_ids` (ranking.rs:55) and only THEN filters the
/// candidate map down (ranking.rs:60-84). When that filter zeros out, the
/// `rank` receipt stays `Some(...)` carrying `get_superseded_ids`' timing +
/// count — the DB I/O demonstrably ran. `get_access_times` runs AFTER the
/// filter (ranking.rs:96), so when the filter zeros out it never executes;
/// its field is `None` in that case (honest "did not run"), not a zero.
#[derive(Debug, Clone)]
pub struct RankPhaseReceipt {
    /// Otherwise eligible fixture candidates excluded in the final rank pass.
    pub excluded_test_rows: usize,
    pub total_elapsed: Duration,
    /// `get_superseded_ids` DB I/O (ranking.rs:55). Always populated when
    /// the rank phase produced a receipt — it runs unconditionally at the
    /// top of `rank_candidate_entries`, before the candidate filter.
    /// `candidate_count` is the number of ids looked up here: on a
    /// typo-eligible query the typo-fallback activation gate already looked
    /// up the normal candidate pool, so only the typo-only rows remain
    /// (possibly none; audit B4).
    pub get_superseded_ids: ChannelPhaseReceipt,
    /// `get_access_times` DB I/O (ranking.rs:96). `None` when the rank
    /// phase executed but the candidate filter zeroed out before this
    /// second DB I/O was reached (ranking.rs:86-90 early return); `Some`
    /// when it actually ran.
    pub get_access_times: Option<ChannelPhaseReceipt>,
    /// `opts.mmr_threshold.is_some()`. The MMR diversity post-filter ran iff
    /// this is `true`; otherwise the ranker returned its plain score-sorted
    /// order. The on/off state — not a separate timer — is the discrimination
    /// signal a benchmark uses to compare the same query both ways.
    pub mmr_enabled: bool,
    pub ranked_result_count: usize,
}

/// Graph-expansion phase receipt. Always `Some` when the receipt was sampled,
/// because `append_graph_expansion` is always invoked; the inner `enabled`
/// flag distinguishes "graph disabled" (`graph_expand_hops == 0`,
/// graph_expansion.rs:24-26 early return) from "graph ran but expanded
/// nothing".
#[derive(Debug, Clone)]
pub struct GraphPhaseReceipt {
    /// Additional fixture candidates excluded here, deduplicated against rank.
    pub excluded_test_rows: usize,
    pub enabled: bool,
    /// `true` when graph expansion was enabled but its best-effort query
    /// failed. This keeps an existing non-fatal graph error distinct from a
    /// successful expansion that found zero neighbors.
    pub failed: bool,
    pub elapsed: Duration,
    pub expanded_count: usize,
    /// `expanded_count`'s breakdown by relation class — tachi#1647 2b. Keyed
    /// by each injected result's [`crate::types::GraphInjectionProvenance::via_edge`],
    /// counted post-truncation so the sum of values always equals
    /// `expanded_count`. Empty (not absent) when the phase did not inject
    /// anything (disabled, failed, or zero neighbors found).
    pub relation_counts: BTreeMap<String, usize>,
}

/// Access-recording write transaction receipt. Populated iff
/// `opts.record_access == true` (the entire `if opts.record_access { ... }`
/// block at search.rs:189 is skipped otherwise).
#[derive(Debug, Clone)]
pub struct AccessRecordingPhaseReceipt {
    pub elapsed: Duration,
    /// Read off a value the search already had — it adds **no extra DB query**
    /// (that is the mechanism; it is not a claim that reading it is free):
    /// this is `record_access_with_updates(...).len()` — the number of existing
    /// memory rows whose `access_count` was bumped. `recall_count` and
    /// `query_diversity` may also change under their separate gates (that
    /// function returns the map; we read `.len()` on it).
    /// **No new counter logic is added on the access-recording boundary.**
    ///
    /// tachi#1459: those counters observe the search path only; reads through
    /// path-listing routes do not increment them, so this is a count of rows
    /// this search touched, never a measure of how much the store is read.
    pub updated_row_count: usize,
}

/// Entry point that produced a receipt. The direct function cannot know the
/// caller's DB label; [`MemoryStore::search_with_receipt`] upgrades this to
/// `MemoryStoreSearch` and attaches that store's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchReceiptOperation {
    HybridSearch,
    MemoryStoreSearch,
}

/// Database identity carried by a receipt. Never a filesystem path: labels
/// are the existing manifest identities (`global`, `wiki`, project name) and
/// `Unknown` remains explicit for a bare `rusqlite::Connection` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchReceiptDatabaseScope {
    Unknown,
    Label(String),
}

/// Per-phase attribution for one `hybrid_search_with_receipt` call. See the
/// module-level honesty rules above for what is and is not populated, and
/// what is intentionally marked unavailable / not-applicable.
#[derive(Debug, Clone)]
pub struct SearchPhaseReceipt {
    /// Unique otherwise-eligible fixture rows actually inspected within this
    /// store search's existing candidate/graph budgets. Not a whole-store count.
    pub excluded_test_rows: usize,
    /// Receipt APIs always return `true`. `hybrid_search` uses an internal
    /// unsampled placeholder that is discarded before results leave the
    /// function; it is not exposed as a public sampling switch.
    pub sampled: bool,
    pub operation: SearchReceiptOperation,
    pub database_scope: SearchReceiptDatabaseScope,
    pub total_elapsed: Duration,
    /// Always `Some` when `sampled` (candidate collection always runs).
    pub candidates: Option<CandidatePhaseReceipt>,
    /// `None` only on the empty-candidate early return (search.rs:160-162).
    pub fetch: Option<FetchPhaseReceipt>,
    /// `None` only when the rank phase never executed (the empty-candidate
    /// early return in `hybrid_search_with_receipt` skips fetch/rank/graph
    /// entirely). When ranking DID run but its candidate filter zeroed out,
    /// this is `Some(...)` carrying the `get_superseded_ids` DB I/O timing
    /// — per #1097 r1 codex review ②, an executed phase must stay visible
    /// even with a zero result; `get_access_times` is `None` inside that
    /// receipt because it runs AFTER the filter.
    pub rank: Option<RankPhaseReceipt>,
    /// Always `Some` when `sampled` (function is always invoked; inner
    /// `enabled` flag carries the disabled-vs-empty distinction).
    pub graph_expansion: Option<GraphPhaseReceipt>,
    /// `None` iff `record_access == false`.
    pub access_recording: Option<AccessRecordingPhaseReceipt>,
    /// See [`LayerAvailability::Unavailable`] doc.
    pub pool_wait: LayerAvailability,
    /// See [`LayerAvailability::NotApplicable`] doc.
    pub sqlite_retry: LayerAvailability,
}

impl SearchPhaseReceipt {
    /// Construct the not-sampled placeholder. Every phase field is `None`,
    /// every elapsed is `Duration::ZERO`, and the layer tags are `NotSampled`.
    fn not_sampled() -> Self {
        Self {
            sampled: false,
            excluded_test_rows: 0,
            operation: SearchReceiptOperation::HybridSearch,
            database_scope: SearchReceiptDatabaseScope::Unknown,
            total_elapsed: Duration::ZERO,
            candidates: None,
            fetch: None,
            rank: None,
            graph_expansion: None,
            access_recording: None,
            pool_wait: LayerAvailability::NotSampled,
            sqlite_retry: LayerAvailability::NotSampled,
        }
    }
}

/// Execute a full hybrid search, returning ranked `SearchResult`s.
///
/// Execution plan:
///  1. Vector KNN (via sqlite-vec) — if `query_vec` provided
///  2. FTS5 BM25 — always
///  3. Symbolic bag-of-words — computed in Rust on the fetched entries
///  4. Hybrid score merge (weighted sum) with ACT-R decay
///  5. Sort, take top_k, record access
///
/// This is the default-off production entry point: it does not time or return
/// phase attribution. It shares result plumbing with the receipt API, so this
/// is deliberately not described as a zero-allocation or zero-overhead path.
/// Fixtures that explicitly need attribution call [`hybrid_search_with_receipt`]
/// instead.
pub fn hybrid_search(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
) -> Result<Vec<SearchResult>, MemoryError> {
    hybrid_search_for_store(conn, query, opts, true)
}

pub(crate) fn hybrid_search_for_store(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    allow_env_superseded_override: bool,
) -> Result<Vec<SearchResult>, MemoryError> {
    hybrid_search_inner(
        conn,
        query,
        opts,
        false,
        None,
        false,
        allow_env_superseded_override,
    )
    .map(|(results, _, _, _)| results)
}

/// Runs the normal hybrid pipeline and reports content-free candidate-leg
/// membership for the explicitly observed row IDs.
///
/// This is crate-visible only because offline recall coverage needs the
/// channel-provenance facts without exposing the full candidate set or changing the
/// production search result schema.
pub(crate) fn hybrid_search_with_candidate_leg_evidence(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    observed_ids: &[String],
) -> Result<(Vec<SearchResult>, HashMap<String, CandidateLegEvidence>), MemoryError> {
    hybrid_search_inner(conn, query, opts, false, Some(observed_ids), false, true)
        .map(|(results, _, evidence, _)| (results, evidence))
}

/// Instrumented twin of [`hybrid_search`]: returns the ranked `SearchResult`s
/// **plus** a [`SearchPhaseReceipt`] attributing wall time and counts to the
/// executed phases. Pure observation — no ranking, expansion, access, or
/// quality logic is added or changed.
///
/// This is the explicit, always-sampled receipt API. It is kept separate from
/// [`SearchOptions`] so ordinary callers do not acquire a source-breaking
/// instrumentation flag. Production search call sites use [`hybrid_search`];
/// measurement happens in benchmark/eval fixtures.
pub fn hybrid_search_with_receipt(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
) -> Result<(Vec<SearchResult>, SearchPhaseReceipt), MemoryError> {
    hybrid_search_with_receipt_for_store(conn, query, opts, true)
}

pub(crate) fn hybrid_search_with_receipt_for_store(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    allow_env_superseded_override: bool,
) -> Result<(Vec<SearchResult>, SearchPhaseReceipt), MemoryError> {
    hybrid_search_inner(
        conn,
        query,
        opts,
        true,
        None,
        false,
        allow_env_superseded_override,
    )
    .map(|(results, receipt, _, _)| (results, receipt))
}

/// Search without writing access evidence, retaining the plan needed by a
/// caller that merges several stores before deciding what was displayed.
pub(crate) fn hybrid_search_prepare_access(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    allow_env_superseded_override: bool,
) -> Result<(Vec<SearchResult>, SearchAccessPlan), MemoryError> {
    hybrid_search_inner(
        conn,
        query,
        opts,
        false,
        None,
        true,
        allow_env_superseded_override,
    )
    .map(|(results, _, _, plan)| {
        (
            results,
            plan.expect("deferred search returns an access plan"),
        )
    })
}

type HybridSearchOutcome = (
    Vec<SearchResult>,
    SearchPhaseReceipt,
    HashMap<String, CandidateLegEvidence>,
    Option<SearchAccessPlan>,
);

#[cfg(test)]
thread_local! {
    static BEFORE_HYDRATION: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

fn hybrid_search_inner(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    sample: bool,
    observed_ids: Option<&[String]>,
    defer_access: bool,
    allow_env_superseded_override: bool,
) -> Result<HybridSearchOutcome, MemoryError> {
    if let Some(filter) = &opts.domains {
        filter.validate()?;
        if opts.domain.is_some() {
            return Err(MemoryError::InvalidArg(
                "domain and domains are mutually exclusive".into(),
            ));
        }
    }
    let total_start = sample.then(Instant::now);

    // BEGIN DEFERRED alone does not pin a snapshot. Read page 1 before
    // collecting evidence so hydration and ranking see the same revisions.
    let read_snapshot = if conn.is_autocommit() {
        let tx = conn.unchecked_transaction()?;
        let _: i64 = tx.pragma_query_value(None, "schema_version", |row| row.get(0))?;
        Some(tx)
    } else {
        None
    };

    let as_of_utc = opts
        .as_of
        .as_deref()
        .map(|instant| crate::db::normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    crate::db::validate_iso_date_range(opts.after.as_deref(), opts.before.as_deref())?;
    // History is an explicit opt-in; a deep path_prefix never implies it (#2235).
    let include_superseded = opts.include_superseded
        || (allow_env_superseded_override && include_superseded_env_override_active());

    if query.trim().is_empty() && opts.has_structured_filters() {
        let prefix = opts.path_prefix.as_deref().unwrap_or("/");
        let filter = crate::MemoryListFilter {
            category: opts.category.clone(),
            tags: opts.tags.clone(),
            tag_match: opts.tag_match,
            after: opts.after.clone(),
            before: opts.before.clone(),
            offset: 0,
            domain: opts.domain.clone(),
        };
        let mut entries = crate::db::list_visible_by_path_filtered(
            conn,
            prefix,
            usize::MAX,
            opts.include_archived,
            opts.wiki_corpus_store,
            &filter,
        )?;
        let candidate_ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        let superseded_ids = if include_superseded {
            HashSet::new()
        } else {
            crate::db::get_superseded_ids(conn, &candidate_ids)?
        };
        entries.retain(|entry| {
            !crate::is_test_memory_excluded(entry, opts.path_prefix.as_deref(), opts.include_test)
                && filtering::valid_at(entry, as_of_utc.as_deref())
                && (include_superseded || !superseded_ids.contains(&entry.id))
                && opts.allows_domain(entry.domain.as_deref())
                && !filtering::is_search_noise_entry(
                    entry,
                    opts.path_prefix.as_deref(),
                    opts.bypass_wiki_lifecycle_gate,
                    true,
                )
        });
        entries.truncate(opts.top_k);
        let mut results: Vec<SearchResult> = entries
            .into_iter()
            .map(|entry| SearchResult {
                entry,
                score: crate::types::HybridScore {
                    vector: 0.0,
                    fts: 0.0,
                    symbolic: 0.0,
                    decay: 1.0,
                    final_score: 1.0,
                },
                superseded_by: None,
                graph_injected: false,
                graph_provenance: None,
            })
            .collect();
        if include_superseded && !results.is_empty() {
            let ids = results
                .iter()
                .map(|r| r.entry.id.clone())
                .collect::<Vec<_>>();
            let mut targets = crate::db::get_supersession_targets(conn, &ids)?;
            for result in &mut results {
                result.superseded_by = targets.remove(&result.entry.id);
            }
        }
        let receipt = finish_receipt(sample, total_start, |_| {});
        let plan = defer_access.then(|| SearchAccessPlan {
            store_instance_id: 0,
            physical_db_identity: None,
            writable: false,
            query: query.to_string(),
            local_display_ids: results.iter().map(|r| r.entry.id.clone()).collect(),
            prepared_identities: None,
            domains: opts.domain_names().map(<[String]>::to_vec),
            scored_ids: Vec::new(),
            fts_hit_ids: Vec::new(),
            recall_config: recall_config(opts).clone(),
            impression: None,
        });
        return Ok((results, receipt, HashMap::new(), plan));
    }

    let mut symbolic = ranking::SymbolicEvidenceQuery::new(query, opts);
    let embed_rows = ranking_reads_entry_vectors(opts);
    let (mut candidates, candidates_receipt) = candidates::collect_candidates_for_search(
        conn,
        query,
        &mut symbolic,
        opts,
        include_superseded,
        as_of_utc.as_deref(),
        sample,
        observed_ids,
        embed_rows,
    )?;
    let candidate_leg_evidence = candidates.observed_evidence.take().unwrap_or_default();
    if candidates.candidate_ids.is_empty() {
        let receipt = finish_receipt(sample, total_start, |b| {
            b.candidates = candidates_receipt;
            // fetch / rank / graph_expansion / access_recording stay None on
            // the empty-candidate early return — honest "did not execute"
            // rather than zero elapsed.
        });
        let plan = defer_access.then(|| SearchAccessPlan::empty(query, opts, opts.record_access));
        return Ok((vec![], receipt, candidate_leg_evidence, plan));
    }

    #[cfg(test)]
    if let Some(hook) = BEFORE_HYDRATION.take() {
        hook();
    }

    // ── Bulk-fetch entries ─────────────────────────────────────────────────────
    // Rows are fetched without embeddings unless an injected policy or
    // matcher may read them; the rank phase then decodes embeddings only for
    // the MMR frontier and the returned rows (audit B4). When the typo gate
    // already fetched every candidate row, those rows are reused.
    let fetch_start = sample.then(Instant::now);
    let (mut entries_map, normal_pool) = match candidates.prefetched.take() {
        Some(prefetched) => (prefetched.entries, Some(prefetched.normal_pool)),
        None => (
            crate::db::fetch_by_ids_with_vector_table(
                conn,
                &candidates.candidate_ids,
                opts.include_archived,
                false,
                candidates.tables.vector && embed_rows,
                opts.domain_names(),
            )?,
            None,
        ),
    };
    if !include_superseded && as_of_utc.is_none() {
        let stale = filtering::stale_distills(conn, entries_map.values())?;
        if !stale.is_empty() {
            entries_map.retain(|id, _| !stale.contains(id));
        }
    }
    let fetch_receipt = fetch_start.map(|s| FetchPhaseReceipt {
        elapsed: s.elapsed(),
        fetched_count: entries_map.len(),
    });

    let capture_impression = opts.record_access
        && crate::recall_impressions::should_sample_query(
            query,
            recall_config(opts).impression_sample_rate_bps,
        );
    // Ranking consumes the fetched rows, including scored candidates outside top_k.
    let mut prepared_identities = (defer_access || opts.record_access).then(|| {
        entries_map
            .iter()
            .map(|(id, entry)| (id.clone(), PreparedRowIdentity::from_entry(entry)))
            .collect::<HashMap<_, _>>()
    });
    let mut excluded_test_ids = sample.then(HashSet::new);
    let (mut results, scored_ids, rank_receipt, mut impression_payload) =
        ranking::rank_candidate_entries(
            conn,
            ranking::CandidateRanking {
                query,
                opts,
                entries_map,
                vec_scores: &candidates.vec_scores,
                fts_scores: &candidates.fts_scores,
                typo_scores: &candidates.typo_scores,
                typo_candidate_ids: &candidates.typo_candidate_ids,
                typo_attribution: candidates.typo_attribution,
                exact_id: candidates.exact_id.as_deref(),
                include_superseded,
                as_of_utc: as_of_utc.as_deref(),
                symbolic: &symbolic,
                normal_pool,
                deferred_vectors: candidates.tables.vector && !embed_rows,
            },
            sample,
            capture_impression,
            excluded_test_ids.as_mut(),
        )?;

    // `append_graph_expansion` mutates `results` in place and returns the
    // receipt by value, so the receipt does not borrow `results` and there is
    // no conflict with the in-place mutation.
    let ((), graph_receipt) = graph_expansion::append_graph_expansion(
        conn,
        &mut results,
        opts,
        &symbolic,
        include_superseded,
        as_of_utc.as_deref(),
        sample,
        excluded_test_ids.as_mut(),
    )?;
    if let Some(identities) = &mut prepared_identities {
        // Graph neighbors can enter the display after the initial candidate fetch.
        for result in results.iter().filter(|r| r.graph_injected) {
            identities.insert(
                result.entry.id.clone(),
                PreparedRowIdentity::from_entry(&result.entry),
            );
        }
    }
    if include_superseded {
        let ids = results
            .iter()
            .map(|result| result.entry.id.clone())
            .collect::<Vec<_>>();
        let mut targets = crate::db::get_supersession_targets(conn, &ids)?;
        for result in &mut results {
            result.superseded_by = targets.remove(&result.entry.id);
        }
    }
    if !defer_access {
        if let Some(payload) = &mut impression_payload {
            let displayed_ids = results
                .iter()
                .map(|result| result.entry.id.clone())
                .collect::<Vec<_>>();
            payload.finalize_displayed(&displayed_ids);
        }
    }

    // ── Record access (bump counters) ─────────────────────────────────────────
    //
    // tachi#1459: this is the **only** production call site of
    // `record_access_with_updates`, and therefore the only place
    // `access_count` and `recall_count` increment and the only source of the
    // history from which `query_diversity` is derived. `gc_tables` can later
    // reconcile `query_diversity` downward from that history; it adds no
    // non-search observation. These counters observe the search path only;
    // reads through path-listing routes (`db::list_by_path`,
    // `db::list_by_path_recent`,
    // `db::list_memories_by_path_prefix`) do not increment them. Anything
    // downstream that reads a zero as "never retrieved" is reading this line's
    // absence, not a fact about the memory.
    let access_start = sample.then(Instant::now);
    // Access recording opens BEGIN IMMEDIATE and rechecks the snapshot identities.
    drop(read_snapshot);
    let access_receipt = if opts.record_access && !defer_access {
        let accessed_ids: Vec<String> = results.iter().map(|r| r.entry.id.clone()).collect();
        // FTS hits drive recall_count; collect before taking results slice
        let fts_hit_ids: Vec<String> = candidates.fts_scores.keys().cloned().collect();
        let access_updates = record_access_with_updates(
            conn,
            &accessed_ids,
            &scored_ids,
            &fts_hit_ids,
            Some(query),
            recall_config(opts),
            impression_payload.as_ref(),
            Some(AccessConstraints {
                domains: opts.domain_names(),
                expected_identities: prepared_identities.as_ref(),
            }),
        )?;
        for r in &mut results {
            if let Some(update) = access_updates.get(&r.entry.id) {
                r.entry.access_count = update.access_count;
                r.entry.scored_count = update.scored_count;
                r.entry.last_access = update.last_access.clone();
            }
        }
        access_start.map(|s| AccessRecordingPhaseReceipt {
            elapsed: s.elapsed(),
            // `.len()` on the existing return value of
            // `record_access_with_updates` — the
            // mechanism is that no extra DB query and no new counter logic are
            // added on the access-recording boundary; the map was already
            // built and returned. This is not a claim that reading it costs
            // nothing: nothing in this leaf measures that.
            updated_row_count: access_updates.len(),
        })
    } else {
        None
    };

    let access_plan = defer_access.then(|| SearchAccessPlan {
        prepared_identities,
        store_instance_id: 0,
        physical_db_identity: None,
        writable: opts.record_access,
        query: query.to_string(),
        domains: opts.domain_names().map(<[String]>::to_vec),
        local_display_ids: results.iter().map(|r| r.entry.id.clone()).collect(),
        scored_ids,
        fts_hit_ids: candidates.fts_scores.keys().cloned().collect(),
        recall_config: recall_config(opts).clone(),
        impression: impression_payload.take(),
    });

    let receipt = finish_receipt(sample, total_start, |b| {
        b.excluded_test_rows = excluded_test_ids.as_ref().map_or(0, HashSet::len);
        b.candidates = candidates_receipt;
        b.fetch = fetch_receipt;
        b.rank = rank_receipt;
        b.graph_expansion = graph_receipt;
        b.access_recording = access_receipt;
    });

    Ok((results, receipt, candidate_leg_evidence, access_plan))
}

/// Receipt-builder closure. Keeps the per-phase plumbing in one place so the
/// honesty invariants (pool_wait / sqlite_retry tags, total_elapsed capture)
/// are not duplicated across the two return paths.
fn finish_receipt(
    sample: bool,
    total_start: Option<Instant>,
    populate: impl FnOnce(&mut SearchPhaseReceipt),
) -> SearchPhaseReceipt {
    if !sample {
        return SearchPhaseReceipt::not_sampled();
    }
    let mut receipt = SearchPhaseReceipt {
        sampled: true,
        excluded_test_rows: 0,
        operation: SearchReceiptOperation::HybridSearch,
        database_scope: SearchReceiptDatabaseScope::Unknown,
        total_elapsed: total_start.map(|s| s.elapsed()).unwrap_or(Duration::ZERO),
        candidates: None,
        fetch: None,
        rank: None,
        graph_expansion: None,
        access_recording: None,
        // D1: pool checkout happens above `hybrid_search` (which takes a bare
        // `&Connection`), and the production read path discards the receipt
        // at the `with_store` boundary. Unavailable, not zero.
        pool_wait: LayerAvailability::Unavailable,
        // D1: `retry_memory_locked` is wired only into write paths
        // (crud/derived/enrichment/open). Recall is read-only and never
        // enters the retry loop, so any value here would always read zero.
        sqlite_retry: LayerAvailability::NotApplicable,
    };
    populate(&mut receipt);
    receipt
}

// ---------------------------------------------------------------------------
// tachi#1344 (Phase 0 boost-attribution harness) — pairs the real ranked
// order (via the unmodified `hybrid_search`) with a per-boost score
// breakdown (via `ranking::attribution::rank_candidate_entries_with_attribution`,
// `#[cfg(test)]`-gated in ranking.rs) for the SAME query/opts. Test-only:
// does not exist in a default `cargo build`/`cargo build --release`, so it
// costs the production path nothing. See `search/tests/rank_attribution.rs`
// for the JSONL-printing driver that calls this against the golden_corpus /
// ops_audit_corpus fixtures.
#[cfg(test)]
fn hybrid_search_with_attribution(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
) -> Result<(Vec<SearchResult>, ranking::attribution::RankAttribution), MemoryError> {
    let ranked = hybrid_search(conn, query, opts)?;

    let as_of_utc = opts
        .as_of
        .as_deref()
        .map(|instant| crate::db::normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    // History is an explicit opt-in; a deep path_prefix never implies it (#2235).
    let include_superseded = opts.include_superseded || include_superseded_env_override_active();

    let mut symbolic = ranking::SymbolicEvidenceQuery::new(query, opts);
    let (candidates, _receipt) = candidates::collect_candidates_for_search(
        conn,
        query,
        &mut symbolic,
        opts,
        include_superseded,
        as_of_utc.as_deref(),
        false,
        None,
        true,
    )?;
    if candidates.candidate_ids.is_empty() {
        return Ok((
            ranked,
            ranking::attribution::RankAttribution {
                base_scores: std::collections::HashMap::new(),
                steps: Vec::new(),
                final_scores: std::collections::HashMap::new(),
                decision_pair_exemption_ids: std::collections::HashSet::new(),
            },
        ));
    }

    let entries_map = crate::db::fetch_by_ids_with_vector_table(
        conn,
        &candidates.candidate_ids,
        opts.include_archived,
        false,
        candidates.tables.vector,
        opts.domain_names(),
    )?;
    let attribution = ranking::attribution::rank_candidate_entries_with_attribution(
        conn,
        ranking::CandidateRanking {
            query,
            opts,
            entries_map,
            vec_scores: &candidates.vec_scores,
            fts_scores: &candidates.fts_scores,
            typo_scores: &candidates.typo_scores,
            typo_candidate_ids: &candidates.typo_candidate_ids,
            typo_attribution: candidates.typo_attribution,
            exact_id: candidates.exact_id.as_deref(),
            include_superseded,
            as_of_utc: as_of_utc.as_deref(),
            symbolic: &symbolic,
            normal_pool: None,
            deferred_vectors: false,
        },
    )?;
    Ok((ranked, attribution))
}

#[cfg(test)]
mod tests;
