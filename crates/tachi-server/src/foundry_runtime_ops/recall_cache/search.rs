use crate::foundry_runtime_ops::FoundryMaintenanceItem;
use crate::memory_search_ops::search_memory_rows;
use crate::server_state::MemoryServer;
use crate::shared_defs::{apply_aggregate_evidence_budget, slim_search_result};
use crate::tool_params::SearchMemoryParams;

pub(in crate::foundry_runtime_ops::recall_cache) async fn search_rows_for_recall_cache(
    server: &MemoryServer,
    item: &FoundryMaintenanceItem,
    local_only: bool,
    mut params: SearchMemoryParams,
) -> Result<Vec<serde_json::Value>, String> {
    if item.background.is_some() || item.db_path.is_some() {
        // Direct store work bypasses the internal row search's noise gate.
        if crate::memory_search_ops::literal_reference(&params) {
            return Ok(Vec::new());
        }
        // #926: mirror the main search path — a failed query embedding falls
        // back to lexical-only and the rows carry the machine-readable marker.
        let mut embed_degraded: Option<String> = None;
        if !local_only && params.query_vec.is_none() {
            let (scrubbed_query, _) = crate::memory_search_ops::scrub_secrets(&params.query);
            match server.llm.embed_voyage(&scrubbed_query, "query").await {
                Ok(query_vec) => params.query_vec = Some(query_vec),
                Err(e) => {
                    embed_degraded = Some(crate::memory_search_ops::recall_short_reason(&e));
                    tracing::warn!(
                        "[recall-rerank-cache] path-db query embedding failed, falling back to lexical-only search: {e}"
                    );
                }
            }
        }
        return item
            .run_store_work(server, move |server, item| {
                super::super::maintenance::with_foundry_store_read(server, item, |store| {
                    let opts = params.to_search_options(store.vec_available);
                    let mut rows = store
                        .search(&params.query, Some(opts))
                        .map_err(|e| format!("Search failed in foundry DB: {e}"))?;
                    crate::memory_search_ops::checkpoint_freshness::annotate_search_results(
                        store, &params, &mut rows,
                    )?;
                    let mut slim_rows: Vec<serde_json::Value> = rows
                        .into_iter()
                        .map(|row| {
                            let mut slim =
                                slim_search_result(&row, item.target_db, params.include_metadata);
                            if let Some(reason) = embed_degraded.as_deref() {
                                crate::memory_search_ops::attach_lexical_only_marker(
                                    &mut slim, reason,
                                );
                            }
                            slim
                        })
                        .collect();
                    apply_aggregate_evidence_budget(&mut slim_rows);
                    Ok(slim_rows)
                })
            })
            .await;
    }

    if local_only {
        return Ok(Vec::new());
    }
    search_memory_rows(server, params, false).await
}
