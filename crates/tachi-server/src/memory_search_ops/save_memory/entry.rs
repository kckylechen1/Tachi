use crate::tool_params::SaveMemoryParams;
use crate::{DbScope, MemoryServer};
use memcore::MemoryEntry;
use serde_json::json;

pub(in crate::memory_search_ops::save_memory) fn build_save_entry(
    server: &MemoryServer,
    params: SaveMemoryParams,
    safe_text: String,
    id: String,
    timestamp: String,
    valid_from: String,
    target_db: DbScope,
    existing: Option<&MemoryEntry>,
) -> Result<MemoryEntry, String> {
    let is_patch = params.id.is_some() && existing.is_some();
    let requested_scope = params.scope;
    let path = patch_string_field(
        is_patch,
        existing.map(|entry| entry.path.as_str()),
        params.path,
        |value| value.trim().is_empty() || value.trim() == "/",
    );
    let category = patch_string_field(
        is_patch,
        existing.map(|entry| entry.category.as_str()),
        params.category,
        |value| value.trim().is_empty() || value.trim() == "fact",
    );
    let topic = patch_string_field(
        is_patch,
        existing.map(|entry| entry.topic.as_str()),
        params.topic,
        |value| value.trim().is_empty(),
    );
    let summary_omitted = params.summary.trim().is_empty();
    let mut summary = patch_string_field(
        is_patch,
        existing.map(|entry| entry.summary.as_str()),
        params.summary,
        |value| value.trim().is_empty(),
    );
    let importance = if is_patch && (params.importance - 0.7).abs() < f64::EPSILON {
        existing
            .map(|entry| entry.importance)
            .unwrap_or(params.importance)
    } else {
        params.importance
    };
    let requested_domain = params.domain;
    let domain = if is_patch && requested_domain.is_none() {
        existing.and_then(|entry| entry.domain.clone())
    } else {
        resolve_save_domain(requested_domain, &path, &category)
    };
    let requested_retention = params.retention_policy;
    let retention_policy = if is_patch && requested_retention.is_none() {
        existing.and_then(|entry| entry.retention_policy.clone())
    } else {
        resolve_save_retention_policy(requested_retention, &path, &category)
    };
    let requested_valid_from = params.valid_from.clone();
    let final_valid_from = if is_patch
        && requested_valid_from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none()
    {
        existing
            .map(|entry| entry.valid_from.clone())
            .unwrap_or(valid_from)
    } else {
        valid_from
    };
    let valid_until = if is_patch
        && params
            .valid_until
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none()
    {
        existing.and_then(|entry| entry.valid_until.clone())
    } else {
        params.valid_until.clone()
    };
    let mut incoming_metadata = params.metadata.unwrap_or_else(|| json!({}));
    if is_patch {
        incoming_metadata =
            merge_patch_metadata(existing.map(|entry| &entry.metadata), incoming_metadata);
    }
    let mut metadata = crate::provenance::inject_provenance(
        server,
        incoming_metadata,
        "save_memory",
        "memory_write",
        Some(requested_scope.as_str()),
        target_db,
        json!({
            "path": path,
            "category": category,
            "topic": topic,
        }),
    );
    // Never inherit a body fallback as the summary for a different body.
    if summary_omitted
        && existing.is_some_and(|old| {
            old.metadata.pointer("/provenance/summary_from_body") == Some(&json!(true))
                && old.summary == old.text
        })
    {
        summary.clear();
    }
    // PATCH keeps unspecified fields for get. Do not cite an earlier body's
    // summary as evidence for the replacement until the host supplies one.
    if is_patch
        && summary_omitted
        && !summary.is_empty()
        && existing.is_some_and(|old| {
            old.text != safe_text
                || old.metadata.pointer("/provenance/summary_predates_body") == Some(&json!(true))
        })
    {
        metadata["provenance"]["summary_predates_body"] = json!(true);
    }
    let filed_decision = category.trim().eq_ignore_ascii_case("decision")
        && !path.trim().trim_matches('/').is_empty();
    let dated_checkpoint = category.trim().eq_ignore_ascii_case("experience")
        && crate::memory_search_ops::checkpoint_freshness::checkpoint_date(&path).is_some();
    if target_db == DbScope::Project
        && (filed_decision || dated_checkpoint)
        && safe_text.len() <= crate::enrichment::FULL_TEXT_EMBEDDING_BYTES
        && metadata.get("auto_chunked") != Some(&json!(true))
    {
        if summary.trim().is_empty() {
            summary.clone_from(&safe_text);
            metadata["provenance"]["summary_from_body"] = json!(true);
        }
        metadata["provenance"]["enrichment_policy"] = json!("embedding_only");
        if let Some(state) = metadata
            .get_mut("enrichment")
            .and_then(serde_json::Value::as_object_mut)
        {
            if matches!(
                state
                    .get("failed_stage")
                    .and_then(serde_json::Value::as_str),
                Some("metadata" | "summary" | "keywords")
            ) {
                // Retain the failure history without keeping a retired retry alive.
                let mut retired = serde_json::Map::new();
                for key in [
                    "failed_stage",
                    "last_error",
                    "last_failure_at",
                    "retry",
                    "status",
                ] {
                    if let Some(value) = state.remove(key) {
                        retired.insert(key.to_owned(), value);
                    }
                }
                state.insert("retired_failure".into(), retired.into());
                if state
                    .get("keywords_status")
                    .and_then(serde_json::Value::as_str)
                    == Some("failed")
                {
                    state.insert("keywords_status".into(), json!("skipped"));
                }
            }
        }
        if metadata
            .pointer("/enrichment/keywords_status")
            .and_then(serde_json::Value::as_str)
            == Some("pending")
        {
            metadata["enrichment"]["keywords_status"] = json!("skipped");
        }
    }
    // Restamp caller provenance, then preserve any trusted historical receipt
    // from the stored row. Public metadata cannot supply a model receipt.
    if let Some(existing_invocation) = trusted_existing_model_invocation(existing) {
        attach_trusted_existing_model_invocation(&mut metadata, existing_invocation)?;
    }
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("force".to_string(), serde_json::Value::Bool(params.force));
        if !params.location.trim().is_empty() {
            obj.insert(
                "legacy_location".to_string(),
                serde_json::Value::String(params.location.trim().to_string()),
            );
        }
    }
    let tier = metadata
        .get("tier")
        .and_then(serde_json::Value::as_str)
        .filter(|value| matches!(*value, "raw" | "consolidated" | "pattern"))
        .unwrap_or("raw")
        .to_string();

    let mut entities = if is_patch && params.entities.is_empty() && params.persons.is_empty() {
        existing
            .map(|entry| entry.entities.clone())
            .unwrap_or_default()
    } else {
        params.entities
    };
    memcore::types::fold_person_names_into_entities(&mut entities, params.persons);
    let keywords = if is_patch && params.keywords.is_empty() {
        existing
            .map(|entry| entry.keywords.clone())
            .unwrap_or_default()
    } else {
        params.keywords
    };

    Ok(MemoryEntry {
        id,
        path,
        summary,
        text: safe_text,
        importance: importance.clamp(0.0, 1.0),
        timestamp,
        valid_from: final_valid_from,
        valid_until,
        category,
        topic,
        keywords,
        persons: Vec::new(),
        entities,
        location: String::new(),
        source: "mcp".to_string(),
        scope: requested_scope,
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata,
        vector: params.vector,
        retention_policy,
        domain,
        recall_count: 0,
        query_diversity: 0,
        tier,
    })
}

