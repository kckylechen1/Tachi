use crate::{DbScope, MemoryServer};
use memcore::MemoryEntry;

fn should_enqueue_enrichment(_entry: &MemoryEntry) -> bool {
    true
}

fn enrichment_work_pending(
    entry: &MemoryEntry,
    needs_embedding: bool,
    needs_summary: bool,
) -> bool {
    needs_embedding
        || needs_summary
        || crate::enrichment::needs_metadata_enrichment(entry)
        || crate::enrichment::needs_keyword_enrichment(entry)
}

pub(in crate::memory_search_ops::save_memory) fn enqueue_save_enrichment(
    server: &MemoryServer,
    entry: &MemoryEntry,
    needs_embedding: bool,
    needs_summary: bool,
    target_db: DbScope,
    named_project: Option<String>,
    enrichment_revision: i64,
) -> bool {
    if !enrichment_work_pending(entry, needs_embedding, needs_summary)
        || !should_enqueue_enrichment(entry)
    {
        return false;
    }

    let item = crate::enrichment::build_enrichment_item(
        entry,
        needs_embedding,
        needs_summary,
        target_db,
        named_project.clone(),
        None,
        None,
        None,
        enrichment_revision,
    );
    let needs_keyword = item.needs_keyword_enrichment;
    // Write pending BEFORE enqueue so a fast worker's terminal status cannot be
    // overwritten by a late pending stamp (#943). The pending write is also
    // conditional (only None/pending → pending) as belt-and-suspenders.
    if needs_keyword {
        mark_keyword_enrichment_pending(
            server,
            &entry.id,
            target_db,
            named_project.as_deref(),
            enrichment_revision,
        );
    }
    let enqueued = server.enqueue_enrichment(item);
    if !enqueued && needs_summary {
        record_summary_queue_failure(
            server,
            &entry.id,
            target_db,
            named_project.as_deref(),
            enrichment_revision,
        );
    }
    enqueued
}

const SUMMARY_QUEUE_FAILURE_CODE: &str = "summary_enrichment_queue_unavailable";
const SUMMARY_QUEUE_FAILURE_MESSAGE: &str =
    "summary enrichment could not be queued; retry when the enrichment worker is available";

fn record_summary_queue_failure(
    server: &MemoryServer,
    id: &str,
    target_db: DbScope,
    named_project: Option<&str>,
    expected_revision: i64,
) {
    let record = |store: &mut memcore::MemoryStore| {
        store
            .record_enrichment_failure_if_revision(
                id,
                "summary",
                &format!("{SUMMARY_QUEUE_FAILURE_CODE}: {SUMMARY_QUEUE_FAILURE_MESSAGE}"),
                expected_revision,
            )
            .map_err(|error| format!("record save summary queue failure: {error}"))
    };
    let result = match named_project {
        Some(project_name) => server.with_named_project_store(project_name, record),
        None => server.with_store_for_scope(target_db, record),
    };
    match result {
        Ok(true) => {}
        Ok(false) => tracing::debug!(
            entry_id = id,
            expected_revision,
            "save summary queue failure not recorded because entry revision advanced"
        ),
        Err(error) => tracing::warn!(
            error = %error,
            entry_id = id,
            "failed to record save summary queue failure"
        ),
    }
}

