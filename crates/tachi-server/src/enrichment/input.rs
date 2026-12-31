use super::EnrichmentItem;

const DOCUMENT_CHARS: usize = 8000;

pub(super) fn embedding_input_for_item(
    item: &EnrichmentItem,
    generated_summary: Option<&str>,
    keywords: Option<&[String]>,
    entities: Option<&[String]>,
) -> String {
    // Mirror update_enrichment_checked without consuming its raw field/receipt pair.
    let generated = generated_summary
        .map(memcore::noise::scrub_think_tags)
        .filter(|s| !s.is_empty());
    embedding_input(
        &item.text,
        generated.as_deref().unwrap_or(&item.summary),
        keywords
            .filter(|values| !values.is_empty())
            .unwrap_or(&item.keywords),
        entities
            .filter(|values| !values.is_empty())
            .unwrap_or(&item.entities),
        item.auto_chunked,
        item.summary_predates_body && generated.is_none(),
    )
}

pub(crate) fn embedding_input(
    text: &str,
    summary: &str,
    keywords: &[String],
    entities: &[String],
    auto_chunked: bool,
    summary_predates_body: bool,
) -> String {
    let text = text.trim();
    let summary = summary.trim();
    if summary_predates_body {
        return scrub_document(text);
    }
    if text.len() <= super::FULL_TEXT_EMBEDDING_BYTES {
        // Preserve the legacy tiny-body byte threshold, never replace child facts.
        if text.len() < 10 && !summary.is_empty() && (!auto_chunked || text.is_empty()) {
            return scrub_document(summary);
        }
        return scrub_document(text);
    }

    let condensed = format!(
        "{summary}\n{}\n{}",
        keywords.join(", "),
        entities.join(", ")
    );
    let context = condensed.trim();
    if context.is_empty() {
        scrub_document(text)
    } else if auto_chunked {
        scrub_document(&format!("{text}\n{context}"))
    } else {
        scrub_document(context)
    }
}

