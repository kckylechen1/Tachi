//! HTTP memory v2 extends the frozen v1 surface after profile projection.
use crate::{memory_search_ops, MemoryServer};
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde::Deserialize;
use serde_json::{json, Value};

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
    actions.extend([json!("update"), json!("forget")]);
    props["expected_revision"] = json!({"type":"integer","minimum":1,"description":"Required for update and forget. Use the current revision from get."});
    let description = tool.description.as_deref().unwrap_or_default();
    tool.description = Some(format!("{description} Memory v2: get first. For ordinary active notes use id and expected_revision. update replaces text only. forget archives reversibly. Use storage_scope=global only for global rows. Permanent deletion is operator-only.").into());
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Update,
    Forget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    action: Action,
    id: String,
    expected_revision: i64,
    text: Option<String>,
    project: Option<String>,
    storage_scope: Option<String>,
}

pub(crate) fn call(
    server: &MemoryServer,
    mut args: rmcp::model::JsonObject,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let invalid = |msg| rmcp::ErrorData::invalid_params(msg, None);
    args.remove(crate::session_identity::PROJECT_EXPLICIT_MARKER);
    let edit: Edit = serde_json::from_value(Value::Object(args))
        .map_err(|_| invalid("Use id, expected_revision, optional project or storage_scope, and text for update only"))?;
    if edit.id.trim().is_empty() || edit.id.trim() != edit.id || edit.expected_revision < 1 {
        return Err(invalid(
            "Expected an exact id and positive expected_revision",
        ));
    }
    let (text, redactions) = match (&edit.action, edit.text) {
        (Action::Update, Some(body)) => {
            let (safe, n) =
                memory_search_ops::scrub_secrets(&memory_search_ops::scrub_think_tags(&body));
            if safe.trim().is_empty() {
                return Err(invalid("update requires non-empty text"));
            }
            (Some(safe), n)
        }
        (Action::Forget, None) => (None, 0),
        _ => return Err(invalid("Only update requires text")),
    };
    let write = |store: &mut memcore::MemoryStore| {
        if let Some(body) = text.as_deref() {
            let entry = store
                .get(&edit.id)
                .map_err(|_| "memory read failed")?
                .ok_or("active memory not found")?;
            memory_search_ops::save_memory::validate_edit(body, &entry)?;
        }
        store
            .edit_active_memory(&edit.id, edit.expected_revision, text.as_deref())
            .map_err(|e| e.to_string())
    };
    let global = match (edit.storage_scope.as_deref(), edit.project.as_deref()) {
        (Some("global"), None) => true,
        (None | Some("project"), Some(project))
            if server.session_project().as_deref() == Some(project) =>
        {
            false
        }
        _ => {
            return Err(invalid(
                "Use the bound project or explicitly select storage_scope=global",
            ))
        }
    };
    let result = if global {
        server.with_global_store_identity_checked(write)
    } else {
        server.with_named_project_store_identity_checked(edit.project.as_deref().unwrap(), write)
    };
    let revision = result.map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
    memory_search_ops::invalidate_recall_cache_after_write(server, "memory edit");
    Ok(CallToolResult::success(vec![ContentBlock::text(json!({
        "id":edit.id,"revision":revision,"archived":text.is_none(),"secret_redactions":redactions,
        "db":if global {"global"} else {"project"}
    }).to_string())]))
}
