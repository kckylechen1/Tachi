//! HTTP memory v2 extends the frozen v1 surface after profile projection.
use crate::{memory_search_ops, MemoryServer};
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde::Deserialize;
use serde_json::{json, Value};
use std::borrow::Cow;

pub(crate) fn enabled(ctx: &rmcp::service::RequestContext<rmcp::service::RoleServer>) -> bool {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.headers.get("x-tachi-memory-version"))
        .is_some_and(|v| v == "2")
}

pub(crate) fn extend_schema(tool: &mut Tool) {
    let schema = std::sync::Arc::make_mut(&mut tool.input_schema);
    let Some(props) = schema.get_mut("properties") else {
        return;
    };
    let Some(actions) = props["action"]["enum"].as_array_mut() else {
        return;
    };
    actions.extend([
        json!("update"),
        json!("forget"),
        json!("history"),
        json!("restore"),
    ]);
    props["expected_revision"] = json!({"type":"integer","minimum":1,"description":"Required for update, forget, and restore. Use the current revision from get."});
    props["target_revision"] = json!({"type":"integer","minimum":1,"description":"Optional for restore. Roll back text to a prior revision instead of only unarchiving."});
    props["reason"] = json!({"type":"string","description":"Optional audit reason recorded in memory_revisions."});
    props["limit"] = json!({"type":"integer","minimum":1,"maximum":100,"description":"Optional page size for history (default 20)."});
    props["offset"] = json!({"type":"integer","minimum":0,"description":"Optional pagination offset for history (default 0)."});
    let description = tool.description.as_deref().unwrap_or_default();
    tool.description = Some(format!("{description} Memory v2: get first. For ordinary notes use id and expected_revision. update replaces text only. forget archives reversibly. history lists prior revisions. restore unarchives or rolls back to target_revision. Use storage_scope=global only for global rows. Permanent deletion is operator-only.").into());
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Update,
    Forget,
    History,
    Restore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    action: Action,
    id: String,
    expected_revision: Option<i64>,
    text: Option<String>,
    target_revision: Option<i64>,
    reason: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    project: Option<String>,
    storage_scope: Option<String>,
}

fn invalid(message: impl Into<Cow<'static, str>>) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(message, None)
}

#[derive(Debug, PartialEq, Eq)]
enum EditTarget {
    Global,
    Project(String),
}

/// Where an edit lands, by the v1 save rule: `storage_scope` is `project` or
/// `global` (case-insensitive). `global` addresses the global store and never
/// combines with `project`; anything else addresses the session's own bound
/// project, named or not. An edit never falls back to another library.
fn edit_target(
    edit: &Edit,
    session_project: Option<String>,
) -> Result<EditTarget, Cow<'static, str>> {
    let global = match edit.storage_scope.as_deref() {
        None => false,
        Some(scope) if scope.eq_ignore_ascii_case("project") => false,
        Some(scope) if scope.eq_ignore_ascii_case("global") => true,
        Some(scope) => {
            return Err(Cow::Owned(format!(
                "Invalid storage_scope '{scope}': use project or global"
            )))
        }
    };
    if global {
        return if edit.project.is_some() {
            Err(Cow::Borrowed(
                "storage_scope=global conflicts with an explicit project; omit project for a global edit",
            ))
        } else {
            Ok(EditTarget::Global)
        };
    }
    let Some(bound) = session_project else {
        return Err(Cow::Borrowed(
            "Session is not bound to a project; explicitly select storage_scope=global",
        ));
    };
    if edit
        .project
        .as_deref()
        .is_none_or(|project| project == bound)
    {
        Ok(EditTarget::Project(bound))
    } else {
        Err(Cow::Borrowed(
            "project must be the session's bound project; edits never fall back to another library",
        ))
    }
}

