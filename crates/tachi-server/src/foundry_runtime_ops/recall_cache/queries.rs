use super::super::helpers::dedup_strings;
use memcore::MemoryEntry;
use tachi_foundry::FoundryJobMetadata;

/// Caller queries may use the configured provider. Inferred terms must stay
/// local, since even an unlabelled tag can contain a credential fragment.
pub(super) fn supplied_queries(metadata: &serde_json::Value) -> Vec<String> {
    dedup_strings(
        recall_cache_queries_from_metadata(metadata)
            .into_iter()
            .filter(|s| !tachi_runtime_core::secret_scan::contains_secret_like(s))
            .collect(),
    )
}

fn recall_cache_queries_from_metadata(metadata: &serde_json::Value) -> Vec<String> {
    FoundryJobMetadata::new(metadata)
        .value("queries")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| {
            value
                .as_str()
                .or_else(|| value.get("query").and_then(serde_json::Value::as_str))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(super) fn local_terms(source_entries: &[MemoryEntry]) -> String {
    let topics = dedup_strings(
        source_entries
            .iter()
            .flat_map(|entry| {
                std::iter::once(entry.topic.clone())
                    .chain(entry.keywords.iter().cloned())
                    .chain(entry.entities.iter().cloned())
            })
            .collect::<Vec<_>>(),
    );
    topics
        .into_iter()
        .filter(|s| !tachi_runtime_core::secret_scan::contains_secret_like(s))
        .take(8)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_queries_ignore_secrets_duplicates_and_unrelated_fields() {
        assert_eq!(
            supplied_queries(&serde_json::json!({
                "queries":["  project policy ",{"query":"Project policy"},"-----BEGIN PRIVATE KEY-----"],
                "text":"never a query"
            })),
            vec!["project policy"]
        );
    }
}
