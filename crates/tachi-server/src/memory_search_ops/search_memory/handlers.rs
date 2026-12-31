use super::cache::{
    prepare_request_scoped_named_project_reads, recall_cache_epoch,
    recall_cache_generation_fingerprint_with_named_project_reads, recall_cache_key,
    recall_cache_read_enabled, recall_cache_ttl_secs, recall_cache_write_through,
};
#[cfg(test)]
use super::cache::{run_recall_cache_race_hook, RecallCacheRacePoint};
use super::rows::{
    auto_query_embedding_would_run_with_named_project_reads, memory_query_skip_reason,
    search_memory_rows_with_named_project_reads, search_memory_rows_with_resources,
};
use crate::agent_markdown::{format_search_memory_markdown, wants_explicit_json};
use crate::memory_search_ops::rerank::{
    apply_rerank, single_script_is_han, translated_body, Evidence,
};
use crate::memory_search_ops::routing_config::RecallSource;
use crate::memory_search_ops::{
    apply_search_rerank_policy, expand_search_params_for_rerank, normalize_json_relevance,
    search_rerank_diagnostics, SearchRerankPolicy,
};
use crate::tool_params::SearchMemoryParams;
use crate::MemoryServer;

/// Render a canonical serialized-rows JSON string per `params.format`
/// (tachi#1201 k3): defaults to markdown, "json" opts into the raw string
/// unchanged. Used on both the cache-hit short-circuit and the fresh-compute
/// path so caching stays keyed on the canonical JSON regardless of which
/// format a given caller asked for.
fn render_search_response(
    query: &str,
    format: Option<&str>,
    serialized_rows: String,
) -> Result<String, String> {
    if wants_explicit_json(format) {
        return Ok(serialized_rows);
    }
    let rows: serde_json::Value = serde_json::from_str(&serialized_rows)
        .map_err(|e| format!("Failed to parse rows for markdown rendering: {e}"))?;
    Ok(format_search_memory_markdown(query, &rows))
}

pub(crate) async fn handle_search_memory(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
) -> Result<String, String> {
    handle_search_memory_with_access(server, params, project_only, false).await
}

pub(crate) async fn handle_search_memory_with_access(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
) -> Result<String, String> {
    handle_search_memory_inner_entry(server, params, project_only, record_access, None)
        .await
        .map(|(body, _)| body)
}

async fn handle_search_memory_inner_entry(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
    resource_project: Option<String>,
) -> Result<(String, Vec<rmcp::model::Resource>), String> {
    let server = server.clone();
    super::concurrency::run_bounded_recall(move || async move {
        handle_search_memory_inner(
            &server,
            params,
            project_only,
            record_access,
            resource_project,
        )
        .await
    })
    .await?
}