fn trusted_existing_model_invocation(existing: Option<&MemoryEntry>) -> Option<serde_json::Value> {
    existing.and_then(|entry| crate::provenance::trusted_existing_model_invocation(&entry.metadata))
}

fn attach_trusted_existing_model_invocation(
    metadata: &mut serde_json::Value,
    invocation: serde_json::Value,
) -> Result<(), String> {
    let metadata_obj = metadata
        .as_object_mut()
        .ok_or_else(|| "trusted model invocation metadata must be a JSON object".to_string())?;
    let provenance = metadata_obj
        .entry("provenance")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| "trusted model invocation provenance must be a JSON object".to_string())?;
    provenance.insert("model_invocation".to_string(), invocation);
    Ok(())
}

fn patch_string_field(
    is_patch: bool,
    existing: Option<&str>,
    incoming: String,
    is_default_or_empty: impl Fn(&str) -> bool,
) -> String {
    if is_patch && is_default_or_empty(&incoming) {
        existing.map(str::to_string).unwrap_or(incoming)
    } else {
        incoming
    }
}

fn merge_patch_metadata(
    existing: Option<&serde_json::Value>,
    incoming: serde_json::Value,
) -> serde_json::Value {
    let mut merged = existing
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    if let serde_json::Value::Object(incoming_obj) = incoming {
        for (key, value) in incoming_obj {
            merged.insert(key, value);
        }
    }
    serde_json::Value::Object(merged)
}

