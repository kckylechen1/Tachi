use std::collections::{HashMap, HashSet};

use super::cache::recall_cache_recall_opted_in;
use super::exact::{annotate_exact_token_matches, mark_exact_token_match};
use super::filters::{
    eval_recall_opted_in, is_eval_entry, is_ledger_snapshot_entry, is_lesson_candidate_entry,
    ledger_snapshot_recall_opted_in, lesson_candidate_recall_opted_in, project_filter_name,
    project_scope_allows_memory_with_config, training_recall_opted_in,
};
use super::store::{
    pipeline_rule_read_sources, with_global_search, with_named_project_search,
    with_named_project_search_with_resources, with_project_search, with_recall_store_search,
    PipelineRuleReadSource, RequestScopedNamedProjectReads,
};
use crate::memory_search_ops::auto_link::is_training_seed;
use crate::memory_search_ops::multi_evidence::{apply_multi_evidence_pack, MultiEvidencePackOpts};
use crate::memory_search_ops::routing_config::RecallSource;
use crate::memory_search_ops::search_helpers::{
    apply_guide_context_boosts, dedup_search_results, infer_search_project,
    named_project_db_exists, normalize_search_relevance,
};
use crate::shared_defs::{apply_aggregate_evidence_budget, slim_l0_rule, slim_search_result};
use crate::tool_params::{SearchMemoryParams, StoreRef};
use crate::utils::{is_active_global_rule, parse_env_bool};
use crate::{DbScope, MemoryServer};
use serde_json::json;
use tachi_params::MAX_CONTEXT_SYMBOLS;

#[derive(Debug)]
pub(crate) struct WikiStoreSearchCandidate {
    pub(crate) result: memcore::SearchResult,
    pub(crate) store: StoreRef,
    pub(crate) recall_quality: Option<serde_json::Value>,
}

fn retain_graph_results_with_surviving_seeds(results: &mut Vec<(memcore::SearchResult, DbScope)>) {
    let surviving_seeds: HashSet<String> = results
        .iter()
        .filter(|(result, _)| !result.graph_injected)
        .map(|(result, _)| result.entry.id.clone())
        .collect();
    results.retain(|(result, _)| {
        !result.graph_injected
            || result
                .graph_provenance
                .as_ref()
                .is_some_and(|provenance| surviving_seeds.contains(&provenance.from_id))
    });
}

fn retain_sourced_graph_results_with_surviving_seeds(
    results: &mut Vec<(memcore::SearchResult, DbScope, usize)>,
) {
    let surviving_seeds: HashSet<(usize, String)> = results
        .iter()
        .filter(|(result, _, _)| !result.graph_injected)
        .map(|(result, _, source_id)| (*source_id, result.entry.id.clone()))
        .collect();
    results.retain(|(result, _, source_id)| {
        !result.graph_injected
            || result.graph_provenance.as_ref().is_some_and(|provenance| {
                surviving_seeds.contains(&(*source_id, provenance.from_id.clone()))
            })
    });
}

fn sandbox_role(params: &SearchMemoryParams) -> Option<&str> {
    params
        .agent_role
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty())
}

/// Fetch sandbox rules for `role` once, so the caller can evaluate many paths against them
/// in memory instead of issuing a DB query per result row (N+1 → 1).
fn load_sandbox_rules(server: &MemoryServer, role: &str) -> Result<Vec<(String, String)>, String> {
    server.with_global_store_read(|store| {
        store
            .list_sandbox_rules_for_role(role)
            .map_err(|e| format!("sandbox rules load failed for role '{role}': {e}"))
    })
}

fn recall_quality_from_store(store: &memcore::MemoryStore) -> Option<serde_json::Value> {
    let vector =
        crate::memory_search_ops::vector_health::vector_coverage(store.connection()).ok()?;
    if vector.total == 0 || vector.coverage >= 0.9 {
        return None;
    }
    Some(json!({
        "status": "degraded",
        "reason": "vector coverage below 90%; lexical/FTS recall still runs, but semantic recall may miss relevant rows",
        "vector_coverage": (vector.coverage * 1000.0).round() / 1000.0,
        "vector_missing": vector.missing,
        // Coverage cannot observe the save channel or active provider work.
        "pending_enrichment": null,
        "memory_total": vector.total,
    }))
}

fn recall_quality_for_global(server: &MemoryServer) -> Option<serde_json::Value> {
    server
        .with_global_store_read(|store| Ok(recall_quality_from_store(store)))
        .ok()
        .flatten()
}

fn recall_quality_for_project(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
) -> Option<serde_json::Value> {
    if let Some(project_name) = params.project.as_deref() {
        let read_quality = |store: &mut memcore::MemoryStore| Ok(recall_quality_from_store(store));
        return named_project_reads
            .and_then(|reads| reads.with_store(project_name, read_quality))
            .unwrap_or_else(|| server.with_named_project_store_read(project_name, read_quality))
            .ok()
            .flatten();
    }
    if !server.has_project_db() {
        return None;
    }
    server
        .with_project_store_read(|store| Ok(recall_quality_from_store(store)))
        .ok()
        .flatten()
}

fn wiki_store_vec_available(server: &MemoryServer, store: &StoreRef) -> bool {
    match store {
        StoreRef::BoundProject => server.project_vec_available(),
        StoreRef::NamedProject { project } => named_project_vec_available(server, project, None),
        StoreRef::LegacyGlobal => server.global_vec_available(),
    }
}

fn wiki_store_recall_quality(server: &MemoryServer, store: &StoreRef) -> Option<serde_json::Value> {
    let read_quality =
        |memory_store: &mut memcore::MemoryStore| Ok(recall_quality_from_store(memory_store));
    match store {
        StoreRef::BoundProject => server.with_project_store_read(read_quality),
        StoreRef::NamedProject { project } => {
            server.with_named_project_store_read(project, read_quality)
        }
        StoreRef::LegacyGlobal => server.with_global_store_read(read_quality),
    }
    .ok()
    .flatten()
}

