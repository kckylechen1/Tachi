use crate::shared_defs::{slim_entry, slim_entry_with_enrichment};
use crate::tool_params::{ArchiveMemoryParams, GetMemoryParams, ListMemoriesParams};
use crate::{DbScope, MemoryServer};
use memcore::MemoryEntry;
use serde_json::json;
use std::collections::HashMap;

/// tachi#1561 (L1/L3): `get` is an id-addressed read surface and carried no
/// namespace filter at all — any internal bookkeeping row (wiki `_log`,
/// reserved `wiki-rem:` operation drafts, recall-cache rows, anchors) came
/// back with its full body as long as the caller knew the id.
///
/// The rejection reuses [`memcore::is_internal_only_row`] — deliberately
/// **not** [`memcore::is_namespace_search_noise`], which `search` filters
/// candidates through. That predicate is scoped to "should this row surface
/// in an unaddressed listing/search", so at `path_prefix = None` it also
/// drops kanban cards, handoff notes, and continuity-projection rows — the
/// owner's own content, not internal bookkeeping — because an id-addressed
/// `get` has no `path_prefix` to opt back in with. Applying it here would
/// make "fetch the kanban card whose id I already have" indistinguishable
/// from a leak. `is_internal_only_row` covers only rows the store's own
/// storage layer produced (Wiki REM drafts, the Wiki operation log, the
/// recall-rerank cache, anchor plumbing) — never something a caller who
/// already holds the id should be denied.
///
/// A rejected row is dropped, **not** reported: the caller sees the ordinary
/// per-store miss and, at the end of the chain, the ordinary miss shape
/// (`error: "Memory not found"`, `found: false`, `reason: "not_found"`). No new
/// error kind, and no way to tell "absent" from "present but withheld".
fn readable_entry(entry: Option<MemoryEntry>) -> Option<MemoryEntry> {
    entry.filter(|entry| !memcore::is_internal_only_row(entry))
}

/// tachi#2125: when `as_of` is set, an id hit outside the validity window is a
/// clear miss (history preserved — without `as_of`, get stays a plain id fetch).
fn entry_outside_as_of_window(entry: &MemoryEntry, as_of: Option<&str>) -> bool {
    let Some(as_of) = as_of.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    !memcore::temporal_normalize::entry_valid_at(
        &entry.valid_from,
        entry.valid_until.as_deref(),
        &entry.timestamp,
        as_of,
    )
}

fn outside_validity_miss(entry: &MemoryEntry, as_of: &str) -> Result<String, String> {
    serde_json::to_string(&json!({
        "error": "Memory not found",
        "reason": "outside_validity_window",
        "found": false,
        "valid_at_as_of": false,
        "id": entry.id,
        "as_of": as_of,
        "valid_from": if entry.valid_from.trim().is_empty() {
            serde_json::Value::Null
        } else {
            json!(entry.valid_from)
        },
        "valid_until": entry.valid_until,
    }))
    .map_err(|e| format!("Failed to serialize: {}", e))
}

pub(crate) async fn handle_get_memory(
    server: &MemoryServer,
    params: GetMemoryParams,
) -> Result<String, String> {
    // Check named project DB first, then default project DB
    if let Some(ref project_name) = params.project {
        let project_entry = server.with_named_project_store_read(project_name, |store| {
            store
                .get_with_options(&params.id, params.include_archived)
                .map_err(|e| {
                    format!(
                        "Failed to get memory from project '{}': {}",
                        project_name, e
                    )
                })
        })?;

        if let Some(entry) = readable_entry(project_entry) {
            if entry_outside_as_of_window(&entry, params.as_of.as_deref()) {
                return outside_validity_miss(&entry, params.as_of.as_deref().unwrap_or(""));
            }
            return serde_json::to_string(&slim_entry_with_enrichment(
                server,
                &entry,
                DbScope::Project,
                Some(project_name.as_str()),
            )?)
            .map_err(|e| format!("Failed to serialize: {}", e));
        }
    } else if server.has_project_db() {
        let project_entry = server.with_project_store_read(|store| {
            store
                .get_with_options(&params.id, params.include_archived)
                .map_err(|e| format!("Failed to get memory from project DB: {}", e))
        })?;

        if let Some(entry) = readable_entry(project_entry) {
            if entry_outside_as_of_window(&entry, params.as_of.as_deref()) {
                return outside_validity_miss(&entry, params.as_of.as_deref().unwrap_or(""));
            }
            return serde_json::to_string(&slim_entry_with_enrichment(
                server,
                &entry,
                DbScope::Project,
                None,
            )?)
            .map_err(|e| format!("Failed to serialize: {}", e));
        }
    }

    if params.project.is_none() {
        if let Some(project_name) = crate::memory_search_ops::resolve_workspace_named_project() {
            if crate::memory_search_ops::named_project_db_exists(server, &project_name) {
                let project_entry =
                    server.with_named_project_store_read(&project_name, |store| {
                        store
                            .get_with_options(&params.id, params.include_archived)
                            .map_err(|e| {
                                format!(
                                    "Failed to get memory from named project '{}': {}",
                                    project_name, e
                                )
                            })
                    })?;

                if let Some(entry) = readable_entry(project_entry) {
                    if entry_outside_as_of_window(&entry, params.as_of.as_deref()) {
                        return outside_validity_miss(
                            &entry,
                            params.as_of.as_deref().unwrap_or(""),
                        );
                    }
                    return serde_json::to_string(&slim_entry_with_enrichment(
                        server,
                        &entry,
                        DbScope::Project,
                        Some(project_name.as_str()),
                    )?)
                    .map_err(|e| format!("Failed to serialize: {}", e));
                }
            }
        }
    }

    let global_entry = server.with_global_store_read(|store| {
        store
            .get_with_options(&params.id, params.include_archived)
            .map_err(|e| format!("Failed to get memory from global DB: {}", e))
    })?;

    match readable_entry(global_entry) {
        Some(entry) => {
            if entry_outside_as_of_window(&entry, params.as_of.as_deref()) {
                return outside_validity_miss(&entry, params.as_of.as_deref().unwrap_or(""));
            }
            serde_json::to_string(&slim_entry_with_enrichment(
                server,
                &entry,
                DbScope::Global,
                None,
            )?)
            .map_err(|e| format!("Failed to serialize: {}", e))
        }
        // tachi#2241: same miss shape as the `as_of` window miss (`found:false` +
        // `reason`), additive over the legacy `error` field. A withheld
        // (internal-only) row lands here too and is byte-identical to absent.
        None => serde_json::to_string(&json!({
            "error": "Memory not found",
            "found": false,
            "reason": "not_found",
        }))
        .map_err(|e| format!("Failed to serialize: {}", e)),
    }
}

