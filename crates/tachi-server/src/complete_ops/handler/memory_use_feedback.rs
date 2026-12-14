use super::{json, MemoryServer, TachiCompleteParams, Value};
use crate::{memory_resources, DbScope};
use memcore::MemoryStore;
use std::collections::HashMap;

struct Citation {
    id: String,
    expected_source_fingerprint: Option<String>,
}

fn memory_use_refs_from_strings(refs: &[String]) -> Vec<Citation> {
    let mut positions = HashMap::<String, usize>::new();
    let mut citations = Vec::<Citation>::new();
    for raw in refs {
        let trimmed = raw.trim();
        let (id, fingerprint) = if let Some(uri) = memory_resources::parse_resource_uri(trimmed) {
            (uri.id, Some(uri.source_fingerprint))
        } else {
            let Some((prefix, id)) = trimmed.split_once(':') else {
                continue;
            };
            let id = id.trim();
            if !(prefix.eq_ignore_ascii_case("memory") || prefix.eq_ignore_ascii_case("memory_id"))
                || id.is_empty()
                || id.len() > 512
                || id
                    .bytes()
                    .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            {
                continue;
            }
            (id.to_owned(), None)
        };
        if let Some(&index) = positions.get(&id) {
            if citations[index].expected_source_fingerprint.is_none() {
                citations[index].expected_source_fingerprint = fingerprint;
            }
        } else {
            positions.insert(id.clone(), citations.len());
            citations.push(Citation {
                id,
                expected_source_fingerprint: fingerprint,
            });
        }
    }
    citations
}

pub(super) struct Verification {
    pub success: bool,
    pub independent: bool,
}

fn fingerprint(store: &MemoryStore) -> Option<String> {
    let path = std::path::Path::new(store.connection().path()?);
    memory_resources::source_fingerprint(path, store.opened_physical_db_identity()?)
}

pub(super) fn record(
    server: &MemoryServer,
    params: &TachiCompleteParams,
    refs: &[String],
    eval_id: &str,
    save: &Value,
    dispatch: &Value,
    verification: Verification,
) -> Value {
    let mut pending = memory_use_refs_from_strings(refs);
    pending.retain(|citation| citation.id != eval_id);
    let requested = pending.len();
    if requested == 0 {
        return json!("skipped (no memory refs in evidence_refs)");
    }
    let skip = |reason: &str| {
        json!({
            "status": "skipped", "reason": reason, "requested_count": requested, "marked_count": 0
        })
    };
    if save["saved"] == false || save["status"] == "duplicate" {
        return skip("duplicate_completion_eval");
    }
    if dispatch.get("replayed").and_then(Value::as_bool) == Some(true) {
        return skip("duplicate_dispatch_completion");
    }
    if !verification.success {
        return skip("non_success_outcome");
    }
    if !verification.independent {
        return skip("unverified_completion");
    }

    let scope = params.scope.as_deref().unwrap_or("");
    let (resolved, _) = server.resolve_write_scope(scope);
    let named = params
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let global_only = named.is_none() && resolved == DbScope::Global;
    let now = jiff::Timestamp::now();
    let at = memcore::time_compat::rfc3339_compat(now);
    let mut marked = Vec::new();
    let mut ineligible = 0;
    let mut errors = Vec::new();
    for global in [false, true] {
        if pending.is_empty()
            || (!global && global_only)
            || (global && !global_only && scope.trim().eq_ignore_ascii_case("project"))
        {
            continue;
        }
        let visit = |store: &mut MemoryStore| {
            let source = std::cell::LazyCell::new(|| fingerprint(store));
            let mut eligible = Vec::new();
            pending.retain(|citation| {
                if let Some(expected) = &citation.expected_source_fingerprint {
                    if source.as_ref() != Some(expected) {
                        return true;
                    }
                }
                // An archived project row must still shadow a colliding global ID.
                match store.get_with_options(&citation.id, true) {
                    Ok(None) => return true,
                    Ok(Some(entry))
                        if memory_resources::is_ordinary_active_entry_at(&entry, now) =>
                    {
                        eligible.push(citation.id.clone());
                    }
                    Ok(Some(_)) => ineligible += 1,
                    Err(error) => errors.push(error.to_string()),
                }
                false
            });
            if !eligible.is_empty() {
                match memcore::db::record_memory_use(store.connection(), &eligible, &at) {
                    Ok(n) if n == eligible.len() => marked.extend(eligible),
                    Ok(n) => errors.push(format!(
                        "marked {n} of {} eligible memories",
                        eligible.len()
                    )),
                    Err(error) => errors.push(error.to_string()),
                }
            }
            Ok(())
        };
        let result = if global {
            server.with_global_store(visit)
        } else if let Some(project) = named {
            server.with_named_project_store(project, visit)
        } else {
            server.with_store_for_scope(DbScope::Project, visit)
        };
        if let Err(error) = result {
            errors.push(error);
            pending.clear(); // An unavailable project store is not a confirmed miss.
            break;
        }
    }
    let status = if errors.is_empty() {
        "saved"
    } else if marked.is_empty() {
        "failed"
    } else {
        "partial"
    };
    json!({
        "status": status, "requested_count": requested, "marked_count": marked.len(),
        "marked_ids": marked, "not_found_count": pending.len(),
        "ineligible_count": ineligible, "errors": errors,
    })
}
