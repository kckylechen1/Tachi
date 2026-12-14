use super::{json, MemoryServer, TachiCompleteParams, Value};
use crate::{memory_resources, DbScope};
use memcore::MemoryStore;
use std::collections::{HashMap, HashSet};

struct Citation {
    id: String,
    unqualified: bool,
    sources: HashSet<String>,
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
        // One lookup per ID, retaining every distinct source constraint.
        let index = *positions.entry(id.clone()).or_insert_with(|| {
            citations.push(Citation {
                id,
                unqualified: false,
                sources: HashSet::new(),
            });
            citations.len() - 1
        });
        if let Some(source) = fingerprint {
            citations[index].sources.insert(source);
        } else {
            citations[index].unqualified = true;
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

fn same_eval(store: &MemoryStore, current: &str, previous: &str) -> Result<bool, String> {
    let get = |id| store.get(id).map_err(|error| error.to_string());
    Ok(matches!((get(current)?, get(previous)?), (Some(a), Some(b))
        if memcore::is_eval_entry(&a) && memcore::is_eval_entry(&b) && a.text == b.text))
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
    if save["saved"] == false
        || save["status"] == "duplicate"
        || save["near_duplicate_merged"] == true
    {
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
    let allow_global = global_only || !scope.trim().eq_ignore_ascii_case("project");
    // Durable eval rows are not merged. A candidate alone is heuristic;
    // require identical persisted eval text before suppressing anonymous retries.
    if let Some(previous) = save["near_duplicate_of"]
        .as_str()
        .filter(|_| params.task_id.is_none() && params.dispatch_id.is_none())
    {
        let compare = |store: &mut MemoryStore| same_eval(store, eval_id, previous);
        let replay = if let Some(project) = named {
            server.with_named_project_store_read(project, compare)
        } else {
            server.with_store_for_scope_read(resolved, compare)
        };
        match replay {
            Ok(true) => return skip("duplicate_completion_eval"),
            Ok(false) => {}
            Err(error) => {
                return json!({
                    "status": "failed", "requested_count": requested, "marked_count": 0,
                    "marked_ids": [], "not_found_count": 0, "ineligible_count": 0, "errors": [error],
                })
            }
        }
    }
    // Prefer a real global URI over a colliding, unqualified project ID.
    // Unknown fingerprints must not suppress a separate plain citation.
    if !global_only
        && allow_global
        && pending
            .iter()
            .any(|c| c.unqualified && !c.sources.is_empty())
    {
        match server.with_global_store_read(|store| Ok(fingerprint(store))) {
            Ok(Some(source)) => {
                for citation in &mut pending {
                    if citation.sources.contains(&source) {
                        citation.unqualified = false;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => errors.push(error),
        }
    }
    for global in [false, true] {
        if pending.is_empty() || (!global && global_only) || (global && !allow_global) {
            continue;
        }
        let visit = |store: &mut MemoryStore| {
            let source = std::cell::LazyCell::new(|| fingerprint(store));
            let mut eligible = Vec::new();
            pending.retain(|citation| {
                if !citation.unqualified
                    && !source
                        .as_ref()
                        .is_some_and(|fp| citation.sources.contains(fp))
                {
                    return true;
                }
                // An archived project row must still shadow a colliding global ID.
                match store.get_with_options(&citation.id, true) {
                    Ok(None) => return true,
                    Ok(Some(entry))
                        if memory_resources::is_ordinary_active_entry_at(&entry, now)
                            && memcore::types::MemoryCategory::normalize(&entry.category)
                                != "sticky"
                            && !memcore::path_in_namespace(
                                &memcore::path_router::normalize_path(&entry.path),
                                "/sticky",
                            ) =>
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
