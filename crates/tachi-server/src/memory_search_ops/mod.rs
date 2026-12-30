pub(crate) mod auto_link;
pub(crate) mod checkpoint_freshness;
mod confidence_reinforce;
mod contradiction;
mod eval_capture;
mod library_binding;
pub(crate) mod multi_evidence;
mod recall_degradation;
pub(crate) mod recall_simulate;
mod rerank;
pub(crate) mod routing_config;
pub(crate) mod save_memory;
mod search_helpers;
mod search_memory;
mod text_scrub;
pub(crate) mod vector_health;
#[cfg(test)]
pub(crate) use vector_health::{vector_health, EXPECTED_EMBEDDING_DIM};
pub(crate) mod wiki_projection;

// Re-export all pub/pub(crate) items that external modules use.
pub(crate) use confidence_reinforce::apply_confidence_reinforcement_links;
pub(crate) use contradiction::apply_auto_contradiction_detection_with_binding;
pub(crate) use library_binding::{
    binding_receipt_is_notable, binding_summary_line, format_binding_markdown,
    library_binding_receipt, mark_partial_recall, project_recall_missing, scope_downgrade_warning,
    PROJECT_RECALL_WARNING,
};
pub(crate) use recall_degradation::{
    attach_lexical_only_marker, attach_rerank_fallback_degraded, merge_lexical_only_marker,
    short_reason as recall_short_reason,
};
pub(crate) use rerank::{
    apply_search_rerank_policy, complete_body, contested_vector, default_interactive_rerank,
    expand_search_params_for_rerank, low_rerank_score, marginal_translation,
    rerank_rows_with_outcome, search_rerank_diagnostics, translated_body, weak_lexical_match,
    RerankOutcome, SearchRerankPolicy, CLOSE_VECTOR_RATIO,
};
pub(crate) use save_memory::handle_remember;
pub(crate) use save_memory::handle_save_memory;
#[cfg(test)]
pub(crate) use save_memory::handle_save_memory_from_caller;
pub(crate) use save_memory::handle_save_memory_with_references;
pub(crate) use save_memory::save_eval_memory;
pub(crate) use save_memory::validate_save_references;
pub(crate) use save_memory::{
    handle_save_memory_with_wiki_projection, save_eval_memory_with_authorized_reference_mutations,
};
pub(crate) use search_helpers::explicit_workspace_project;
pub(crate) use search_helpers::inspect_named_projects_in_home;
pub(crate) use search_helpers::named_project_db_exists;
pub(crate) use search_helpers::named_project_opens;
pub(crate) use search_helpers::normalize_json_relevance;
pub(crate) use search_helpers::project_name_of_store;
pub(crate) use search_helpers::require_named_project_exists;
pub(crate) use search_helpers::resolve_effective_named_project;
pub(crate) use search_helpers::resolve_workspace_named_project;
pub(crate) use search_helpers::strip_plan_c_hash_suffix;
pub(crate) use search_helpers::NamedProjectAmbiguity;

/// Apply the same think-tag and secret scrub used by the ordinary save path to
/// a server-generated durable artifact before its first write.
pub(crate) fn scrub_generated_memory_text(text: &str) -> String {
    let text = text_scrub::scrub_think_tags(text);
    text_scrub::scrub_secrets(&text).0
}
#[cfg(test)]
pub(crate) use search_memory::handle_find_similar_memory;
pub(crate) use search_memory::handle_search_memory;
pub(crate) use search_memory::handle_search_memory_with_access;
pub(crate) use search_memory::literal_reference;
pub(crate) use search_memory::memory_query_skip_reason;
#[cfg(test)]
pub(crate) use search_memory::recall_blocking_seats_for_test;
pub(crate) use search_memory::recent_orientation_memory_rows;
pub(crate) use search_memory::run_bounded_recall;
pub(crate) use search_memory::search_memory_in_store;
pub(crate) use search_memory::search_memory_rows;
pub(crate) use search_memory::search_memory_rows_with_recall_config;
pub(crate) use search_memory::{
    annotate_wiki_exact_token_matches, handoff_entries, search_wiki_store_candidates,
    HandoffObject, WikiStoreSearchCandidate,
};
pub(crate) use search_memory::{
    invalidate_recall_cache_after_background_write, invalidate_recall_cache_after_write,
};
#[cfg(test)]
pub(crate) use search_memory::{
    RecallCacheRaceHook, RecallCacheRacePoint, RecallCacheTestOverride,
};
pub(crate) use text_scrub::{scrub_secrets, scrub_think_tags};

/// Domain tag of pending `/lesson_candidates/...` rows; recall excludes them by
/// default (see `search_memory::filters::is_lesson_candidate_entry`).
pub(crate) const LESSON_CANDIDATE_DOMAIN: &str = "lesson_candidate";