fn refresh_summary_for_updated_body(
    entry: &mut memcore::MemoryEntry,
    body: &str,
    target_db: crate::DbScope,
) {
    if memory_search_ops::scrub_think_tags(&entry.text) == memory_search_ops::scrub_think_tags(body)
    {
        return;
    }
    let filed_decision = entry.category.trim().eq_ignore_ascii_case("decision")
        && !entry.path.trim().trim_matches('/').is_empty();
    let short_project_decision = target_db == crate::DbScope::Project
        && filed_decision
        && body.len() <= crate::enrichment::FULL_TEXT_EMBEDDING_BYTES
        && entry.metadata.get("auto_chunked") != Some(&json!(true));
    if short_project_decision {
        entry.summary = body.to_owned();
        if !entry.metadata.is_object() {
            entry.metadata = json!({});
        }
        let provenance = entry
            .metadata
            .as_object_mut()
            .expect("normalized metadata object")
            .entry("provenance")
            .or_insert_with(|| json!({}));
        if !provenance.is_object() {
            *provenance = json!({});
        }
        let provenance = provenance
            .as_object_mut()
            .expect("normalized provenance object");
        provenance.remove("summary_predates_body");
        provenance.insert("summary_from_body".to_string(), json!(true));
        provenance.insert("enrichment_policy".to_string(), json!("embedding_only"));
    } else {
        entry.summary.clear();
        if let Some(provenance) = entry
            .metadata
            .as_object_mut()
            .and_then(|meta| meta.get_mut("provenance"))
            .and_then(Value::as_object_mut)
        {
            provenance.remove("summary_predates_body");
            provenance.remove("summary_from_body");
            provenance.remove("enrichment_policy");
        }
    }
}

