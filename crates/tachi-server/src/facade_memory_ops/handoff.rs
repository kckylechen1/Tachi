//! Object-addressed project briefing. A retained manifest describes the
//! caller's current view. It never selects rows or grants access to work.
use super::knowledge_context::{bounded_string, digest, is_digest};
use crate::memory_resources::{sandbox_policy_clear, verified_project_source};
use crate::memory_search_ops::{handoff_entries, HandoffObject};
use crate::shared_defs::{add_compact_references, evidence_references};
use crate::task_lifecycle::scoped_issue_handoff;
use crate::tool_params::TachiMemoryParams;
use crate::MemoryServer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const MAX_ENTRIES: usize = 12;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_WORK_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    object: HandoffObject,
    context_epoch: String,
    retained: Option<Manifest>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    context_epoch: String,
    scope: String,
    entries: BTreeMap<String, String>,
    work: String,
}

impl Request {
    fn parse(params: &TachiMemoryParams, raw: &Value) -> Result<Self, String> {
        if serde_json::to_vec(raw).map_err(|e| e.to_string())?.len() > MAX_REQUEST_BYTES {
            return Err("handoff exceeds 64 KiB".into());
        }
        let mut req: Self =
            serde_json::from_value(raw.clone()).map_err(|e| format!("invalid handoff: {e}"))?;
        req.object.normalize()?;
        if !bounded_string(&req.context_epoch, 128)
            || req.retained.as_ref().is_some_and(|m| {
                !bounded_string(&m.context_epoch, 128)
                    || !is_digest(&m.scope)
                    || !is_digest(&m.work)
                    || m.entries.len() > MAX_ENTRIES
                    || m.entries.values().any(|d| !is_digest(d))
            })
        {
            return Err("invalid handoff context_epoch or retained manifest".into());
        }
        if params.metadata.as_ref().is_some_and(|m| {
            m.get("knowledge_context").is_some() || m.get("context_symbols").is_some()
        }) || params.include_archived
            || params.include_training
            || params.include_test
            || params.include_superseded
            || params.as_of.is_some()
            || params.query.is_some()
            || params.topic.is_some()
            || params.title.is_some()
            || params.path_prefix.is_some()
            || params.conversation_scope.is_some()
            || params.domain.is_some()
            || params.category.is_some()
            || params
                .agent_role
                .as_deref()
                .is_some_and(|role| !role.trim().is_empty())
            || params
                .scope
                .as_deref()
                .is_some_and(|s| !s.eq_ignore_ascii_case("memory"))
            || !(super::wants_json(params.format.as_deref())
                || super::wants_full_format(params.format.as_deref()))
        {
            return Err("handoff requires a current project memory briefing in JSON without other queries, filters or roles".into());
        }
        Ok(req)
    }
}

fn evidence(entry: &memcore::MemoryEntry) -> Value {
    let text = entry.text.chars().take(2048).collect::<String>();
    let summary = entry.summary.chars().take(400).collect::<String>();
    let mut row = json!({
        "id": entry.id, "revision": entry.revision, "db": "project",
        "path": entry.path, "timestamp": entry.timestamp,
        "valid_from": entry.valid_from, "valid_until": entry.valid_until,
        "summary": summary, "summary_truncated": summary.len() < entry.summary.len(),
        "text": text, "text_truncated": text.len() < entry.text.len(),
    });
    add_compact_references(
        row.as_object_mut().expect("evidence object"),
        evidence_references(None, &entry.metadata),
    );
    row
}

fn selected_work(server: &MemoryServer, project: &str, object: &HandoffObject) -> Option<Value> {
    let HandoffObject::Issue(issue) = object else {
        return None;
    };
    let profile = server.active_tool_profile();
    if !tachi_hub::tool_visible(
        "tachi_task",
        profile,
        crate::server_handler::current_exposed_tool_patterns().as_deref(),
    ) || !tachi_hub::facade_action_allowed("tachi_task", Some("status"), profile)
    {
        return None;
    }
    let token = tachi_params::work_read_model::WorkKey::parse_issue_ref(issue)?.as_token();
    // The scoped reader rechecks the caller's current project claim. Never
    // invoke legacy status fallback, GitHub or the mailbox-consuming brief.
    let section = scoped_issue_handoff(server, project, issue)?;
    if section["available"] != true
        || section["scope"]["project"] != project
        || section["scope"]["selection"] != "available"
    {
        return None;
    }
    let [item] = section["items"].as_array()?.as_slice() else {
        return None;
    };
    if item["work_token"] != token {
        return None;
    }
    // read_at and the whole project's revision would make unrelated issues
    // invalidate a receipt. Use only this subject's visible state.
    let work = json!({
        "state":"available", "authority":section["authority"], "work_token":token,
        "claims":section["sources"]["work_claims"]["claims"], "flows":section["flows"],
        "status":item["status"], "board":item["board"],
        "run_receipts":item["run_receipts"], "attached_sessions":item["attached_sessions"],
        "delivery_intents":item["delivery_intents"], "github":section["sources"]["github"]["state"]
    });
    (serde_json::to_vec(&work).ok()?.len() <= MAX_WORK_BYTES).then_some(work)
}