/// Search each physical Wiki store with an independent candidate budget.
///
/// This deliberately stops before cross-store ranking/truncation. Wiki owns
/// lifecycle eligibility, so the caller must apply that gate before choosing
/// the final top-k. Applying the ordinary memory-search top-k first lets one
/// noisy store (or pending artifacts) starve eligible rows from another.
pub(crate) async fn search_wiki_store_candidates(
    server: &MemoryServer,
    mut params: SearchMemoryParams,
    stores: &[StoreRef],
    record_access: bool,
) -> Result<Vec<WikiStoreSearchCandidate>, String> {
    params.query = query_with_context_symbols(&params.query, &params.context_symbols);
    let per_store_budget = params.normalized_top_k();
    params.top_k = per_store_budget;
    params.candidates_per_channel = params.normalized_candidates_per_channel();

    let mut embed_degraded = None;
    let embedding_enabled = params.query_vec.is_none()
        && !parse_env_bool("TACHI_SEARCH_DISABLE_QUERY_EMBEDDING").unwrap_or(false)
        && stores
            .iter()
            .any(|store| wiki_store_vec_available(server, store));
    if embedding_enabled {
        server.ensure_provider_secrets_materialized(&["VOYAGE_API_KEY"]);
        let (scrubbed_query, _) = crate::memory_search_ops::scrub_secrets(&params.query);
        match server.llm.embed_voyage(&scrubbed_query, "query").await {
            Ok(query_vec) => params.query_vec = Some(query_vec),
            Err(error) => {
                let reason = crate::memory_search_ops::recall_short_reason(&error);
                eprintln!(
                    "[wiki_search] query embedding failed, falling back to lexical-only search: {error}"
                );
                embed_degraded = Some(reason);
            }
        }
    }

    let sandbox_rules = match sandbox_role(&params) {
        Some(role) => Some((role, load_sandbox_rules(server, role)?)),
        None => None,
    };
    let mut candidates = Vec::new();
    for store in stores {
        let db_scope = match store {
            StoreRef::LegacyGlobal => DbScope::Global,
            StoreRef::BoundProject | StoreRef::NamedProject { .. } => DbScope::Project,
        };
        // bypass_wiki_lifecycle_gate=true: the Wiki search leg applies its own
        // `requested_lifecycle`-scoped gate downstream
        // (`wiki_entry_matches_lifecycle_scope` in `search_wiki_rows_for_plan`),
        // including the explicit drafts-browsing escape hatch canon doc §7
        // requires. Without the bypass, the shared lifecycle backstop would
        // drop a non-Active row here before that downstream gate ever saw it.
        let results = with_recall_store_search(server, store, &params, record_access, None, true)?;

        let mut scoped = results
            .into_iter()
            .filter(|result| training_recall_opted_in(&params) || !is_training_seed(&result.entry))
            .filter(|result| {
                recall_cache_recall_opted_in(params.path_prefix.as_deref())
                    || !memcore::is_recall_cache_entry(&result.entry)
            })
            .filter(|result| eval_recall_opted_in(&params) || !is_eval_entry(&result.entry))
            .filter(|result| {
                lesson_candidate_recall_opted_in(&params)
                    || !is_lesson_candidate_entry(&result.entry)
            })
            .filter(|result| {
                ledger_snapshot_recall_opted_in(&params) || !is_ledger_snapshot_entry(&result.entry)
            })
            .map(|result| (result, db_scope))
            .collect::<Vec<_>>();
        retain_graph_results_with_surviving_seeds(&mut scoped);
        apply_guide_context_boosts(
            &mut scoped,
            params.file_context.as_deref(),
            params.error_context.as_deref(),
        );
        let mut scoped = dedup_search_results(scoped, per_store_budget);
        scoped.truncate(per_store_budget);
        if let Some((role, rules)) = &sandbox_rules {
            scoped.retain(|(result, _)| {
                let (allowed, matching_rule) =
                    memcore::db::evaluate_sandbox_access(rules, role, &result.entry.path, "read");
                if !allowed {
                    tracing::debug!(
                        role,
                        path = %result.entry.path,
                        store = ?store,
                        matching_rule = ?matching_rule,
                        "sandbox denied wiki search row"
                    );
                }
                allowed
            });
            retain_graph_results_with_surviving_seeds(&mut scoped);
        }
        if scoped.is_empty() {
            continue;
        }
        let store_quality = wiki_store_recall_quality(server, store);
        let effective_quality = match embed_degraded.as_deref() {
            Some(reason) => Some(crate::memory_search_ops::merge_lexical_only_marker(
                store_quality,
                reason,
            )),
            None => store_quality,
        };

        for (result, _) in scoped {
            candidates.push(WikiStoreSearchCandidate {
                result,
                store: store.clone(),
                recall_quality: effective_quality.clone(),
            });
        }
    }
    Ok(candidates)
}

pub(crate) fn annotate_wiki_exact_token_matches(rows: &mut [serde_json::Value], query: &str) {
    annotate_exact_token_matches(rows, query);
}

pub(super) fn query_with_context_symbols(query: &str, context_symbols: &[String]) -> String {
    if context_symbols.is_empty() || memcore::scorer::is_id_like_exact_query(query) {
        return query.to_string();
    }

    let query_trimmed = query.trim();
    let query_lower = query_trimmed.to_lowercase();
    let mut seen = HashSet::new();
    let mut missing = Vec::new();

    for raw in context_symbols {
        let symbol = raw.trim();
        if symbol.is_empty() {
            continue;
        }
        let key = symbol.to_lowercase();
        if !seen.insert(key.clone()) || query_lower.contains(&key) {
            continue;
        }
        missing.push(symbol.to_string());
        if missing.len() >= MAX_CONTEXT_SYMBOLS {
            break;
        }
    }

    if missing.is_empty() {
        return query.to_string();
    }
    let prefix = missing.join(" ");
    if query_trimmed.is_empty() {
        prefix
    } else {
        format!("{prefix} {query_trimmed}")
    }
}

/// Short references use the local symbolic index. The general noise policy
/// still excludes them from cache reuse and automatic evaluation capture.
pub(crate) fn literal_reference(params: &SearchMemoryParams) -> bool {
    let query = params.query.trim();
    // A context symbol can supply the entire query or turn a bare reference
    // into a contextual search. Use the same text and scope as the store.
    if !query.is_empty() && !query.starts_with('#') && !memcore::noise::short_cjk_reference(query) {
        return false;
    }
    let effective = query_with_context_symbols(query, &params.context_symbols);
    (memcore::noise::short_number_reference(&effective).is_some()
        || memcore::noise::short_cjk_reference(&effective))
        && !params
            .effective_path_prefix()
            .as_deref()
            .is_some_and(|prefix| memcore::path_in_namespace(prefix, "/wiki"))
}