fn mark_keyword_enrichment_pending(
    server: &MemoryServer,
    id: &str,
    target_db: DbScope,
    named_project: Option<&str>,
    revision: i64,
) {
    let action = |store: &mut memcore::MemoryStore| {
        store
            .set_keyword_enrichment_status_if_revision(id, "pending", revision)
            .map_err(|e| format!("set keywords_status=pending: {e}"))
    };
    let res = match named_project {
        Some(name) => server.with_named_project_store(name, action),
        None => server.with_store_for_scope(target_db, action),
    };
    if let Err(err) = res {
        tracing::warn!("[enrichment] failed to mark keywords_status=pending for {id}: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_entry(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            path: "/test".into(),
            summary: text[..text.len().min(30)].into(),
            text: text.into(),
            importance: 0.7,
            timestamp: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".into(),
            topic: "".into(),
            keywords: vec![],
            persons: vec![],
            entities: vec![],
            location: "".into(),
            source: "test".into(),
            scope: "general".into(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            metadata: json!({}),
            vector: None,
            retention_policy: None,
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        }
    }

    #[tokio::test]
    async fn short_write_patch_preserves_authored_summary_but_cites_the_new_body() {
        let (server, _db) = crate::tests::make_server_with_project_fixture("short-write-patch");
        let id = "policy-update";
        let call = |request: serde_json::Value| {
            crate::facade_memory_ops::handle_tachi_memory(
                &server,
                serde_json::from_value(request).unwrap(),
            )
        };
        let first = call(
            json!({"action":"save","id":id,"category":"Decision","scope":"project",
            "format":"json","path":"/decisions/stocktake","text":"REDWOOD_STOCKTAKE_2026 audit occurs Saturday.",
            "summary":"Redwood Saturday","force":true}),
        )
        .await
        .unwrap();
        let first: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(first["enrichment"]["metadata_pending"], false);
        server
            .with_project_store(|store| {
                store
                    .record_enrichment_failure(id, "metadata", "auth_failed: 401")
                    .unwrap();
                Ok(())
            })
            .unwrap();
        call(
            json!({"action":"save","id":id,"scope":"project","format":"json",
            "text":"REDWOOD_STOCKTAKE_2026 audit now occurs Wednesday.","force":true}),
        )
        .await
        .unwrap();
        server
            .with_project_store(|store| {
                let row = store.get(id).unwrap().unwrap();
                assert_eq!(row.summary, "Redwood Saturday");
                assert_eq!(
                    row.metadata
                        .pointer("/enrichment/retired_failure/failed_stage"),
                    Some(&json!("metadata"))
                );
                assert_ne!(
                    row.metadata.pointer("/enrichment/status"),
                    Some(&json!("failed"))
                );
                Ok(())
            })
            .unwrap();
        let evidence =
            call(json!({"action":"ask","query":"REDWOOD_STOCKTAKE_2026","include_test":true,"scope":"project","format":"json","enable_rerank":false}))
                .await
                .unwrap();
        assert!(
            evidence.contains("Wednesday") && !evidence.contains("Saturday"),
            "{evidence}"
        );
    }

    #[tokio::test]
    async fn filed_short_project_writes_keep_only_embedding_work_through_recovery() {
        let (server, _project_db) = crate::tests::make_server_with_project_fixture("short-writes");
        for request in [
            json!({"action":"save", "category":"decision", "scope":"project", "format":"json",
                "path":"/decisions/redwood/stocktake", "text":"红杉仓盘点改为周三，取代周六。",
                "force":true}),
            json!({"action":"checkpoint", "scope":"project", "format":"json",
                "text":"Verified the receipt. The remaining task is the import check.",
                "summary":"Import check pending."}),
        ] {
            let raw = crate::facade_memory_ops::handle_tachi_memory(
                &server,
                serde_json::from_value(request.clone()).unwrap(),
            )
            .await
            .unwrap();
            let receipt: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let pending = &receipt["enrichment"];
            assert_eq!(pending["summary_pending"], false, "{raw}");
            assert_eq!(pending["metadata_pending"], false, "{raw}");
            assert_eq!(pending["embedding_pending"], true, "{raw}");
            let id = receipt["id"].as_str().unwrap();
            server
                .with_project_store(|store| {
                    let row = store.get(id).unwrap().unwrap();
                    assert_eq!(
                        row.summary,
                        request["summary"].as_str().unwrap_or(&row.text)
                    );
                    assert!(row.text.contains(request["text"].as_str().unwrap()));
                    assert!(row.metadata.pointer("/enrichment/invocations").is_none());
                    assert!(!store
                        .entries_missing_summaries()
                        .unwrap()
                        .iter()
                        .any(|r| r.0 == id));
                    assert!(!store
                        .entries_missing_metadata()
                        .unwrap()
                        .iter()
                        .any(|r| r.id == id));
                    store
                        .record_enrichment_failure(id, "embedding", "auth_failed: 401")
                        .unwrap();
                    let retries = store.claim_auth_failed_enrichment_retries(10).unwrap();
                    let retry = retries.iter().find(|r| r.id == id).unwrap();
                    assert!(retry.embedding_only && retry.needs_embedding);
                    assert!(!retry.needs_summary && !retry.needs_metadata);
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn short_write_policy_disables_even_opted_in_keyword_expansion() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _flag = crate::test_support::EnvRestore::set(
            crate::enrichment::WRITE_ENRICH_KEYWORDS_ENV,
            "true",
        );
        let mut entry = test_entry("short-write", "A short filed decision.");
        assert!(crate::enrichment::needs_keyword_enrichment(&entry));
        entry.metadata = json!({"provenance":{"enrichment_policy":"embedding_only"}});
        let item = crate::enrichment::build_enrichment_item(
            &entry,
            true,
            true,
            DbScope::Project,
            None,
            None,
            None,
            None,
            1,
        );
        assert!(item.needs_embedding);
        assert!(!item.needs_summary && !item.needs_metadata && !item.needs_keyword_enrichment);
        assert!(!enrichment_work_pending(&entry, false, false));
    }

    #[test]
    fn should_enqueue_enrichment_always_true() {
        let e = test_entry("enr-1", "test");
        assert!(should_enqueue_enrichment(&e));
    }

    #[test]
    fn enrichment_work_pending_when_metadata_missing() {
        // Hold the global env lock and force flag-off so a parallel flag-on
        // test cannot make keyword enrichment look pending.
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _flag =
            crate::test_support::EnvRestore::remove(crate::enrichment::WRITE_ENRICH_KEYWORDS_ENV);

        let mut e = test_entry("enr-2", "test");
        e.summary = "ready".into();
        e.vector = Some(vec![0.1; 64]);
        e.keywords = vec![];
        e.entities = vec![];
        assert!(enrichment_work_pending(&e, false, false));

        e.keywords = vec!["tag".into()];
        e.entities = vec!["entity".into()];
        // Flag off → no keyword enrichment work once metadata is present.
        assert!(!enrichment_work_pending(&e, false, false));
    }

    #[test]
    fn enrichment_work_pending_when_keyword_flag_on() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _flag = crate::test_support::EnvRestore::set(
            crate::enrichment::WRITE_ENRICH_KEYWORDS_ENV,
            "true",
        );
        let mut e = test_entry("enr-kw", "bilingual keyword probe");
        e.summary = "ready".into();
        e.vector = Some(vec![0.1; 64]);
        e.keywords = vec!["tag".into()];
        e.entities = vec!["entity".into()];
        assert!(
            enrichment_work_pending(&e, false, false),
            "flag-on must enqueue write-side keyword enrichment even when metadata present"
        );

        e.metadata = json!({"enrichment": {"keywords_status": "enriched"}});
        assert!(
            !enrichment_work_pending(&e, false, false),
            "already-enriched keyword status must not re-enqueue"
        );
    }

    #[test]
    fn should_enqueue_enrichment_high_importance_legacy() {
        let mut e = test_entry("enr-1", "test");
        e.importance = 0.5;
        assert!(should_enqueue_enrichment(&e));
    }
}