pub(super) fn read(
    server: &MemoryServer,
    params: &TachiMemoryParams,
    raw: &Value,
) -> Result<String, String> {
    let request = Request::parse(params, raw)?;
    let project = server
        .session_project()
        .ok_or("handoff requires a bound project")?;
    let requested_project = match params.project.as_deref() {
        Some(raw_project) => {
            let trimmed = raw_project.trim();
            if trimmed.is_empty() {
                return Err("project name cannot be empty".into());
            }
            if std::path::Path::new(trimmed).is_absolute() {
                Some(
                    server
                        .resolve_existing_workspace_project(trimmed)
                        .map_err(|_| {
                            "handoff unavailable for this project or sandbox".to_string()
                        })?,
                )
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };
    if requested_project.as_ref().is_some_and(|p| p != &project) || !sandbox_policy_clear(server)? {
        return Err("handoff unavailable for this project or sandbox".into());
    }
    let limit = params.top_k.clamp(1, MAX_ENTRIES);
    let config = server.routing_config().get();
    let (source, mut entries) =
        server.with_named_project_store_read_identity_checked(&project, |store| {
            let source = verified_project_source(server, &project, store)
                .ok_or("handoff project unavailable")?;
            let entries = handoff_entries(store, &project, &request.object, limit + 1, &config)?;
            Ok((source, entries))
        })?;
    let more = entries.len() > limit;
    entries.truncate(limit);
    let work = selected_work(server, &project, &request.object)
        .unwrap_or_else(|| json!({"state":"unavailable"}));
    if !sandbox_policy_clear(server)? || server.session_project().as_ref() != Some(&project) {
        return Err("handoff project unavailable".into());
    }
    let scope = digest(&json!({
        "protocol":"handoff_v1", "project":project, "source":source, "object":request.object,
        "actor":server.work_claim_connection().map(|(id, _, admission)| (id, admission)),
    }));
    let held = request
        .retained
        .as_ref()
        .filter(|m| m.context_epoch == request.context_epoch && m.scope == scope);
    let mut manifest = Manifest {
        context_epoch: request.context_epoch,
        scope,
        entries: BTreeMap::new(),
        work: digest(&work),
    };
    let mut changes = Vec::new();
    for entry in entries {
        let row = evidence(&entry);
        let hash = digest(&row);
        if held.and_then(|m| m.entries.get(&entry.id)) != Some(&hash) {
            changes.push(row);
        }
        manifest.entries.insert(entry.id, hash);
    }
    let mut out = json!({
        "protocol":"handoff_v1", "project":project, "object":request.object,
        "mode":if held.is_some() {"delta"} else {"snapshot"},
        "more":more, "memories":changes, "manifest":manifest,
    });
    if held.is_none_or(|m| m.work != manifest.work) {
        out["work"] = work;
    }
    super::json_string(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_view_rechecks_content_binding_and_policy() {
        let project = "handoff-evidence";
        let (server, _) = crate::tests::make_server_with_project_fixture(project);
        server.set_session_identity(None, Some(project.into()), None);
        let mut entry = crate::tests::make_entry("handoff-read");
        entry.path = "/memory/decision".into();
        entry.entities = vec!["Archive::seal".into()];
        server
            .with_named_project_store(project, |store| {
                store.upsert(&entry).map_err(|e| e.to_string())
            })
            .unwrap();
        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action":"briefing", "project":project,
        }))
        .unwrap();
        let mut req = json!({"object":{"symbol":"Archive::seal"},"context_epoch":"live"});
        let snapshot: Value = serde_json::from_str(&read(&server, &params, &req).unwrap()).unwrap();
        assert_eq!(snapshot["memories"][0]["id"], entry.id);
        req["retained"] = snapshot["manifest"].clone();
        // A changed projection must invalidate a receipt even at the same revision.
        server
            .with_named_project_store(project, |store| {
                store
                    .connection()
                    .execute(
                        "UPDATE memories SET summary = 'sealed' WHERE id = ?1",
                        [&entry.id],
                    )
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        let delta: Value = serde_json::from_str(&read(&server, &params, &req).unwrap()).unwrap();
        assert_eq!(delta["mode"], "delta");
        assert_eq!(delta["memories"][0]["summary"], "sealed");
        assert_eq!(
            delta["memories"][0]["revision"],
            snapshot["memories"][0]["revision"]
        );

        server.set_session_identity(None, Some("different".into()), None);
        assert!(read(&server, &params, &req).is_err());
        server.set_session_identity(None, Some(project.into()), None);
        server
            .with_global_store(|store| {
                store
                    .set_sandbox_rule("code-review", "/memory/**", "deny")
                    .map_err(|e| e.to_string())
            })
            .unwrap();
        assert!(read(&server, &params, &req).is_err());
    }

    #[tokio::test]
    async fn handoff_with_workspace_directory_reports_unbound_before_alias_check_and_accepts_bound_root(
    ) {
        let (server, _home) = crate::tests::make_server_with_temp_home();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("handoff-dir-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let canonical = server
            .resolve_or_register_workspace_root(repo.to_str().unwrap())
            .unwrap();
        let mut entry = crate::tests::make_entry("handoff-dir-entry");
        entry.path = "/memory/decision".into();
        entry.entities = vec!["Handoff::dir_probe".into()];
        server
            .with_named_project_store(&canonical, |store| {
                store.upsert(&entry).map_err(|e| e.to_string())
            })
            .unwrap();

        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action": "briefing",
            "project": repo,
            "metadata": {
                "handoff": {
                    "object": {"symbol": "Handoff::dir_probe"},
                    "context_epoch": "ep-1"
                }
            }
        }))
        .unwrap();

        let unbound_err = crate::facade_memory_ops::handle_tachi_memory(&server, params.clone())
            .await
            .expect_err("unbound handoff must fail");
        assert_eq!(unbound_err, "handoff requires a bound project");

        server.set_session_identity(None, Some(canonical), None);
        let raw = crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .expect("bound handoff with matching checkout path should succeed");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["memories"][0]["id"], "handoff-dir-entry");
    }
}
