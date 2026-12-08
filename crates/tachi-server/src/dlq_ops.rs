use crate::server_state::MemoryServer;
use crate::shared_defs::prune_expired_dead_letters;
use crate::tool_params::DlqListParams;
use serde_json::json;

pub(crate) async fn handle_dlq_list(
    server: &MemoryServer,
    params: DlqListParams,
) -> Result<String, String> {
    let limit = params.limit.unwrap_or(50).min(200);
    let now = jiff::Timestamp::now();

    let mut dlq = server.dead_letters_lock();
    prune_expired_dead_letters(&mut dlq, now);

    let entries: Vec<serde_json::Value> = dlq
        .iter()
        .filter(|dl| {
            if let Some(ref filter) = params.status_filter {
                dl.status == *filter
            } else {
                true
            }
        })
        .rev()
        .take(limit)
        .map(|dl| {
            json!({
                "id": dl.id,
                "tool_name": dl.tool_name,
                "error": dl.error,
                "error_category": dl.error_category,
                "timestamp": dl.timestamp,
                "retry_count": dl.retry_count,
                "max_retries": dl.max_retries,
                "status": dl.status,
            })
        })
        .collect();

    let total = dlq.len();
    drop(dlq);

    serde_json::to_string(&json!({
        "total": total,
        "returned": entries.len(),
        "entries": entries,
    }))
    .map_err(|e| format!("serialize: {e}"))
}
