mod cache;
mod concurrency;
mod cross_library;
mod exact;
mod filters;
mod handlers;
mod object;
mod rows;
#[cfg(test)]
mod similar;
mod store;
#[cfg(test)]
mod tests;

pub(crate) use cache::{
    invalidate_recall_cache_after_background_write, invalidate_recall_cache_after_write,
    recall_cache_generation_fingerprint,
};
#[cfg(test)]
pub(crate) use cache::{RecallCacheRaceHook, RecallCacheRacePoint, RecallCacheTestOverride};
#[cfg(test)]
pub(crate) use concurrency::recall_blocking_seats_for_test;
pub(crate) use concurrency::run_bounded_recall;
pub(crate) use cross_library::cross_library_project_boost;
pub(crate) use exact::high_confidence_exact_token_row_indices;
pub(crate) use handlers::{
    handle_search_memory, handle_search_memory_with_access, search_memory_in_store,
};
pub(crate) use object::{handoff_entries, HandoffObject};
pub(crate) use rows::{
    annotate_wiki_exact_token_matches, literal_reference, memory_query_skip_reason,
    recent_orientation_memory_rows, search_memory_rows, search_memory_rows_with_recall_config,
    search_wiki_store_candidates, WikiStoreSearchCandidate,
};
#[cfg(test)]
pub(crate) use similar::handle_find_similar_memory;