async fn handle_search_memory_inner(
    server: &MemoryServer,
    params: SearchMemoryParams,
    project_only: bool,
    record_access: bool,
    resource_project: Option<String>,
) -> Result<(String, Vec<rmcp::model::Resource>), String> {
    if let Some(reason) = memory_query_skip_reason(&params) {
        let skipped = serde_json::json!({
            "status": "skipped",
            "skipped_reason": reason,
            "rows": [],
        });
        return render_search_response(
            &params.query,
            params.format.as_deref(),
            skipped.to_string(),
        )
        .map(|body| (body, Vec::new()));
    }
    let params = local_reference_policy(params);
    let top_k = params.normalized_top_k();

    // ── Recall-cache read short-circuit ──────────────────────────────────
    // A fresh hit returns the rendered rows verbatim, skipping the entire
    // hybrid-search (+ optional rerank) round trip. Gated behind
    // TACHI_ENABLE_RECALL_CACHE. We never key on a caller-supplied embedding
    // (the key is the query text) or cache trivial queries. The cache lives in
    // the global DB so cross-DB merged results have a single home. Searches
    // that record access are ineligible: access_count/history participate in
    // production ranking, so skipping their writes on a hit would change the
    // search contract and recording them on a miss would immediately advance
    // the authoritative generation. Auto-generated embeddings are also
    // ineligible because provider success versus lexical degradation is not a
    // caller-bound representation. Explicit finite query vectors remain keyed
    // by their full contents and are cacheable.
    let sandboxed_search = params
        .agent_role
        .as_deref()
        .is_some_and(|role| !role.trim().is_empty());
    let cache_candidate = recall_cache_read_enabled()
        && !sandboxed_search
        && !record_access
        && !memcore::should_skip_query(&params.query);
    // This candidate scope is intentional: reuse still avoids duplicate named
    // reads when auto embedding later makes the request cache-ineligible.
    // A session is prepared before the vec-capability probe so every named
    // read in a cache-capable request shares its one physical read-only open.
    // Planning failures retain the existing fail-open cache bypass behavior;
    // the normal search path below still returns its own routing error.
    let mut named_project_reads = if cache_candidate {
        match prepare_request_scoped_named_project_reads(server, &params, project_only) {
            Ok(reads) => Some(reads),
            Err(error) => {
                tracing::warn!(
                    "[recall_cache] bypassing request-scoped named read reuse because target planning failed: {error}"
                );
                None
            }
        }
    } else {
        None
    };
    let auto_query_embedding = auto_query_embedding_would_run_with_named_project_reads(
        server,
        &params,
        named_project_reads.as_mut(),
    );
    let cache_eligible = cache_candidate && !auto_query_embedding;
    let cache_key = if cache_eligible {
        Some(recall_cache_key(
            &params,
            top_k,
            project_only,
            server.pipeline_enabled,
        )?)
    } else {
        None
    };

    // tachi#1435 slice 4 / #2059 codex round 2: snapshot the cache epoch
    // BEFORE touching the store at all (read lookup or the miss-path
    // fresh-compute below). If a concurrent save/enrichment/contradiction
    // commits + invalidates anywhere between this snapshot and this search's
    // own write-through, the epoch compare at the write-through site (below)
    // will see a mismatch and discard this run's (now possibly stale)
    // result instead of resurrecting it into the cache. See
    // `search_memory::cache`'s module doc for the full race + the
    // cross-process safety boundary this in-memory counter relies on.
    let epoch_at_read = recall_cache_epoch();

    // Lookup precedes authoritative generation validation. For a hit, each
    // unique DB is read once and that read is its linearization point: commits
    // before it force a mismatch; commits after it are ordered after this
    // search. Misses take a second snapshot after row computation and only
    // write when both snapshots match, binding the payload to a generation at
    // which the query result was still current. Multiple physical DBs cannot
    // share one SQLite snapshot, so this is deliberately per-DB validation,
    // not a claim of cross-file transactional atomicity.
    let mut cache_write_context = None;
    if let Some(ref key) = cache_key {
        let ttl = recall_cache_ttl_secs();
        let lookup = server.with_global_store_read(|store| {
            store
                .recall_cache_lookup(key, ttl)
                .map_err(|e| e.to_string())
        });
        #[cfg(test)]
        run_recall_cache_race_hook(RecallCacheRacePoint::AfterLookupBeforeValidation);
        match lookup {
            Ok(hit) => match recall_cache_generation_fingerprint_with_named_project_reads(
                server,
                &params,
                project_only,
                named_project_reads.as_mut(),
            ) {
                Ok(current_generation) => {
                    if let Some(hit) = hit {
                        // The generation comparison runs after lookup, closing
                        // the cross-process stale-hit window. Rerank remains an
                        // additional defensive check for legacy cache rows.
                        if hit.generation_fingerprint == current_generation
                            && (!params.enable_rerank || hit.reranked)
                        {
                            let server_clone = (*server).clone();
                            let key_clone = key.clone();
                            super::concurrency::try_spawn_cache_hit_telemetry(move || {
                                let _ = server_clone.with_global_store(|store| {
                                    store
                                        .recall_cache_record_hit(&key_clone)
                                        .map_err(|e| e.to_string())
                                });
                            });
                            return render_search_response(
                                &params.query,
                                params.format.as_deref(),
                                hit.rows_json,
                            )
                            .map(|body| (body, Vec::new()));
                        }
                    }
                    cache_write_context = Some((key.clone(), current_generation));
                }
                Err(error) => {
                    tracing::warn!(
                        "[recall_cache] bypassing cache because authoritative generation validation failed: {error}"
                    );
                }
            },
            Err(error) => {
                tracing::warn!("[recall_cache] lookup failed; bypassing cache: {error}");
            }
        }
    }

    let mut search_params = params.clone();
    expand_search_params_for_rerank(&mut search_params, top_k);
    let (mut rows, resource_links) = if let Some(project_name) = resource_project.as_deref() {
        search_memory_rows_with_resources(server, search_params, project_name, record_access)
            .await?
    } else {
        (
            search_memory_rows_with_named_project_reads(
                server,
                search_params,
                project_only,
                record_access,
                None,
                named_project_reads.as_mut(),
            )
            .await?,
            Vec::new(),
        )
    };
    let mut diagnostics = params
        .include_metadata
        .then(|| search_rerank_diagnostics(&rows, top_k));
    let (reranked_rows, rerank_policy) =
        apply_search_rerank_policy(server, &params.query, rows, top_k, params.enable_rerank).await;
    rows = reranked_rows;
    if let Some(diagnostics) = diagnostics.as_mut() {
        diagnostics["policy"] = serde_json::json!(rerank_policy.as_str());
        for row in &mut rows {
            if let Some(row) = row.as_object_mut() {
                row.insert("rerank_diagnostics".to_string(), diagnostics.clone());
            }
        }
    }
    normalize_json_relevance(&mut rows);
    let serialized =
        serde_json::to_string(&rows).map_err(|e| format!("Failed to serialize response: {}", e))?;

    #[cfg(test)]
    run_recall_cache_race_hook(RecallCacheRacePoint::AfterQueryBeforeValidation);

    // ── Recall-cache write-through ───────────────────────────────────────
    // Cache the rendered rows so the next identical query short-circuits.
    // Skip empty result sets so a transiently-empty answer never masks
    // newly-added memories until the TTL elapses. `reranked` records whether
    // this run actually reranked, so the read side can honor rerank intent.
    //
    // Epoch guard (tachi#1435 slice 4 / #2059 codex round 2, TOCTOU-closed in
    // round 3 — see `search_memory::cache`'s module doc for the full
    // mutual-exclusion invariant): `rows` above was computed from a store
    // snapshot taken sometime after `epoch_at_read` — if a
    // save/enrichment/contradiction/auto-link committed AND invalidated in
    // the meantime, writing `rows` now would resurrect exactly the stale
    // content that invalidation was trying to clear. The recheck MUST run
    // INSIDE this `with_global_store` closure (not before it) — that closure
    // holds the same `global_rw_gate` write lock
    // `invalidate_recall_cache_after_write`'s DELETE+bump holds, so the two
    // can never interleave; checking outside the lock and only writing
    // inside it would reopen the exact race this guard exists to close.
    // Discarding is always safe: the next miss just recomputes fresh.
    // A transient provider failure must be retried on the next request.
    if let Some((key, generation_before_search)) = cache_write_context
        .filter(|_| !params.enable_rerank || rerank_policy == SearchRerankPolicy::Applied)
    {
        if !rows.is_empty() {
            match recall_cache_generation_fingerprint_with_named_project_reads(
                server,
                &params,
                project_only,
                named_project_reads.as_mut(),
            ) {
                Ok(generation_after_search)
                    if generation_after_search == generation_before_search =>
                {
                    let wrote = recall_cache_write_through(
                        server,
                        epoch_at_read,
                        &key,
                        &generation_after_search,
                        &params.query,
                        &serialized,
                        rows.len() as i64,
                        rerank_policy == SearchRerankPolicy::Applied,
                    );
                    match wrote {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::debug!(
                                "[recall_cache] discarding stale write-through for {key} — \
                                 epoch advanced (concurrent invalidation) between read and write"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                "[recall_cache] write-through failed for {key}: {error}"
                            );
                        }
                    }
                }
                Ok(_) => {
                    tracing::debug!(
                        "[recall_cache] discarding write-through for {key} because a participating database changed while rows were computed"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        "[recall_cache] discarding write-through because post-query generation validation failed: {error}"
                    );
                }
            }
        }
    }
    let visible_ids: std::collections::HashSet<&str> = rows
        .iter()
        .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str))
        .collect();
    let resource_links = resource_links
        .into_iter()
        .filter(|link| {
            parse_resource_link_id(&link.uri).is_some_and(|id| visible_ids.contains(id.as_str()))
        })
        .collect();
    render_search_response(&params.query, params.format.as_deref(), serialized)
        .map(|body| (body, resource_links))
}