pub(crate) async fn handle_list_memories(
    server: &MemoryServer,
    params: ListMemoriesParams,
) -> Result<String, String> {
    memcore::validate_iso_date_range(params.after.as_deref(), params.before.as_deref())
        .map_err(|e| e.to_string())?;
    let limit = crate::clamp_facade_top_k(params.limit);
    let offset = params.offset;
    let filter = memcore::MemoryListFilter {
        category: params.category.clone(),
        tags: params.tags.clone(),
        tag_match: params.tag_match.map(Into::into).unwrap_or_default(),
        after: params.after.clone(),
        before: params.before.clone(),
        offset: 0,
        domain: params.domain.clone(),
    };
    let sandbox_rules = match params
        .agent_role
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty())
    {
        Some(role) => Some((
            role.to_string(),
            server.with_global_store_read(|store| {
                store
                    .list_sandbox_rules_for_role(role)
                    .map_err(|e| format!("sandbox rules load failed for role '{role}': {e}"))
            })?,
        )),
        None => None,
    };

    let visible = |store: &memcore::MemoryStore| {
        store.list_visible_by_path_filtered(
            &params.path_prefix,
            usize::MAX,
            params.include_archived,
            &filter,
        )
    };
    let global_entries = server.with_global_store_read(|store| {
        visible(store).map_err(|e| format!("Failed to list memories from global DB: {e}"))
    })?;
    let project_entries = if let Some(project_name) = &params.project {
        server.with_named_project_store_read(project_name, |store| {
            visible(store)
                .map_err(|e| format!("Failed to list memories from project '{project_name}': {e}"))
        })?
    } else if server.has_project_db() {
        server.with_project_store_read(|store| {
            visible(store).map_err(|e| format!("Failed to list memories from project DB: {e}"))
        })?
    } else {
        Vec::new()
    };
    // Stable sorting retains global-before-project precedence on equal timestamps.
    let mut combined_entries: Vec<_> = global_entries
        .into_iter()
        .map(|entry| (entry, DbScope::Global))
        .chain(
            project_entries
                .into_iter()
                .map(|entry| (entry, DbScope::Project)),
        )
        .collect();
    if let Some((role, rules)) = sandbox_rules.as_ref() {
        combined_entries.retain(|(entry, _)| {
            memcore::db::evaluate_sandbox_access(rules, role, &entry.path, "read").0
        });
    }
    combined_entries.sort_by(|a, b| b.0.timestamp.cmp(&a.0.timestamp));

    let total = combined_entries.len();
    let page: Vec<_> = combined_entries
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect();
    let has_more = offset.saturating_add(page.len()) < total;
    let rows: Vec<serde_json::Value> = page
        .iter()
        .map(|(e, db_scope)| slim_entry(e, *db_scope))
        .collect();
    serde_json::to_string(&json!({
        "rows": rows,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    }))
    .map_err(|e| format!("Failed to serialize: {}", e))
}