fn scrub_document(input: &str) -> String {
    // A cut through a credential can prevent recognition by the secret scanner.
    let mut safe = crate::memory_search_ops::scrub_secrets(input).0;
    if let Some((end, _)) = safe.char_indices().nth(DOCUMENT_CHARS) {
        safe.truncate(end);
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(entry: &memcore::MemoryEntry) -> EnrichmentItem {
        crate::enrichment::build_enrichment_item(
            entry,
            true,
            false,
            crate::DbScope::Global,
            None,
            None,
            None,
            None,
            entry.revision,
        )
    }

    #[test]
    fn utf8_byte_boundary_and_generated_fields_follow_the_current_body() {
        let mut entry = crate::tests::make_entry("unicode");
        entry.text = format!("{}ab", "界".repeat(166));
        assert_eq!(entry.text.len(), 500);
        entry.summary = "old summary".into();
        entry.keywords = vec!["old keyword".into()];
        let item = queued(&entry);
        assert_eq!(
            embedding_input_for_item(&item, None, None, None),
            entry.text
        );
        entry.text.push('c');
        assert_eq!(
            embedding_input_for_item(&queued(&entry), None, None, None),
            "old summary\nold keyword"
        );
        entry.metadata = serde_json::json!({"provenance":{"summary_predates_body":true}});
        let item = queued(&entry);
        assert_eq!(
            embedding_input_for_item(&item, Some(" "), None, None),
            item.text
        );
        assert_eq!(
            embedding_input_for_item(
                &item,
                Some("new summary"),
                Some(&["new keyword".into()]),
                Some(&["new entity".into()])
            ),
            "new summary\nnew keyword\nnew entity"
        );
    }

    #[test]
    fn generated_summary_embeds_only_content_accepted_by_storage() {
        let mut entry = crate::tests::make_entry("generated");
        entry.text = "TTL=3d".into();
        let draft = "<think>private draft</think>";
        let mixed = "<think>private draft</think> current";
        assert_eq!(
            embedding_input_for_item(&queued(&entry), Some(draft), None, None),
            "TTL=3d"
        );
        assert_eq!(
            embedding_input_for_item(&queued(&entry), Some(mixed), None, None),
            "current"
        );

        entry.text = "long body ".repeat(60);
        entry.summary = "old".into();
        entry.keywords = vec!["tag".into()];
        entry.entities = vec!["entity".into()];
        assert_eq!(
            embedding_input_for_item(&queued(&entry), Some(draft), Some(&[]), Some(&[])),
            "old\ntag\nentity"
        );
        entry.metadata = serde_json::json!({"provenance":{"summary_predates_body":true}});
        let item = queued(&entry);
        assert_eq!(
            embedding_input_for_item(&item, Some(draft), None, None),
            entry.text.trim()
        );
        assert_eq!(
            embedding_input_for_item(&item, Some(mixed), None, None),
            "current\ntag\nentity"
        );
    }

    #[test]
    fn long_body_fallback_scrubs_credentials_across_the_unicode_cutoff() {
        let body = format!(
            "{} AKIAIOSFODNN7EXAMPLE {}",
            "界".repeat(7991),
            "尾".repeat(30)
        );
        let input = embedding_input(&body, "", &[], &[], false, false);
        assert_eq!(input.chars().count(), 8000);
        assert!(!input.contains("AKIA"));
    }

    #[test]
    fn legacy_chunk_keeps_child_facts_on_enqueue_and_retry() {
        for (id, marker, chunk) in [
            ("numeric", serde_json::json!(1), true),
            ("string", serde_json::json!("1"), false),
        ] {
            let mut entry = crate::tests::make_entry(id);
            entry.source = "manual".into();
            entry.text = "子".repeat(501);
            entry.summary = "parent".into();
            entry.metadata = serde_json::json!({"auto_chunked": marker});
            let input = embedding_input_for_item(&queued(&entry), None, None, None);
            assert_eq!(input.starts_with(&entry.text), chunk);
            let mut store = memcore::MemoryStore::open_in_memory().unwrap();
            store.upsert(&entry).unwrap();
            store
                .record_enrichment_failure(id, "embedding", "auth_failed: 401")
                .unwrap();
            let retries = store.claim_auth_failed_enrichment_retries(1).unwrap();
            assert_eq!(retries[0].id, id);
            assert_eq!(retries[0].auto_chunked, chunk);
        }
    }

    #[test]
    fn evidence_repair_ordinary_long_records_keep_condensed_input() {
        let mut entry = crate::tests::make_entry("ordinary-long");
        entry.text = "ordinary source ".repeat(10000);
        entry.summary = "short summary".into();
        entry.keywords = vec!["tag".into()];
        entry.entities = vec![];
        let item = queued(&entry);
        assert!(!item.auto_chunked);
        assert_eq!(
            embedding_input_for_item(&item, None, None, None),
            "short summary\ntag"
        );
        assert_eq!(
            embedding_input_for_item(&item, Some("generated summary"), None, None),
            "generated summary\ntag"
        );
    }
    #[test]
    fn evidence_repair_shared_summary_keeps_distinct_chunk_facts_in_embedding() {
        let mut entry = crate::tests::make_entry("embedding-chunk");
        entry.summary = "Shared parent summary".into();
        entry.metadata = serde_json::json!({"auto_chunked": true});
        entry.keywords = vec!["shared".into()];
        let mut inputs = Vec::new();
        for unique in ["bluewater", "redmountain"] {
            entry.text = format!("{} {unique}", "shared words ".repeat(150));
            let item = queued(&entry);
            let input = embedding_input_for_item(&item, None, None, None);
            assert!(input.contains(unique));
            assert!(input.contains("Shared parent summary"));
            assert!(input.starts_with(&entry.text));
            inputs.push(input);
        }
        assert_ne!(inputs[0], inputs[1]);
    }
}