fn local_reference_policy(mut params: SearchMemoryParams) -> SearchMemoryParams {
    if super::rows::literal_reference(&params) {
        params.enable_rerank = false;
    }
    params
}

fn parse_resource_link_id(uri: &str) -> Option<String> {
    crate::memory_resources::parse_resource_uri(uri).map(|reference| reference.id)
}

// After a successful abstention, reuse the embedding in one bounded,
// read-only query of the same project. Respect custom vector cutoffs.
// These rows remain provisional until a second model judgment.
async fn translation_candidates(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    source: &RecallSource,
    resource_project: Option<String>,
    vector: Option<&[f32]>,
) -> Result<Option<super::rows::StorePage>, String> {
    let (Some(han), Some(vector)) = (single_script_is_han(&params.query), vector) else {
        return Ok(None);
    };
    let config = memcore::RecallConfig::get();
    let floor = config.corroborated_vector_floor();
    let normal = config.vector_only_similarity_floor;
    if normal != memcore::RecallConfig::default().vector_only_similarity_floor || floor >= normal {
        return Ok(None);
    }
    let mut pool = super::rows::search_memory_rows_from_store(
        server,
        SearchMemoryParams {
            query_vec: Some(vector.to_vec()),
            graph_expand_hops: 0,
            multi_evidence_pack: false,
            top_k: params.normalized_top_k().min(params.candidates_per_channel),
            ..params.clone()
        },
        RecallSource {
            record_access: false,
            ..source.clone()
        },
        resource_project,
        Some(memcore::RecallConfig {
            vector_only_similarity_floor: floor,
            ..config.clone()
        }),
    )
    .await?;
    if pool.is_degraded() {
        return Ok(None);
    }
    pool.rows.retain(|row| {
        row["score"]["vector"]
            .as_f64()
            .is_some_and(|v| v >= floor && v < normal)
            && row["text"]
                .as_str()
                .is_some_and(|body| translated_body(han, body))
    });
    Ok((pool.rows.len() >= 2).then_some(pool))
}