pub(crate) async fn handle_memory_stats(server: &MemoryServer) -> Result<String, String> {
    let global_stats = server.with_global_store_read(|store| {
        store
            .stats(false)
            .map_err(|e| format!("Failed to get global stats: {}", e))
    })?;

    let project_stats = if server.has_project_db() {
        Some(server.with_project_store_read(|store| {
            store
                .stats(false)
                .map_err(|e| format!("Failed to get project stats: {}", e))
        })?)
    } else {
        None
    };

    let mut total = global_stats.total;
    let mut by_scope: HashMap<String, u64> = global_stats.by_scope.clone();
    let mut by_category: HashMap<String, u64> = global_stats.by_category.clone();
    let mut by_root_path: HashMap<String, u64> = global_stats.by_root_path.clone();

    if let Some(ref project_stats) = project_stats {
        total += project_stats.total;

        for (k, v) in &project_stats.by_scope {
            *by_scope.entry(k.clone()).or_insert(0) += v;
        }
        for (k, v) in &project_stats.by_category {
            *by_category.entry(k.clone()).or_insert(0) += v;
        }
        for (k, v) in &project_stats.by_root_path {
            *by_root_path.entry(k.clone()).or_insert(0) += v;
        }
    }

    let mut databases = serde_json::Map::new();
    let global_db_path = server.global_db_path_buf();
    let project_db_path = server.project_db_path_buf();
    databases.insert(
        "global".into(),
        json!({
            "path": global_db_path.display().to_string(),
            "vec_available": server.global_vec_available(),
            "total": global_stats.total,
            "by_scope": global_stats.by_scope,
            "by_category": global_stats.by_category,
        }),
    );
    if let Some(ref ps) = project_stats {
        databases.insert(
            "project".into(),
            json!({
                "path": project_db_path.as_ref().map(|p| p.display().to_string()),
                "vec_available": server.project_vec_available(),
                "total": ps.total,
                "by_scope": ps.by_scope,
                "by_category": ps.by_category,
            }),
        );
    }

    serde_json::to_string(&json!({
        "total": total,
        "by_scope": by_scope,
        "by_category": by_category,
        "by_root_path": by_root_path,
        "databases": databases,
    }))
    .map_err(|e| format!("Failed to serialize: {}", e))
}

pub(crate) async fn handle_archive_memory(
    server: &MemoryServer,
    params: ArchiveMemoryParams,
) -> Result<String, String> {
    if let Some(ref project_name) = params.project {
        let project_archived = server.with_named_project_store(project_name, |store| {
            store
                .archive_memory(&params.id)
                .map_err(|e| format!("Archive failed in project '{}': {}", project_name, e))
        })?;
        if project_archived {
            // #1413 concern 1: an archive changes what a subsequent (default
            // non-archived) search surfaces; bust the shared (global) recall
            // cache AFTER the store commit returned — never inside the
            // `with_named_project_store` closure above (the invalidator
            // re-takes the global write gate via `with_global_store`).
            let _ = crate::memory_search_ops::invalidate_recall_cache_after_write(
                server,
                "archive_memory",
            );
            return serde_json::to_string(&json!({
                "archived": true,
                "db": "project",
                "project": project_name,
                "id": params.id,
            }))
            .map_err(|e| format!("Failed to serialize: {}", e));
        }

        let global_archived = server.with_global_store(|store| {
            store
                .archive_memory(&params.id)
                .map_err(|e| format!("Archive failed in global DB: {}", e))
        })?;
        if global_archived {
            // #1413 concern 1: invalidate after the global store commit
            // (never inside the closure above).
            let _ = crate::memory_search_ops::invalidate_recall_cache_after_write(
                server,
                "archive_memory",
            );
        }
        return serde_json::to_string(&json!({
            "archived": global_archived,
            "db": if global_archived { "global" } else { "not_found" },
            "project": project_name,
            "id": params.id,
        }))
        .map_err(|e| format!("Failed to serialize: {}", e));
    }

    if server.has_project_db() {
        let archived = server.with_project_store(|store| {
            store
                .archive_memory(&params.id)
                .map_err(|e| format!("Archive failed: {}", e))
        })?;
        if archived {
            // #1413 concern 1: invalidate after the project-store commit
            // (never inside the `with_project_store` closure above).
            let _ = crate::memory_search_ops::invalidate_recall_cache_after_write(
                server,
                "archive_memory",
            );
            return serde_json::to_string(
                &json!({ "archived": true, "db": "project", "id": params.id }),
            )
            .map_err(|e| format!("Failed to serialize: {}", e));
        }
    }

    let archived = server.with_global_store(|store| {
        store
            .archive_memory(&params.id)
            .map_err(|e| format!("Archive failed: {}", e))
    })?;
    if archived {
        // #1413 concern 1: invalidate after the global store commit (never
        // inside the closure above — it would recurse on `global_rw_gate`).
        let _ =
            crate::memory_search_ops::invalidate_recall_cache_after_write(server, "archive_memory");
    }

    serde_json::to_string(&json!({
        "archived": archived,
        "db": if archived { "global" } else { "not_found" },
        "id": params.id,
    }))
    .map_err(|e| format!("Failed to serialize: {}", e))
}