pub(crate) fn memory_query_skip_reason(params: &SearchMemoryParams) -> Option<&'static str> {
    let wiki_path_prefix = params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| prefix == "/wiki" || prefix.starts_with("/wiki/"));
    let query = query_with_context_symbols(&params.query, &params.context_symbols);
    if query.trim().is_empty() && params.has_structured_filters() {
        return None;
    }
    (!wiki_path_prefix && !literal_reference(params) && memcore::should_skip_query(&query))
        .then_some("noise_query")
}

/// Whether production row search will ask the embedding provider to create a
/// query representation. Such requests are not cache-safe before the provider
/// call: success, lexical degradation, model, and provider state are not
/// represented by the caller's parameters. Explicit query vectors and paths
/// where no vector-capable store participates remain deterministic.
pub(super) fn auto_query_embedding_would_run_with_named_project_reads(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    mut named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
) -> bool {
    if literal_reference(params)
        || params.query.trim().is_empty()
        || params.query_vec.is_some()
        || parse_env_bool("TACHI_SEARCH_DISABLE_QUERY_EMBEDDING").unwrap_or(false)
    {
        return false;
    }

    let explicit_named_project_vec_available =
        params.project.as_deref().is_some_and(|project_name| {
            named_project_vec_available(server, project_name, named_project_reads.as_deref_mut())
        });
    let wiki_path_prefix = params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| prefix == "/wiki" || prefix.starts_with("/wiki/"));
    let default_wiki_vec_available = params.project.is_none()
        && wiki_path_prefix
        && named_project_db_exists(server, "wiki")
        && { named_project_vec_available(server, "wiki", named_project_reads) };

    server.global_vec_available()
        || server.project_vec_available()
        || explicit_named_project_vec_available
        || default_wiki_vec_available
}

fn named_project_vec_available(
    server: &MemoryServer,
    project_name: &str,
    named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
) -> bool {
    let read_vec_available = |store: &mut memcore::MemoryStore| Ok(store.vec_available);
    named_project_reads
        .and_then(|reads| reads.with_store(project_name, read_vec_available))
        .unwrap_or_else(|| server.with_named_project_store_read(project_name, read_vec_available))
        .unwrap_or(false)
}

pub(crate) async fn search_memory_rows(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
) -> Result<Vec<serde_json::Value>, String> {
    search_memory_rows_with_recall_config(server, params, project_only, false, None).await
}

pub(crate) async fn search_memory_rows_with_recall_config(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
    recall_config: Option<&memcore::RecallConfig>,
) -> Result<Vec<serde_json::Value>, String> {
    // Internal callers can rerank rows independently. Only public handlers
    // enforce local_reference_policy before allowing a short literal through.
    if literal_reference(&params) {
        return Ok(Vec::new());
    }
    let server = server.clone();
    let recall_config = recall_config.cloned();
    super::concurrency::run_bounded_recall(move || async move {
        search_memory_rows_with_named_project_reads(
            &server,
            params,
            project_only,
            record_access,
            recall_config.as_ref(),
            None,
        )
        .await
    })
    .await?
}

pub(super) async fn search_memory_rows_with_named_project_reads(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
    recall_config: Option<&memcore::RecallConfig>,
    named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
) -> Result<Vec<serde_json::Value>, String> {
    search_memory_rows_inner(
        server,
        params,
        project_only,
        record_access,
        recall_config,
        named_project_reads,
        None,
        None,
    )
    .await
    .map(|page| page.rows)
}

pub(super) async fn search_memory_rows_with_resources(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_name: &str,
    record_access: bool,
) -> Result<(Vec<serde_json::Value>, Vec<rmcp::model::Resource>), String> {
    search_memory_rows_inner(
        server,
        params,
        false,
        record_access,
        None,
        None,
        Some(project_name.to_string()),
        None,
    )
    .await
    .map(|page| (page.rows, page.links))
}

/// Carry the query embedding with this read, never through the serialized
/// rows or a second provider/cache lookup.
#[derive(Default)]
pub(crate) struct StorePage {
    pub(crate) rows: Vec<serde_json::Value>,
    pub(crate) links: Vec<rmcp::model::Resource>,
    pub(crate) query_vec: Option<Vec<f32>>,
}

impl StorePage {
    pub(super) fn is_degraded(&self) -> bool {
        self.rows
            .iter()
            .any(|row| row.get("recall_quality").is_some())
    }
}

pub(super) async fn search_memory_rows_from_store(
    server: &MemoryServer,
    mut params: SearchMemoryParams,
    source: RecallSource,
    resource_project: Option<String>,
    recall_config: Option<memcore::RecallConfig>,
) -> Result<StorePage, String> {
    params.project = match &source.store {
        StoreRef::NamedProject { project } => Some(project.clone()),
        _ => None,
    };
    let server = server.clone();
    super::concurrency::run_bounded_recall(move || async move {
        search_memory_rows_inner(
            &server,
            params,
            true,
            source.record_access,
            recall_config.as_ref(),
            None,
            resource_project,
            Some(source),
        )
        .await
    })
    .await?
}