/// Single-library public recall. A merged-cache entry cannot establish that
/// the workspace was empty, so the staged plan executes each source directly.
pub(crate) async fn search_memory_in_store(
    server: &MemoryServer,
    params: SearchMemoryParams,
    source: &RecallSource,
    resource_project: Option<String>,
    workspace_query: bool,
) -> Result<super::rows::StorePage, String> {
    let mut params = local_reference_policy(params);
    params.enable_rerank &= !source.local_only;
    let top_k = params.normalized_top_k();
    let mut search_params = params.clone();
    expand_search_params_for_rerank(&mut search_params, top_k);
    let mut page = super::rows::search_memory_rows_from_store(
        server,
        search_params,
        source.clone(),
        resource_project.clone(),
        None,
    )
    .await?;
    let mut diagnostics = params
        .include_metadata
        .then(|| search_rerank_diagnostics(&page.rows, top_k));
    let workspace = workspace_query
        && source.record_access
        && !page.is_degraded()
        && !matches!(source.store, crate::tool_params::StoreRef::LegacyGlobal);
    let (mut rows, policy) = apply_rerank(
        server,
        &params.query,
        page.rows,
        top_k,
        params.enable_rerank,
        if workspace {
            Evidence::Workspace
        } else {
            Evidence::Standard
        },
    )
    .await;
    if workspace && rows.is_empty() && policy == SearchRerankPolicy::Applied {
        if let Some(pool) = translation_candidates(
            server,
            &params,
            source,
            resource_project,
            page.query_vec.as_deref(),
        )
        .await?
        {
            diagnostics = params
                .include_metadata
                .then(|| search_rerank_diagnostics(&pool.rows, top_k));
            let (extra, result) = apply_rerank(
                server,
                &params.query,
                pool.rows,
                top_k,
                true,
                Evidence::Translation,
            )
            .await;
            if result == SearchRerankPolicy::Applied {
                rows = extra;
                page.links = pool.links;
            }
        }
    }
    // Preserve the hybrid fallback. A failed rerank cannot authorize
    // semantic replacement or abstention in the workspace facade.
    if policy == SearchRerankPolicy::Fallback {
        page.query_vec = None;
    }
    if let Some(diagnostics) = diagnostics.as_mut() {
        diagnostics["policy"] = serde_json::json!(policy.as_str());
        for row in &mut rows {
            row["rerank_diagnostics"] = diagnostics.clone();
        }
    }
    normalize_json_relevance(&mut rows);
    let visible: std::collections::HashSet<&str> = rows
        .iter()
        .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str))
        .collect();
    page.links.retain(|link| {
        parse_resource_link_id(&link.uri).is_some_and(|id| visible.contains(id.as_str()))
    });
    page.rows = rows;
    Ok(page)
}