pub(crate) fn call(
    server: &MemoryServer,
    mut args: rmcp::model::JsonObject,
) -> Result<CallToolResult, rmcp::ErrorData> {
    args.remove(crate::session_identity::PROJECT_EXPLICIT_MARKER);
    let edit: Edit = serde_json::from_value(Value::Object(args)).map_err(|_| {
        invalid(
            "Use action update, forget, restore, or history with id, expected_revision for \
             update/forget/restore, text for update only, optional target_revision for restore, \
             optional reason, optional limit/offset for history, and optional project or \
             storage_scope; other keys, including the v1 scope, are rejected",
        )
    })?;
    if edit.id.trim().is_empty() || edit.id.trim() != edit.id {
        return Err(invalid("Expected an exact id"));
    }
    let target =
        edit_target(&edit, server.session_project()).map_err(|message| invalid(message))?;
    let (target_db, named_project) = match &target {
        EditTarget::Global => (crate::DbScope::Global, None),
        EditTarget::Project(project) => (crate::DbScope::Project, Some(project.clone())),
    };
    let global = target_db == crate::DbScope::Global;
    let db_label = if global { "global" } else { "project" };

    match edit.action {
        Action::History => {
            if edit.expected_revision.is_some()
                || edit.text.is_some()
                || edit.target_revision.is_some()
                || edit.reason.is_some()
            {
                return Err(invalid(
                    "history only accepts id, optional limit/offset, and optional project or storage_scope",
                ));
            }
            let limit = edit.limit.unwrap_or(20);
            if !(1..=100).contains(&limit) {
                return Err(invalid("limit must be between 1 and 100"));
            }
            let offset = edit.offset.unwrap_or(0);
            let id = edit.id.clone();
            let read = |store: &mut memcore::MemoryStore| {
                let entry = store
                    .get_with_options(&id, true)
                    .map_err(|e| e.to_string())?
                    .filter(|entry| !memcore::namespace::is_internal_only_row(entry))
                    .ok_or_else(|| "memory not found".to_string())?;
                let (revisions, total) = store
                    .list_memory_revisions(&id, limit, offset)
                    .map_err(|e| e.to_string())?;
                Ok((entry.revision, entry.archived, revisions, total))
            };
            let result = match &target {
                EditTarget::Global => server.with_global_store_read(read),
                EditTarget::Project(project) => server.with_named_project_store_read(project, read),
            };
            let (current_revision, archived, revisions, total) =
                result.map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
            let has_more = offset.saturating_add(revisions.len()) < total;
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                json!({
                    "id": edit.id,
                    "db": db_label,
                    "current_revision": current_revision,
                    "archived": archived,
                    "total": total,
                    "limit": limit,
                    "offset": offset,
                    "has_more": has_more,
                    "revisions": revisions,
                })
                .to_string(),
            )]));
        }
        Action::Restore => {
            let expected_revision = edit.expected_revision.unwrap_or(0);
            if expected_revision < 1 {
                return Err(invalid(
                    "Expected an exact id and positive expected_revision",
                ));
            }
            if edit.text.is_some() || edit.limit.is_some() || edit.offset.is_some() {
                return Err(invalid(
                    "restore accepts id, expected_revision, optional target_revision, optional reason, and optional project or storage_scope",
                ));
            }
            if let Some(target_rev) = edit.target_revision {
                if target_rev < 1 {
                    return Err(invalid("target_revision must be positive"));
                }
            }
            let reason = edit.reason.as_deref().unwrap_or("").trim().to_string();
            let mut redactions: usize = 0;
            let write = |store: &mut memcore::MemoryStore| {
                store
                    .restore_memory_with(
                        &edit.id,
                        expected_revision,
                        edit.target_revision,
                        "mcp",
                        &reason,
                        |entry, body| {
                            let (safe, n) = memory_search_ops::scrub_secrets(
                                &memory_search_ops::scrub_think_tags(body),
                            );
                            if safe.trim().is_empty() {
                                return Err(memcore::MemoryError::InvalidArg(
                                    "empty memory body".into(),
                                ));
                            }
                            redactions = n;
                            memory_search_ops::save_memory::validate_edit(&safe, entry)
                                .map_err(memcore::MemoryError::InvalidArg)?;
                            refresh_summary_for_updated_body(entry, &safe, target_db);
                            *body = safe;
                            Ok(())
                        },
                    )
                    .map_err(|e| match e {
                        memcore::MemoryError::InvalidArg(msg)
                            if msg == "update rejected by memory capture policy"
                                || msg == "invalid memory attributes" =>
                        {
                            msg
                        }
                        other => other.to_string(),
                    })
            };
            let result = match target {
                EditTarget::Global => server.with_global_store_identity_checked(write),
                EditTarget::Project(project) => {
                    server.with_named_project_store_identity_checked(&project, write)
                }
            };
            let (revision, updated_entry) =
                result.map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
            memory_search_ops::invalidate_recall_cache_after_write(server, "memory restore");
            if let Some(updated_entry) = updated_entry {
                let needs_embedding = updated_entry.vector.is_none();
                let needs_summary = updated_entry.summary.trim().is_empty()
                    && !crate::enrichment::embedding_only(&updated_entry);
                memory_search_ops::save_memory::enqueue_save_enrichment(
                    server,
                    &updated_entry,
                    needs_embedding,
                    needs_summary,
                    target_db,
                    named_project,
                    revision,
                );
            }
            let event_type = if edit.target_revision.is_some() {
                "rollback"
            } else {
                "restore"
            };
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                json!({
                    "id": edit.id,
                    "revision": revision,
                    "archived": false,
                    "event_type": event_type,
                    "restored_from_revision": edit.target_revision,
                    "secret_redactions": redactions,
                    "db": db_label,
                })
                .to_string(),
            )]));
        }
        Action::Update | Action::Forget => {}
    }

    let expected_revision = edit.expected_revision.unwrap_or(0);
    if expected_revision < 1 {
        return Err(invalid(
            "Expected an exact id and positive expected_revision",
        ));
    }
    if edit.target_revision.is_some() || edit.limit.is_some() || edit.offset.is_some() {
        return Err(invalid(
            "target_revision, limit, and offset are not valid for update or forget",
        ));
    }
    let (text, redactions) = match (&edit.action, edit.text.as_deref()) {
        (Action::Update, Some(body)) => {
            let (safe, n) =
                memory_search_ops::scrub_secrets(&memory_search_ops::scrub_think_tags(body));
            if safe.trim().is_empty() {
                return Err(invalid("update requires non-empty text"));
            }
            (Some(safe), n)
        }
        (Action::Forget, None) => (None, 0),
        _ => return Err(invalid("Only update requires text")),
    };
    let reason = edit.reason.as_deref().unwrap_or("").trim().to_string();
    let write = |store: &mut memcore::MemoryStore| {
        if let Some(body) = text.as_deref() {
            let entry = store
                .get(&edit.id)
                .map_err(|_| "memory read failed")?
                .ok_or("active memory not found")?;
            memory_search_ops::save_memory::validate_edit(body, &entry)?;
        }
        store
            .edit_active_memory_with_meta(
                &edit.id,
                expected_revision,
                text.as_deref(),
                "mcp",
                &reason,
                |entry, body| {
                    memory_search_ops::save_memory::validate_edit(body, entry)
                        .map_err(memcore::MemoryError::InvalidArg)?;
                    refresh_summary_for_updated_body(entry, body, target_db);
                    Ok(())
                },
            )
            .map_err(|e| match e {
                memcore::MemoryError::InvalidArg(msg)
                    if msg == "update rejected by memory capture policy"
                        || msg == "invalid memory attributes" =>
                {
                    msg
                }
                other => other.to_string(),
            })
    };
    let result = match target {
        EditTarget::Global => server.with_global_store_identity_checked(write),
        EditTarget::Project(project) => {
            server.with_named_project_store_identity_checked(&project, write)
        }
    };
    let (revision, updated_entry) = result.map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
    memory_search_ops::invalidate_recall_cache_after_write(server, "memory edit");
    if let Some(updated_entry) = updated_entry {
        let needs_embedding = updated_entry.vector.is_none();
        let needs_summary = updated_entry.summary.trim().is_empty()
            && !crate::enrichment::embedding_only(&updated_entry);
        memory_search_ops::save_memory::enqueue_save_enrichment(
            server,
            &updated_entry,
            needs_embedding,
            needs_summary,
            target_db,
            named_project,
            revision,
        );
    }
    Ok(CallToolResult::success(vec![ContentBlock::text(json!({
        "id":edit.id,"revision":revision,"archived":text.is_none(),"secret_redactions":redactions,
        "db":db_label
    }).to_string())]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(storage_scope: Option<&str>, project: Option<&str>) -> Edit {
        Edit {
            action: Action::Update,
            id: "note".into(),
            expected_revision: Some(1),
            text: None,
            target_revision: None,
            reason: None,
            limit: None,
            offset: None,
            project: project.map(str::to_string),
            storage_scope: storage_scope.map(str::to_string),
        }
    }

    fn refusal(edit: &Edit, session_project: Option<&str>) -> String {
        edit_target(edit, session_project.map(str::to_string))
            .expect_err("refused edit")
            .into_owned()
    }

    async fn save_note(server: &MemoryServer, id: &str, scope: &str) {
        let params = serde_json::from_value(json!({
            "action":"save", "kind":"memory", "id":id, "scope":scope,
            "path":"/scratch/edit-routing", "force":true,
            "text":"Original body of the edit routing probe note."
        }))
        .expect("wire-shaped save");
        crate::facade_memory_ops::handle_tachi_memory(server, params)
            .await
            .unwrap();
    }

    fn edit_call(server: &MemoryServer, arguments: Value) -> Result<Value, rmcp::ErrorData> {
        call(server, arguments.as_object().expect("object").clone()).map(|result| {
            let receipt = result.content[0]
                .as_text()
                .expect("text receipt")
                .text
                .clone();
            serde_json::from_str(&receipt).expect("JSON receipt")
        })
    }

    #[test]
    fn edit_target_follows_the_v1_scope_rule() {
        let bound = Some("repo".to_string());
        for spelling in ["global", "GLOBAL", "Global"] {
            assert_eq!(
                edit_target(&update(Some(spelling), None), bound.clone()),
                Ok(EditTarget::Global),
                "{spelling} must address the global store"
            );
        }
        // The session's own project is addressed with or without its name.
        for edit in [
            update(None, None),
            update(Some("project"), None),
            update(None, Some("repo")),
            update(Some("PROJECT"), Some("repo")),
        ] {
            assert_eq!(
                edit_target(&edit, bound.clone()),
                Ok(EditTarget::Project("repo".into()))
            );
        }
        // Global never combines with a project, and another project is never
        // edited.
        assert_eq!(
            refusal(&update(Some("global"), Some("repo")), bound.as_deref()),
            "storage_scope=global conflicts with an explicit project; omit project for a global edit"
        );
        assert_eq!(
            refusal(&update(None, Some("other")), bound.as_deref()),
            "project must be the session's bound project; edits never fall back to another library"
        );
        // An unbound session only has the global store, and a mistyped scope
        // names the two valid values.
        for edit in [update(None, None), update(Some("project"), None)] {
            assert_eq!(
                refusal(&edit, None),
                "Session is not bound to a project; explicitly select storage_scope=global"
            );
        }
        assert_eq!(
            refusal(&update(Some("globe"), None), bound.as_deref()),
            "Invalid storage_scope 'globe': use project or global"
        );
    }

    #[tokio::test]
    async fn edits_land_in_the_bound_project_or_the_explicit_global_store() {
        let (server, _) = crate::tests::make_server_with_project_fixture("repo");
        server.set_session_identity(None, Some("repo".to_string()), None);
        save_note(&server, "project-note", "project").await;
        save_note(&server, "global-note", "global").await;

        let receipt = edit_call(
            &server,
            json!({"action":"update","id":"project-note","expected_revision":1,
                   "text":"Corrected body of the edit routing probe note."}),
        )
        .unwrap();
        assert_eq!(receipt["db"], "project");
        assert_eq!(receipt["revision"], 2);
        let text = server
            .with_project_store_read(|store| {
                store
                    .get("project-note")
                    .map(|entry| entry.map(|entry| entry.text))
                    .map_err(|error| error.to_string())
            })
            .unwrap()
            .expect("project note stays active");
        assert_eq!(text, "Corrected body of the edit routing probe note.");
        assert!(server
            .with_global_store_read(|store| store
                .get("project-note")
                .map_err(|error| error.to_string()))
            .unwrap()
            .is_none());

        let receipt = edit_call(
            &server,
            json!({"action":"forget","id":"global-note","expected_revision":1,"storage_scope":"GLOBAL"}),
        )
        .unwrap();
        assert_eq!(receipt["db"], "global");
        assert_eq!(receipt["archived"], true);
        let archived = server
            .with_global_store_read(|store| {
                store
                    .connection()
                    .query_row(
                        "SELECT archived FROM memories WHERE id = 'global-note'",
                        [],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| error.to_string())
            })
            .unwrap();
        assert!(archived);

        let error = edit_call(
            &server,
            json!({"action":"forget","id":"project-note","expected_revision":2,"project":"other"}),
        )
        .expect_err("another project is never edited");
        assert!(error.to_string().contains("bound project"), "{error}");
        let unbound = crate::tests::make_server();
        let error = edit_call(
            &unbound,
            json!({"action":"forget","id":"global-note","expected_revision":3}),
        )
        .expect_err("an unbound session has no project to edit");
        assert!(
            error.to_string().contains("not bound to a project"),
            "{error}"
        );
    }

    #[test]
    fn edit_rejects_v1_keys_and_names_the_accepted_ones() {
        let server = crate::tests::make_server();
        let rejected = call(
            &server,
            json!({"action":"update","id":"note","expected_revision":1,"text":"body","scope":"global"})
                .as_object()
                .expect("object")
                .clone(),
        )
        .expect_err("v1 scope is not an edit key");
        assert!(
            rejected
                .to_string()
                .contains("other keys, including the v1 scope, are rejected"),
            "{rejected}"
        );
    }

    fn drain_enrichment_queue(server: &MemoryServer) -> Vec<crate::enrichment::EnrichmentItem> {
        let mut items = Vec::new();
        let mut retained = server
            .enrichment_lock()
            .retained_enrich_rx
            .lock()
            .expect("lock retained test enrichment receiver");
        let receiver = retained.as_mut().expect("test receiver retained");
        while let Ok(item) = receiver.try_recv() {
            items.push(item);
        }
        items
    }

    fn fts_hit_count(server: &MemoryServer, id: &str, token: &str) -> i64 {
        server
            .with_project_store_read(|store| {
                store
                    .connection()
                    .query_row(
                        "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH ?1 AND id = ?2",
                        rusqlite::params![token, id],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())
            })
            .unwrap()
    }

    #[tokio::test]
    async fn update_clears_stale_summary_and_reenqueues_enrichment_at_new_revision() {
        let (server, _) = crate::tests::make_server_with_project_fixture("repo");
        server.set_session_identity(None, Some("repo".to_string()), None);

        let save_ordinary = serde_json::from_value(json!({
            "action": "save",
            "kind": "memory",
            "id": "ordinary-cache",
            "scope": "project",
            "category": "fact",
            "path": "/scratch/cache",
            "text": "QuartzCache retention TTL is configured to 14 days.",
            "summary": "QuartzCache TTL 14 days",
            "force": true
        }))
        .expect("ordinary save params");
        crate::facade_memory_ops::handle_tachi_memory(&server, save_ordinary)
            .await
            .unwrap();
        let _ = drain_enrichment_queue(&server);

        let receipt = edit_call(
            &server,
            json!({
                "action": "update",
                "id": "ordinary-cache",
                "expected_revision": 1,
                "text": "QuartzCache retention TTL is configured to 90 days."
            }),
        )
        .unwrap();
        assert_eq!(receipt["revision"], 2);

        let updated = server
            .with_project_store_read(|store| {
                store
                    .get("ordinary-cache")
                    .map_err(|error| error.to_string())
            })
            .unwrap()
            .expect("ordinary note remains active");
        assert_eq!(updated.revision, 2);
        assert!(updated.summary.is_empty(), "stale summary must be cleared");
        assert!(updated.vector.is_none(), "stale vector must be cleared");
        assert_eq!(fts_hit_count(&server, "ordinary-cache", "90"), 1);
        assert_eq!(fts_hit_count(&server, "ordinary-cache", "14"), 0);

        let queued = drain_enrichment_queue(&server);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, "ordinary-cache");
        assert_eq!(queued[0].revision, 2);
        assert!(queued[0].needs_embedding);
        assert!(queued[0].needs_summary);
        assert_eq!(queued[0].target_db, crate::DbScope::Project);
        assert_eq!(queued[0].named_project.as_deref(), Some("repo"));
        assert_eq!(
            queued[0].text,
            "QuartzCache retention TTL is configured to 90 days."
        );

        let save_decision = serde_json::from_value(json!({
            "action": "save",
            "kind": "memory",
            "id": "decision-cache",
            "scope": "project",
            "category": "decision",
            "retention_policy": "durable",
            "path": "/decisions/cache",
            "text": "QuartzCache retention TTL is configured to 14 days.",
            "summary": "QuartzCache TTL 14 days",
            "force": true
        }))
        .expect("decision save params");
        crate::facade_memory_ops::handle_tachi_memory(&server, save_decision)
            .await
            .unwrap();
        let _ = drain_enrichment_queue(&server);

        let short_receipt = edit_call(
            &server,
            json!({
                "action": "update",
                "id": "decision-cache",
                "expected_revision": 1,
                "text": "QuartzCache retention TTL is configured to 90 days."
            }),
        )
        .unwrap();
        assert_eq!(short_receipt["revision"], 2);

        let short_decision = server
            .with_project_store_read(|store| {
                store
                    .get("decision-cache")
                    .map_err(|error| error.to_string())
            })
            .unwrap()
            .expect("decision note remains active");
        assert_eq!(
            short_decision.summary,
            "QuartzCache retention TTL is configured to 90 days."
        );
        assert_eq!(
            short_decision
                .metadata
                .pointer("/provenance/summary_from_body"),
            Some(&json!(true))
        );
        assert!(crate::enrichment::embedding_only(&short_decision));
        assert_eq!(fts_hit_count(&server, "decision-cache", "14"), 0);
        assert_eq!(fts_hit_count(&server, "decision-cache", "90"), 1);

        let short_queued = drain_enrichment_queue(&server);
        assert_eq!(short_queued.len(), 1);
        assert_eq!(short_queued[0].id, "decision-cache");
        assert_eq!(short_queued[0].revision, 2);
        assert!(short_queued[0].needs_embedding);
        assert!(!short_queued[0].needs_summary);

        let long_body = format!(
            "QuartzCache retention TTL is configured to 180 days. {}",
            "Context details for long decision body. ".repeat(15)
        );
        assert!(long_body.len() > crate::enrichment::FULL_TEXT_EMBEDDING_BYTES);
        let long_receipt = edit_call(
            &server,
            json!({
                "action": "update",
                "id": "decision-cache",
                "expected_revision": 2,
                "text": long_body
            }),
        )
        .unwrap();
        assert_eq!(long_receipt["revision"], 3);

        let long_decision = server
            .with_project_store_read(|store| {
                store
                    .get("decision-cache")
                    .map_err(|error| error.to_string())
            })
            .unwrap()
            .expect("long decision remains active");
        assert!(long_decision.summary.is_empty());
        assert!(!crate::enrichment::embedding_only(&long_decision));
        assert_eq!(
            long_decision
                .metadata
                .pointer("/provenance/summary_from_body"),
            None
        );

        let long_queued = drain_enrichment_queue(&server);
        assert_eq!(long_queued.len(), 1);
        assert_eq!(long_queued[0].id, "decision-cache");
        assert_eq!(long_queued[0].revision, 3);
        assert!(long_queued[0].needs_embedding);
        assert!(long_queued[0].needs_summary);

        let forget_receipt = edit_call(
            &server,
            json!({
                "action": "forget",
                "id": "ordinary-cache",
                "expected_revision": 2
            }),
        )
        .unwrap();
        assert_eq!(forget_receipt["archived"], true);
        assert!(
            drain_enrichment_queue(&server).is_empty(),
            "forget must not enqueue enrichment"
        );
    }

    #[tokio::test]
    async fn history_and_restore_support_unarchive_rollback_pagination_and_guards() {
        let (server, _) = crate::tests::make_server_with_project_fixture("repo");
        server.set_session_identity(None, Some("repo".to_string()), None);
        save_note(&server, "rev-note", "project").await;
        let _ = drain_enrichment_queue(&server);

        // Revision 1 -> 2: update text
        let r2 = edit_call(
            &server,
            json!({
                "action": "update",
                "id": "rev-note",
                "expected_revision": 1,
                "text": "Second version of the note body.",
                "reason": "fix typo"
            }),
        )
        .unwrap();
        assert_eq!(r2["revision"], 2);
        let _ = drain_enrichment_queue(&server);

        // Revision 2 -> 3: forget (soft archive)
        let r3 = edit_call(
            &server,
            json!({
                "action": "forget",
                "id": "rev-note",
                "expected_revision": 2,
                "reason": "temporarily retired"
            }),
        )
        .unwrap();
        assert_eq!(r3["revision"], 3);
        assert_eq!(r3["archived"], true);

        // History lists both transitions in descending revision order
        let hist = edit_call(
            &server,
            json!({
                "action": "history",
                "id": "rev-note",
                "limit": 1,
                "offset": 0
            }),
        )
        .unwrap();
        assert_eq!(hist["current_revision"], 3);
        assert_eq!(hist["archived"], true);
        assert_eq!(hist["total"], 2);
        assert_eq!(hist["has_more"], true);
        assert_eq!(hist["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(hist["revisions"][0]["revision"], 3);
        assert_eq!(hist["revisions"][0]["event_type"], "archive");

        // Stale expected_revision on restore fails cleanly
        let conflict = edit_call(
            &server,
            json!({
                "action": "restore",
                "id": "rev-note",
                "expected_revision": 2
            }),
        )
        .expect_err("stale revision must be rejected");
        assert!(conflict.to_string().contains("revision"), "{conflict}");

        // Revision 3 -> 4: unarchive restore
        let r4 = edit_call(
            &server,
            json!({
                "action": "restore",
                "id": "rev-note",
                "expected_revision": 3,
                "reason": "needed again"
            }),
        )
        .unwrap();
        assert_eq!(r4["revision"], 4);
        assert_eq!(r4["archived"], false);
        assert_eq!(r4["event_type"], "restore");
        let r4_queued = drain_enrichment_queue(&server);
        assert_eq!(r4_queued.len(), 1);
        assert_eq!(r4_queued[0].revision, 4);
        assert!(r4_queued[0].needs_embedding);

        // Revision 4 -> 5: rollback to revision 1
        let r5 = edit_call(
            &server,
            json!({
                "action": "restore",
                "id": "rev-note",
                "expected_revision": 4,
                "target_revision": 1,
                "reason": "back to original"
            }),
        )
        .unwrap();
        assert_eq!(r5["revision"], 5);
        assert_eq!(r5["archived"], false);
        assert_eq!(r5["event_type"], "rollback");
        assert_eq!(r5["restored_from_revision"], 1);

        let queued = drain_enrichment_queue(&server);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, "rev-note");
        assert_eq!(queued[0].revision, 5);
        assert!(queued[0].needs_embedding);

        let entry = server
            .with_project_store_read(|store| store.get("rev-note").map_err(|e| e.to_string()))
            .unwrap()
            .expect("restored note is active");
        assert_eq!(entry.revision, 5);
        assert_eq!(entry.text, "Original body of the edit routing probe note.");

        // Cross-project history and restore are refused
        let cross_hist = edit_call(
            &server,
            json!({
                "action": "history",
                "id": "rev-note",
                "project": "other"
            }),
        )
        .expect_err("cross-project history must be rejected");
        assert!(cross_hist.to_string().contains("bound project"));
    }
}