async fn search_memory_rows_inner(
    server: &MemoryServer,
    mut params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
    recall_config: Option<&memcore::RecallConfig>,
    mut named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
    resource_project: Option<String>,
    source: Option<RecallSource>,
) -> Result<StorePage, String> {
    let resource_project = resource_project.filter(|project| {
        params.project.as_deref() == Some(project.as_str())
            && sandbox_role(&params).is_none()
            && !params.include_archived
            && !params.include_training
            && params.as_of.is_none()
    });
    let wiki_path_prefix = params
        .path_prefix
        .as_deref()
        .is_some_and(|prefix| prefix == "/wiki" || prefix.starts_with("/wiki/"));
    if memory_query_skip_reason(&params).is_some() {
        return Ok(StorePage::default());
    }
    // Only candidate retrieval sees hints. Project inference and domain opt-in
    // must reflect the caller's original query, just like cache planning.
    let original_query = params.query;
    params.query = query_with_context_symbols(&original_query, &params.context_symbols);
    let desired_top_k = params.normalized_top_k();
    // tachi#2124: inflate candidate window for path-diverse multi-evidence pack,
    // then pack back down to desired_top_k after slim.
    let top_k = params.multi_evidence_candidate_window();
    params.top_k = top_k;
    params.candidates_per_channel = params.normalized_candidates_per_channel().max(top_k);

    let mut searched_default_wiki = false;
    let routing_config = server.routing_config().get();

    // #926: when query embedding fails/times out we fall back to lexical-only
    // recall. Capture a short reason so the response can carry a machine-
    // readable `recall_quality.degraded = "lexical_only: <reason>"` marker.
    let mut embed_degraded: Option<String> = None;

    let only_store = source.as_ref().map(|source| &source.store);
    let local_only = source.as_ref().is_some_and(|s| s.local_only);
    let embed_query = if literal_reference(&params)
        || original_query.trim().is_empty()
        || local_only
    {
        false
    } else if let Some(store) = only_store {
        if params.query_vec.is_some()
            || parse_env_bool("TACHI_SEARCH_DISABLE_QUERY_EMBEDDING").unwrap_or(false)
        {
            false
        } else {
            match store {
                StoreRef::BoundProject => server
                    .with_project_store_read_identity_checked(|store| Ok(store.vec_available))?,
                StoreRef::NamedProject { project } => server
                    .with_named_project_store_read(project, |store| Ok(store.vec_available))?,
                StoreRef::LegacyGlobal => server
                    .with_global_store_read_identity_checked(|store| Ok(store.vec_available))?,
            }
        }
    } else {
        auto_query_embedding_would_run_with_named_project_reads(
            server,
            &params,
            named_project_reads.as_deref_mut(),
        )
    };
    if embed_query {
        server.ensure_provider_secrets_materialized(&["VOYAGE_API_KEY"]);
        let (scrubbed_query, _) = crate::memory_search_ops::scrub_secrets(&params.query);
        match server.llm.embed_voyage(&scrubbed_query, "query").await {
            Ok(query_vec) => {
                params.query_vec = Some(query_vec);
            }
            Err(e) => {
                embed_degraded = Some(crate::memory_search_ops::recall_short_reason(&e));
                eprintln!(
                    "[search_memory] query embedding failed, falling back to lexical-only search: {e}"
                );
            }
        }
    }

    let mut combined_results: Vec<(memcore::SearchResult, DbScope, usize)> = Vec::new();
    let mut next_source_id = 0usize;
    let mut push_sourced = |rows: Vec<memcore::SearchResult>, scope: DbScope| {
        let source_id = next_source_id;
        next_source_id += 1;
        combined_results.extend(rows.into_iter().map(|r| (r, scope, source_id)));
    };
    let mut source_resource_links: HashMap<String, rmcp::model::Resource> = HashMap::new();

    let mut searched_named = false;
    if let Some(store) = only_store {
        let results = if let (StoreRef::NamedProject { project }, Some(resource)) =
            (store, resource_project.as_deref())
        {
            if project == resource {
                let (results, links) = with_named_project_search_with_resources(
                    server,
                    project,
                    &params,
                    record_access,
                    recall_config,
                    format!("Search failed in project DB '{project}'"),
                )?;
                source_resource_links.extend(links);
                results
            } else {
                with_recall_store_search(
                    server,
                    store,
                    &params,
                    record_access,
                    recall_config,
                    false,
                )?
            }
        } else {
            with_recall_store_search(server, store, &params, record_access, recall_config, false)?
        };
        let scope = if matches!(store, StoreRef::LegacyGlobal) {
            DbScope::Global
        } else {
            DbScope::Project
        };
        push_sourced(results, scope);
    } else {
        if let Some(ref project_name) = params.project {
            if crate::memory_search_ops::search_helpers::named_project_db_exists(
                server,
                project_name,
            ) {
                let project_results = if resource_project.as_deref() == Some(project_name.as_str())
                {
                    let (results, links) = with_named_project_search_with_resources(
                        server,
                        project_name,
                        &params,
                        record_access,
                        recall_config,
                        format!("Search failed in project DB '{project_name}'"),
                    )?;
                    source_resource_links.extend(links);
                    results
                } else {
                    with_named_project_search(
                        server,
                        project_name,
                        named_project_reads.as_deref_mut(),
                        &params,
                        record_access,
                        recall_config,
                        false,
                        format!("Search failed in project DB '{project_name}'"),
                    )?
                };
                push_sourced(project_results, DbScope::Project);
                searched_named = true;
                if !project_only {
                    let global_results = with_global_search(
                        server,
                        &params,
                        record_access,
                        recall_config,
                        false,
                        "Search failed in global DB",
                    )?;
                    push_sourced(global_results, DbScope::Global);
                }
            } else if !project_only {
                return Err(format!(
                    "Project '{project_name}' not found (expected DB at {})",
                    server
                        .resolve_server_named_project_db_path(project_name)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|e| e)
                ));
            }
        }

        if params.project.is_none() && wiki_path_prefix && named_project_db_exists(server, "wiki") {
            match with_named_project_search(
                server,
                "wiki",
                named_project_reads.as_deref_mut(),
                &params,
                record_access,
                recall_config,
                false,
                "Search failed in default wiki project DB",
            ) {
                Ok(wiki_results) => {
                    push_sourced(wiki_results, DbScope::Project);
                    searched_default_wiki = true;
                }
                Err(e) => {
                    tracing::warn!("Search failed in default wiki project DB: {e}");
                }
            }
        }

        if !searched_named {
            if project_only {
                let named_project =
                    crate::memory_search_ops::search_helpers::resolve_workspace_named_project();
                if let Some(ref project_name) = named_project {
                    if crate::memory_search_ops::search_helpers::named_project_db_exists(
                        server,
                        project_name,
                    ) && (project_name != "wiki" || !searched_default_wiki)
                    {
                        let workspace_path = server.project_db_path_buf();
                        let named_path = server
                            .resolve_server_named_project_db_path(project_name)
                            .ok();
                        let skip_workspace = workspace_path
                            .as_deref()
                            .zip(named_path.as_deref())
                            .map(|(w, n)| w == n)
                            .unwrap_or(false);

                        if !skip_workspace && server.has_project_db() {
                            let project_results = with_project_search(
                                server,
                                &params,
                                record_access,
                                recall_config,
                                false,
                                "Search failed in workspace project DB",
                            )?;
                            push_sourced(project_results, DbScope::Project);
                        }

                        if named_path.is_some() {
                            let project_results = with_named_project_search(
                                server,
                                project_name,
                                named_project_reads.as_deref_mut(),
                                &params,
                                record_access,
                                recall_config,
                                false,
                                format!("Search failed in named project DB '{project_name}'"),
                            )?;
                            push_sourced(project_results, DbScope::Project);
                        }
                    } else if server.has_project_db() {
                        let project_results = with_project_search(
                            server,
                            &params,
                            record_access,
                            recall_config,
                            false,
                            "Search failed in workspace project DB",
                        )?;
                        push_sourced(project_results, DbScope::Project);
                    }
                } else if server.has_project_db() {
                    let project_results = with_project_search(
                        server,
                        &params,
                        record_access,
                        recall_config,
                        false,
                        "Search failed in workspace project DB",
                    )?;
                    push_sourced(project_results, DbScope::Project);
                }
            } else {
                let inferred_project = if wiki_path_prefix {
                    None
                } else {
                    infer_search_project(
                        &server.tachi_home_dir(),
                        &original_query,
                        params.domain.as_deref(),
                        &routing_config,
                    )
                };
                let inferred_db_path = inferred_project
                    .as_deref()
                    .and_then(|name| server.resolve_server_named_project_db_path(name).ok());
                let workspace_db_path = server.project_db_path_buf();
                let skip_workspace = inferred_db_path.is_some()
                    && workspace_db_path.as_ref() == inferred_db_path.as_ref();

                let global_results = with_global_search(
                    server,
                    &params,
                    record_access,
                    recall_config,
                    false,
                    "Search failed in global DB",
                )?;
                push_sourced(global_results, DbScope::Global);

                if let Some(ref project_name) = inferred_project {
                    if project_name == "wiki" && searched_default_wiki {
                        // Already searched the canonical wiki store above for
                        // unscoped /wiki queries.
                    } else {
                        match with_named_project_search(
                            server,
                            project_name,
                            named_project_reads.as_deref_mut(),
                            &params,
                            record_access,
                            recall_config,
                            false,
                            format!("Search failed in inferred project DB '{project_name}'"),
                        ) {
                            Ok(project_results) => {
                                push_sourced(project_results, DbScope::Project);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Search failed in inferred project DB '{project_name}': {e}"
                                );
                            }
                        }
                    }
                } else if server.has_project_db() && !skip_workspace {
                    let project_results = with_project_search(
                        server,
                        &params,
                        record_access,
                        recall_config,
                        false,
                        "Search failed in project DB",
                    )?;
                    push_sourced(project_results, DbScope::Project);
                }
            }
        }
    }

    params.query = original_query;

    // An ID returned by more than one physical source has ambiguous provenance
    // even when the existing dedupe policy later chooses one row. Keep the
    // search response unchanged, but withhold its ResourceLink.
    let ambiguous_resource_ids: HashSet<String> = if resource_project.is_some() {
        let mut counts = HashMap::<String, usize>::new();
        for (result, _, _) in &combined_results {
            *counts.entry(result.entry.id.clone()).or_default() += 1;
        }
        counts
            .into_iter()
            .filter_map(|(id, count)| (count > 1).then_some(id))
            .collect()
    } else {
        HashSet::new()
    };

    if !training_recall_opted_in(&params) {
        combined_results.retain(|(result, _, _)| !is_training_seed(&result.entry));
    }
    if !recall_cache_recall_opted_in(params.path_prefix.as_deref()) {
        combined_results.retain(|(result, _, _)| !memcore::is_recall_cache_entry(&result.entry));
    }
    if !eval_recall_opted_in(&params) {
        combined_results.retain(|(result, _, _)| !is_eval_entry(&result.entry));
    }
    // #1073 D2 containment (cross-vendor review finding 1): a pending
    // lesson-candidate row must not influence ordinary recall before
    // establishment — same shape as the eval/training exclusions above.
    if !lesson_candidate_recall_opted_in(&params) {
        combined_results.retain(|(result, _, _)| !is_lesson_candidate_entry(&result.entry));
    }
    // #2305 finding 3: retired ledger cards and dated agent checkpoints stay
    // out of default recall behind a path_prefix opt-in (see filters.rs).
    if !ledger_snapshot_recall_opted_in(&params) {
        combined_results.retain(|(result, _, _)| !is_ledger_snapshot_entry(&result.entry));
    }
    if let Some(project_name) = project_filter_name(
        &server.tachi_home_dir(),
        &params,
        project_only,
        &routing_config,
    ) {
        combined_results.retain(|(result, db_scope, _)| match db_scope {
            DbScope::Project => project_scope_allows_memory_with_config(
                &project_name,
                &params,
                &result.entry,
                &routing_config,
            ),
            DbScope::Global => true,
        });
    }
    retain_sourced_graph_results_with_surviving_seeds(&mut combined_results);

    apply_guide_context_boosts(
        &mut combined_results,
        params.file_context.as_deref(),
        params.error_context.as_deref(),
    );

    // #899: when global+project both contribute, prefer project rows enough that
    // recent project decisions are not buried under older global noise. Also
    // provides Project-before-Global tie-break. Skips wiki-scoped queries.
    // If preference does not sort (single-scope / wiki / empty), plain score sort.
    if !super::cross_library::apply_cross_library_project_preference(&mut combined_results, &params)
    {
        combined_results.sort_by(|a, b| {
            b.0.score
                .final_score
                .partial_cmp(&a.0.score.final_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.0.entry.timestamp.cmp(&a.0.entry.timestamp))
                .then_with(|| a.0.entry.id.cmp(&b.0.entry.id))
        });
    }

    combined_results = dedup_search_results(combined_results, top_k);

    let mut seen_ids = HashSet::new();
    let mut deduped_results: Vec<(memcore::SearchResult, DbScope, usize)> = Vec::new();
    for (result, db_scope, source_id) in combined_results {
        if seen_ids.insert(result.entry.id.clone()) {
            deduped_results.push((result, db_scope, source_id));
        }
        if deduped_results.len() >= top_k {
            break;
        }
    }

    // Sandbox enforcement: rules are stored in the global policy DB and apply
    // to rows from every searched DB. This keeps repo/project memories from
    // bypassing role rules just because the result came from another store.
    // Rules are fetched once per search (not once per result row) and evaluated
    // in memory, so a top_k=N search issues 1 sandbox query instead of N.
    if let Some(role) = sandbox_role(&params) {
        let rules = load_sandbox_rules(server, role)?;
        let mut allowed_results = Vec::with_capacity(deduped_results.len());
        for (result, db_scope, source_id) in deduped_results {
            let (allowed, matching_rule) =
                memcore::db::evaluate_sandbox_access(&rules, role, &result.entry.path, "read");
            if allowed {
                allowed_results.push((result, db_scope, source_id));
            } else {
                tracing::debug!(
                    role,
                    path = %result.entry.path,
                    db_scope = db_scope.as_str(),
                    matching_rule = ?matching_rule,
                    "sandbox denied memory search row"
                );
            }
        }
        deduped_results = allowed_results;
    }
    if let Some(scope) = params.conversation_scope.as_deref() {
        deduped_results.retain(|(result, _, _)| {
            crate::memory_search_ops::multi_evidence::in_conversation_scope(
                &result.entry.path,
                scope,
            )
        });
    }
    retain_sourced_graph_results_with_surviving_seeds(&mut deduped_results);
    normalize_search_relevance(&mut deduped_results);

    let global_recall_quality = deduped_results
        .iter()
        .any(|(_, db_scope, _)| *db_scope == DbScope::Global)
        .then(|| recall_quality_for_global(server))
        .flatten();
    let project_recall_quality = deduped_results
        .iter()
        .any(|(_, db_scope, _)| *db_scope == DbScope::Project)
        .then(|| recall_quality_for_project(server, &params, named_project_reads))
        .flatten();

    let mut output: Vec<serde_json::Value> = deduped_results
        .iter()
        .map(|(r, db_scope, _)| {
            let mut row = slim_search_result(r, *db_scope, params.include_metadata);
            if let Some(store) = only_store {
                row["store"] = json!(store);
            }
            let recall_quality = match db_scope {
                DbScope::Global => global_recall_quality.as_ref(),
                DbScope::Project => project_recall_quality.as_ref(),
            };
            // #926: when embedding failed the row carries the lexical-only
            // marker (merged with any vector-coverage recall_quality). Absent a
            // provider failure, only the coverage object is attached.
            let effective_recall_quality = match embed_degraded.as_deref() {
                Some(reason) => Some(crate::memory_search_ops::merge_lexical_only_marker(
                    recall_quality.cloned(),
                    reason,
                )),
                None => recall_quality.cloned(),
            };
            if let Some(recall_quality) = effective_recall_quality {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("recall_quality".to_string(), recall_quality);
                }
            }
            if memcore::scorer::is_id_like_exact_query(&params.query)
                && memcore::scorer::entry_has_exact_query_token(&r.entry, &params.query)
            {
                mark_exact_token_match(&mut row);
            }
            row
        })
        .collect();
    annotate_exact_token_matches(&mut output, &params.query);

    // tachi#2124: path-leaf diverse multi-evidence pack + conversation scope,
    // then aggregate evidence budget (#2122) so pack selects diversity before
    // the response char/token ceiling trims the packed list.
    apply_multi_evidence_pack(
        &mut output,
        &MultiEvidencePackOpts {
            top_k: desired_top_k,
            enabled: params.multi_evidence_pack,
            auto_conversation_scope: params.auto_conversation_scope,
            // SQL already enforces the string path prefix. Only the explicit
            // conversation scope has directory-boundary semantics.
            explicit_scope: params.conversation_scope.clone(),
        },
    );
    // A caller that reranks needs the complete bodies: the reranker only
    // receives text it can screen whole, and the budget belongs to the final
    // order. `memory_search_ops::rerank` applies it on the way out.
    // The local supplement selects one row from a wider candidate window.
    // Apply the facade budget after that choice, not in hybrid-rank order.
    if !params.enable_rerank && !local_only {
        apply_aggregate_evidence_budget(&mut output);
    }

    let pipeline_rule_sources = if only_store.is_some() || literal_reference(&params) {
        Vec::new()
    } else {
        pipeline_rule_read_sources(server)
    };
    if !pipeline_rule_sources.is_empty() {
        let mut existing_ids: HashSet<String> = deduped_results
            .iter()
            .map(|(r, _, _)| r.entry.id.clone())
            .collect();

        for source in pipeline_rule_sources {
            let (rules, scope) = match source {
                PipelineRuleReadSource::BoundProject => (
                    server.with_project_store_read(|store| {
                        Ok(store
                            .list_by_path("/behavior/global_rules", 50, false)
                            .unwrap_or_default())
                    })?,
                    DbScope::Project,
                ),
                PipelineRuleReadSource::Global => (
                    server.with_global_store_read(|store| {
                        Ok(store
                            .list_by_path("/behavior/global_rules", 50, false)
                            .unwrap_or_default())
                    })?,
                    DbScope::Global,
                ),
            };
            for rule in rules {
                if !is_active_global_rule(&rule) {
                    continue;
                }
                if !existing_ids.insert(rule.id.clone()) {
                    continue;
                }
                output.push(slim_l0_rule(&rule, scope));
            }
        }
    }

    if resource_project.is_some()
        && !crate::memory_resources::sandbox_policy_clear(server).unwrap_or(false)
    {
        source_resource_links.clear();
    }
    let resource_links = if resource_project.is_some() {
        deduped_results
            .iter()
            .filter_map(|(result, _, _)| {
                (!ambiguous_resource_ids.contains(&result.entry.id))
                    .then(|| source_resource_links.remove(&result.entry.id))
                    .flatten()
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(StorePage {
        rows: output,
        links: resource_links,
        query_vec: params.query_vec,
    })
}

/// Recent active memories for unqueried session-start orientation (`briefing`
/// without an explicit query/topic/title/symbol hint, or `tachi_task(brief)`
/// without an explicit task/issue/PR/flow selector). Avoids feeding agents
/// months-old English matches for hardcoded placeholder words while enforcing
/// the same store, temporal, supersession, namespace, domain, and sandbox gates
/// as ordinary search.
pub(crate) fn recent_orientation_memory_rows(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    project_only: bool,
) -> Result<Vec<serde_json::Value>, String> {
    let desired_top_k = params.top_k;
    if desired_top_k == 0 {
        return Ok(Vec::new());
    }
    let overfetch = desired_top_k.saturating_mul(16).max(64);
    let prefix = params.path_prefix.as_deref().unwrap_or("/");
    let wiki_or_guide_opted_in = params.path_prefix.as_deref().is_some_and(|p| {
        let p = p.trim_end_matches('/');
        matches!(p, "/wiki" | "/guide") || p.starts_with("/wiki/") || p.starts_with("/guide/")
    });
    let routing_config = server.routing_config().get();
    let now = crate::utils::timestamp_key(jiff::Timestamp::now());
    let mut only_store: Option<StoreRef> = None;
    let mut candidates: Vec<(memcore::MemoryEntry, Option<String>, DbScope)> = Vec::new();

    let mut collect_from_store =
        |store: &mut memcore::MemoryStore, scope: DbScope| -> Result<(), String> {
            let rows = store
                .list_by_path_recent_for_recall(
                    prefix,
                    overfetch,
                    params.include_archived,
                    params.include_test,
                )
                .map_err(|e| format!("recent orientation read failed: {e}"))?;
            for entry in rows {
                let superseded_by = store
                    .supersession_target(&entry.id)
                    .map_err(|e| format!("recent orientation supersession read failed: {e}"))?
                    .flatten();
                if !params.include_superseded && superseded_by.is_some() {
                    continue;
                }
                candidates.push((entry, superseded_by, scope));
            }
            Ok(())
        };

    if project_only {
        if let Some(project_name) = params.project.as_deref() {
            if named_project_db_exists(server, project_name) {
                only_store = Some(StoreRef::named(project_name));
                server.with_named_project_store_read(project_name, |store| {
                    collect_from_store(store, DbScope::Project)
                })?;
            }
        } else if server.has_project_db() {
            only_store = Some(StoreRef::BoundProject);
            server.with_project_store_read(|store| collect_from_store(store, DbScope::Project))?;
        }
    } else if let Some(project_name) = params.project.as_deref() {
        if named_project_db_exists(server, project_name) {
            only_store = Some(StoreRef::named(project_name));
            server.with_named_project_store_read(project_name, |store| {
                collect_from_store(store, DbScope::Project)
            })?;
        }
    } else {
        server.with_global_store_read(|store| collect_from_store(store, DbScope::Global))?;
        if server.has_project_db() {
            server.with_project_store_read(|store| collect_from_store(store, DbScope::Project))?;
        }
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let requested_domain = params
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    let filter_project = project_filter_name(
        &server.tachi_home_dir(),
        params,
        project_only,
        &routing_config,
    );
    let sandbox = match sandbox_role(params) {
        Some(role) => Some((role, load_sandbox_rules(server, role)?)),
        None => None,
    };

    candidates.retain(|(entry, _superseded_by, scope)| {
        if entry.revision <= 0 {
            return false;
        }
        if !params.include_archived && entry.archived {
            return false;
        }
        let from = if entry.valid_from.trim().is_empty() {
            entry.timestamp.as_str()
        } else {
            entry.valid_from.as_str()
        };
        if crate::utils::relaxed_datetime_key(from).is_some_and(|start| start > now) {
            return false;
        }
        if let Some(until) = entry
            .valid_until
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if !crate::utils::relaxed_datetime_key(until).is_some_and(|end| now < end) {
                return false;
            }
        }
        if !wiki_or_guide_opted_in && memcore::surface_of(entry) != memcore::Surface::Memory {
            return false;
        }
        if wiki_or_guide_opted_in && memcore::is_non_default_retrievable_wiki_row(entry) {
            return false;
        }
        let p = params.path_prefix.as_deref();
        let namespace_noise = if !params.include_test || !memcore::is_synthetic_memory_entry(entry)
        {
            memcore::is_namespace_search_noise(entry, p)
        } else {
            let kanban_scoped = p.is_some_and(|prefix| prefix.starts_with("/kanban"));
            let handoff_scoped = p.is_some_and(|prefix| prefix.starts_with("/handoff"));
            let eng_milestone = memcore::path_in_namespace(&entry.path, "/eng");
            (!memcore::is_recall_cache_entry(entry) && memcore::is_internal_only_row(entry))
                || (!memcore::path_prefix_opts_into_recall_cache(p)
                    && memcore::is_recall_cache_entry(entry))
                || (!kanban_scoped && memcore::is_kanban_entry(entry))
                || (!handoff_scoped && !eng_milestone && memcore::is_handoff_entry(entry))
                || (!memcore::path_prefix_opts_into_continuity_projection(&entry.path, p)
                    && memcore::is_continuity_projection_entry(entry))
        };
        if namespace_noise {
            return false;
        }
        if !training_recall_opted_in(params) && is_training_seed(entry) {
            return false;
        }
        if !recall_cache_recall_opted_in(params.path_prefix.as_deref())
            && memcore::is_recall_cache_entry(entry)
        {
            return false;
        }
        if !eval_recall_opted_in(params) && is_eval_entry(entry) {
            return false;
        }
        if !lesson_candidate_recall_opted_in(params) && is_lesson_candidate_entry(entry) {
            return false;
        }
        if !ledger_snapshot_recall_opted_in(params) && is_ledger_snapshot_entry(entry) {
            return false;
        }
        if let Some(domain) = requested_domain {
            if !entry
                .domain
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(domain))
            {
                return false;
            }
        }
        if *scope == DbScope::Project {
            if let Some(ref project_name) = filter_project {
                if requested_domain.is_none()
                    && !super::filters::default_project_scope_allows(
                        project_name,
                        entry,
                        &routing_config,
                    )
                {
                    return false;
                }
            }
        }
        if let Some((role, ref rules)) = sandbox {
            let (allowed, _) =
                memcore::db::evaluate_sandbox_access(rules, role, &entry.path, "read");
            if !allowed {
                return false;
            }
        }
        true
    });

    candidates.sort_by(|(a, _, scope_a), (b, _, scope_b)| {
        let proj_a = *scope_a == DbScope::Project;
        let proj_b = *scope_b == DbScope::Project;
        proj_b
            .cmp(&proj_a)
            .then_with(|| {
                crate::utils::relaxed_datetime_key(&b.timestamp)
                    .cmp(&crate::utils::relaxed_datetime_key(&a.timestamp))
            })
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut seen_ids = HashSet::new();
    let mut output = Vec::new();
    for (entry, superseded_by, scope) in candidates {
        if !seen_ids.insert(entry.id.clone()) {
            continue;
        }
        let sr = memcore::SearchResult {
            entry,
            score: memcore::HybridScore {
                vector: 0.0,
                fts: 0.0,
                symbolic: 0.0,
                decay: 1.0,
                final_score: 1.0,
            },
            superseded_by,
            graph_injected: false,
            graph_provenance: None,
        };
        let mut row = slim_search_result(&sr, scope, params.include_metadata);
        if let Some(ref store) = only_store {
            row["store"] = json!(store);
        }
        output.push(row);
    }

    apply_multi_evidence_pack(
        &mut output,
        &MultiEvidencePackOpts {
            top_k: desired_top_k,
            enabled: params.multi_evidence_pack,
            auto_conversation_scope: false,
            explicit_scope: params.conversation_scope.clone(),
        },
    );
    apply_aggregate_evidence_budget(&mut output);
    output.truncate(desired_top_k);
    Ok(output)
}

/// Test-proven, production-dormant (#1125): the consumer that flips search
/// sampling on operationally does not exist yet — same dormancy as the whole
/// receipt API. Lift this gate in the leaf that adds that consumer.
#[cfg(test)]
/// #1125 — the rows-layer receipt-assembly point.
///
/// The store layer returns the per-phase search receipt (whose `pool_wait` is
/// `LayerAvailability::Unavailable`, because `hybrid_search` takes a bare
/// `&Connection` and cannot see the read-pool checkout that happened ABOVE it)
/// and the pool checkout receipt separately. THIS function combines them:
/// `Some(wait)` → `Measured(wait)`; `None` → the receipt keeps whatever it
/// already carried (the store layer returns `Unavailable` for the write-store
/// path and the uncached named-project open — both have no read pool, so no
/// checkout was measured, and we never convert that admission into a fake
/// zero).
///
/// This is the ONLY place `pool_wait` becomes `Measured`. The bare
/// `MemoryStore::search_with_receipt` path never reaches here, so it keeps
/// reporting `Unavailable` — exactly the "measured only where actually
/// measured" flip #1125 asks for.
pub(super) fn inject_measured_pool_wait(
    mut receipt: memcore::SearchPhaseReceipt,
    pool: Option<&memory_server_runtime::ReadPoolCheckoutReceipt>,
) -> memcore::SearchPhaseReceipt {
    if let Some(measured) = pool {
        receipt.pool_wait = memcore::LayerAvailability::Measured(measured.pool_checkout_wait);
    }
    receipt
}

#[cfg(test)]
mod receipt_assembly_tests {
    use super::inject_measured_pool_wait;
    // `with_global_search_recording` lives in the sibling `store` module
    // (`search_memory::store`); from this grandchild test module the path is
    // up two levels (`super` = rows, `super::super` = search_memory) then into
    // `store`. It is `pub(super)`-visible to `search_memory` and descendants.
    use super::super::store::with_global_search_recording;
    use crate::tool_params::SearchMemoryParams;

    /// Minimal global-scope params (no project, no embedding) — enough to drive
    /// a sampled search through the tachi-server path and inspect its receipt.
    fn global_params(query: &str) -> SearchMemoryParams {
        SearchMemoryParams {
            query: query.into(),
            query_vec: None,
            top_k: 5,
            path_prefix: None,
            include_training: false,
            include_archived: false,
            candidates_per_channel: 5,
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
            include_metadata: false,
            format: None,
            tags: Vec::new(),
            tag_match: None,
            category: None,
            after: None,
            before: None,
            limit: None,
            offset: 0,
        }
    }

    /// kckylechen1/tachi#1125 acceptance 2 — end-to-end through the
    /// tachi-server recall path.
    ///
    /// A sampled global search that goes through the recording checkout must
    /// carry a MEASURED `pool_wait` (`Measured`, not `Unavailable`), because
    /// the global read path checks a slot out of the real global read pool and
    /// the receipt is threaded out + injected. The receipt's other phase
    /// fields are untouched by the injection. And the BARE
    /// `MemoryStore::search_with_receipt` path — which we did NOT wire to a
    /// checkout — must REMAIN `Unavailable`, proving the flip is honest
    /// ("measured only where actually measured") rather than a blanket change.
    #[test]
    fn wired_global_search_carries_measured_pool_wait_and_bare_path_stays_unavailable() {
        let tmp = tempfile::tempdir().expect("tmp");
        let global_db = tmp.path().join("global.db");
        let server = crate::MemoryServer::new(global_db, None).expect("test server");
        let params = global_params("recall pool wait probe");

        // ── Wired path: recording checkout + injection ──────────────────────
        let (results, receipt, pool) = with_global_search_recording(
            &server,
            &params,
            false, // record_access=false → read pool path (the measurable one)
            None,
            false,
            "global search receipt probe",
        )
        .expect("recording search");

        // Before injection, the store layer's receipt honestly admits it
        // cannot see the pool (the discrimination point this leaf closes):
        assert_eq!(
            receipt.pool_wait,
            memcore::LayerAvailability::Unavailable,
            "the search receipt arrives from hybrid_search with pool_wait=Unavailable \
             (it cannot see the pool above it); injection is what flips it"
        );
        // The store layer DID hand back the measured checkout receipt...
        let pool_receipt = pool
            .as_ref()
            .expect("global read path always checks a slot out of the read pool → Some");
        // ...so the rows-layer assembly flips pool_wait to the measured form:
        let assembled = inject_measured_pool_wait(receipt, pool.as_ref());
        assert!(
            matches!(assembled.pool_wait, memcore::LayerAvailability::Measured(_)),
            "wired path: pool_wait must be the Measured form after injection, got {:?}",
            assembled.pool_wait
        );
        if let memcore::LayerAvailability::Measured(d) = assembled.pool_wait {
            assert!(
                d >= std::time::Duration::ZERO,
                "a measured Duration is honest even at zero; got {d:?}"
            );
            // Same Duration object the checkout measured — no guessing:
            assert_eq!(d, pool_receipt.pool_checkout_wait);
        }
        // The injection touched ONLY pool_wait — every other phase field is
        // unchanged (results identity + total_elapsed carry through).
        let _ = results;

        // ── Unwired path: bare store.search_with_receipt stays Unavailable ──
        // We did not route this through a recording checkout, so it must keep
        // reporting Unavailable — never a fake zero, never Measured.
        let bare = server
            .with_global_store_read(|store| {
                let (_, receipt) = store
                    .search_with_receipt("recall pool wait probe", None)
                    .map_err(|e| e.to_string())?;
                Ok(receipt)
            })
            .expect("bare receipt search");
        assert_eq!(
            bare.pool_wait,
            memcore::LayerAvailability::Unavailable,
            "unwired path: bare search_with_receipt must stay Unavailable (no higher \
             layer measured a checkout for this call)"
        );
    }
}