/// `pub(super)`: also used by `write_affinity`'s pre-write domain
/// classification (#1041 S1) so the affinity gate checks the SAME resolved
/// domain that will end up on the entry, instead of re-deriving its own
/// classification.
pub(super) fn resolve_save_domain(
    requested_domain: Option<String>,
    path: &str,
    category: &str,
) -> Option<String> {
    if let Some(target) = crate::memory_row_defaults::repair_target(
        requested_domain.as_deref(),
        path,
        category,
        "mcp",
    ) {
        return Some(target);
    }
    requested_domain
        .map(|domain| domain.trim().to_string())
        .filter(|domain| !domain.is_empty())
}

fn resolve_save_retention_policy(
    requested_retention: Option<String>,
    path: &str,
    category: &str,
) -> Option<String> {
    if let Some(retention) = requested_retention
        .map(|retention| retention.trim().to_ascii_lowercase())
        .filter(|retention| !retention.is_empty())
    {
        return Some(retention);
    }
    Some(crate::memory_row_defaults::default_retention_for_row(path, category, "mcp").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_save_domain_matches_r9_repair_targets() {
        assert_eq!(
            resolve_save_domain(None, "/scratch/sigil/fix", "decision"),
            Some("scratch".to_string())
        );
        assert_eq!(
            resolve_save_domain(Some("ProjectAlpha".to_string()), "/project/example", "fact"),
            Some("projectalpha".to_string())
        );
        assert_eq!(
            resolve_save_domain(Some("/notes/raw".to_string()), "/notes/today", "note"),
            Some("notes".to_string())
        );
        assert_eq!(
            resolve_save_domain(Some("coding".to_string()), "/scratch/sigil", "fact"),
            Some("coding".to_string())
        );
    }

    #[test]
    fn resolve_save_retention_policy_matches_r2_backfill_targets() {
        assert_eq!(
            resolve_save_retention_policy(None, "/scratch/sigil/fix", "fact"),
            Some("durable".to_string())
        );
        assert_eq!(
            resolve_save_retention_policy(None, "/scratch/sigil/decision", "decision"),
            Some("permanent".to_string())
        );
        assert_eq!(
            resolve_save_retention_policy(None, "/handoff/worker", "fact"),
            Some("pinned".to_string())
        );
        assert_eq!(
            resolve_save_retention_policy(None, "/ghost/run", "fact"),
            Some("ephemeral".to_string())
        );
        assert_eq!(
            resolve_save_retention_policy(Some("Permanent".to_string()), "/scratch", "fact"),
            Some("permanent".to_string())
        );
    }
}
