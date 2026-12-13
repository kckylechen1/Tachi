use crate::memory_search_ops::routing_config::RoutingConfig;
use crate::memory_search_ops::search_helpers::infer_search_project;
use crate::tool_params::SearchMemoryParams;

fn is_training_path(path: &str) -> bool {
    path == "/sft" || path.starts_with("/sft/")
}

fn is_eval_path(path: &str) -> bool {
    path == "/eval" || path.starts_with("/eval/")
}

pub(super) fn is_eval_entry(entry: &memcore::MemoryEntry) -> bool {
    memcore::is_eval_entry(entry) || is_eval_path(&entry.path)
}

fn is_lesson_candidate_path(path: &str) -> bool {
    path == "/lesson_candidates" || path.starts_with("/lesson_candidates/")
}

/// #1073 D2 containment: a pending, model-authored lesson-candidate row
/// must not influence ordinary recall before
/// establishment (#950/#1077's separate gate) — the same "generic memory
/// search excludes drafts, eval rows, ... unless the query plan asks for
/// them" boundary (`issue-refinery-memory-lanes.md` §6.2) already applied to
/// eval rows and training seeds below. Checked by path prefix AND by
/// `metadata.kind`/`domain`, matching `is_eval_entry`'s belt-and-suspenders
/// shape (a row could in principle carry the domain without living under the
/// canonical path, or vice versa after a manual edit).
pub(super) fn is_lesson_candidate_entry(entry: &memcore::MemoryEntry) -> bool {
    is_lesson_candidate_path(&entry.path)
        || entry.domain.as_deref() == Some(crate::memory_search_ops::LESSON_CANDIDATE_DOMAIN)
        || entry
            .metadata
            .get("kind")
            .and_then(serde_json::Value::as_str)
            == Some("lesson_candidate")
}

pub(super) fn lesson_candidate_recall_opted_in(params: &SearchMemoryParams) -> bool {
    params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| is_lesson_candidate_path(prefix.trim_end_matches('/')))
}

pub(super) fn training_recall_opted_in(params: &SearchMemoryParams) -> bool {
    params.include_training
        || params
            .path_prefix
            .as_deref()
            .is_some_and(|prefix| is_training_path(prefix.trim_end_matches('/')))
}

#[cfg(test)]
pub(super) fn find_similar_training_opted_in(
    params: &crate::tool_params::FindSimilarMemoryParams,
) -> bool {
    params.include_training
        || params
            .path_prefix
            .as_deref()
            .is_some_and(|prefix| is_training_path(prefix.trim_end_matches('/')))
}

fn is_ledger_snapshot_path(path: &str) -> bool {
    (path == "/cards" || path.starts_with("/cards/"))
        || (path == "/agent/checkpoints" || path.starts_with("/agent/checkpoints/"))
}

/// #2305 finding 3: retired dispatch-ledger `/cards/*` mirrors and dated
/// `/agent/checkpoints/*` snapshots are historical state, not recall
/// material: token-dense snapshots inflate bag-of-words coverage and crowd
/// out direct matches on unrelated queries. The offline coverage taxonomy
/// already classes these namespaces as path-list-only
/// (`memcore::recall_coverage::PATH_LIST_ONLY_NAMESPACES`); this applies the
/// same boundary to live recall, behind a `path_prefix` opt-in (the /eval
/// pattern — no new schema flag, the execution-surface census has zero
/// headroom). Direct reads are unaffected: `get` by id, the L2 seat-card
/// prefix lookup, and the checkpoint recency list surface all bypass this
/// filter.
pub(super) fn is_ledger_snapshot_entry(entry: &memcore::MemoryEntry) -> bool {
    is_ledger_snapshot_path(&entry.path)
}

pub(super) fn ledger_snapshot_recall_opted_in(params: &SearchMemoryParams) -> bool {
    params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| is_ledger_snapshot_path(prefix.trim_end_matches('/')))
}

pub(super) fn eval_recall_opted_in(params: &SearchMemoryParams) -> bool {
    params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| is_eval_path(prefix.trim_end_matches('/')))
}

fn query_explicitly_requests_foreign_sigil_domain_with(
    query: &str,
    domain: Option<&str>,
    config: &RoutingConfig,
) -> bool {
    if domain.is_some() {
        return true;
    }
    let q = query.to_lowercase();
    // Whole-word ASCII terms (so common coding queries like "change"/"channel"
    // → "chan", "quantity" → "quant" don't trip the filter) plus CJK/numeric
    // substrings. Both term lists come from RoutingConfig, not hardcoded here.
    let matches_word = q
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| config.foreign_domain_word_terms.iter().any(|t| t == word));
    matches_word
        || config
            .foreign_domain_substring_terms
            .iter()
            .any(|term| q.contains(term))
}

fn is_foreign_sigil_memory_with(entry: &memcore::MemoryEntry, config: &RoutingConfig) -> bool {
    let domain = entry.domain.as_deref().unwrap_or("");
    let path = entry.path.to_ascii_lowercase();
    config
        .foreign_domains
        .iter()
        .any(|d| d.eq_ignore_ascii_case(domain))
        || config
            .foreign_path_prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix.as_str()))
}

pub(super) fn project_scope_allows_memory_with_config(
    project_name: &str,
    params: &SearchMemoryParams,
    entry: &memcore::MemoryEntry,
    config: &RoutingConfig,
) -> bool {
    default_project_scope_allows(project_name, entry, config)
        || query_explicitly_requests_foreign_sigil_domain_with(
            &params.query,
            params.domain.as_deref(),
            config,
        )
}

pub(super) fn default_project_scope_allows(
    project_name: &str,
    entry: &memcore::MemoryEntry,
    config: &RoutingConfig,
) -> bool {
    !project_name.eq_ignore_ascii_case("sigil") || !is_foreign_sigil_memory_with(entry, config)
}

pub(super) fn project_filter_name(
    home: &std::path::Path,
    params: &SearchMemoryParams,
    project_only: bool,
    config: &RoutingConfig,
) -> Option<String> {
    params.project.clone().or_else(|| {
        if project_only {
            crate::memory_search_ops::search_helpers::resolve_workspace_named_project()
        } else {
            infer_search_project(home, &params.query, params.domain.as_deref(), config)
        }
    })
}
