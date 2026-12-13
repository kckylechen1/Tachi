//! Business logic for the `tachi_memory` facade tool.
//!
//! Extracted from `tools.rs` (Stage 4 of large-rust-files refactor) to keep
//! the `#[tool]` wrapper thin. The wrapper in `impl MemoryServer` simply
//! delegates to [`handle_tachi_memory`].

mod briefing_ops;
mod checkpoint_ops;
pub(crate) mod consolidate_ops;
mod current_work_anchor;
mod evidence_format;
mod handoff;
mod knowledge_context;
mod readiness_ops;

use crate::facade_save_ops::finalize_tachi_save_response;
use crate::facade_save_ops::handle_tachi_save;
use crate::tool_params::*;
use crate::MemoryServer;
pub(crate) use evidence_format::format_extract_result;
pub(crate) use evidence_format::json_string;
use evidence_format::parse_json_or_empty;
pub(crate) use evidence_format::{
    shape_complete_response, shape_save_facade_response, wants_full_format, wants_json,
};
use serde_json::json;

fn json_search_section(name: String, value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(rows) => json!({ "name": name, "rows": rows }),
        serde_json::Value::Object(mut skipped)
            if skipped
                .get("skipped_reason")
                .and_then(serde_json::Value::as_str)
                .is_some() =>
        {
            skipped.insert("name".to_string(), json!(name));
            serde_json::Value::Object(skipped)
        }
        serde_json::Value::String(message) => json!({
            "name": name,
            "rows": [],
            "error": {
                "kind": "search_failure",
                "message": message,
            },
        }),
        other => json!({
            "name": name,
            "rows": [],
            "error": {
                "kind": "invalid_search_section",
                "message": format!("search section returned unexpected value: {other}"),
            },
        }),
    }
}

pub(crate) async fn handle_tachi_memory(
    server: &MemoryServer,
    mut params: TachiMemoryParams,
) -> Result<String, String> {
    params.normalize_scopes()?;
    let action = params.action.to_ascii_lowercase();
    if action == "ask" && params.synthesize {
        return Err("action='ask' returns evidence only; synthesize=true is retired. Omit synthesize and compose the answer in the host harness.".to_string());
    }
    let context_symbols = params.retrieval_context_symbols()?;
    if should_forward_facade_read(&action) {
        if let Some(body) =
            crate::cli_client::maybe_forward_server_read(server, "tachi_memory", &params).await?
        {
            return Ok(body);
        }
    }

    match action.as_str() {
        "search" => {
            let query = params
                .query
                .clone()
                .ok_or_else(|| "query is required when action='search'".to_string())?;
            let top_k = crate::clamp_facade_top_k(params.top_k);
            let search_params = TachiSearchParams {
                conversation_scope: params.conversation_scope.clone(),
                auto_conversation_scope: params.auto_conversation_scope,
                multi_evidence_pack: params.multi_evidence_pack,
                query,
                scope: params.scope.clone().unwrap_or_else(|| "all".to_string()),
                top_k,
                path_prefix: params.path_prefix.clone(),
                project: params.project.clone(),
                read_library: params.read_library,
                project_explicit: params.project_explicit,
                domain: params.domain.clone(),
                file_context: params.file_context.clone(),
                error_context: params.error_context.clone(),
                context_symbols,
                agent_role: params.agent_role.clone(),
                category: params.category.clone(),
                include_archived: params.include_archived,
                include_training: params.include_training,
                enable_rerank: params.enable_rerank,
                as_of: params.as_of.clone(),
                include_superseded: params.include_superseded,
                include_test: params.include_test,
            };
            if wants_json(params.format.as_deref()) || wants_full_format(params.format.as_deref()) {
                let (sections, scope_remapped, scope, _) =
                    crate::facade_search_ops::collect_tachi_search_sections_detailed(
                        server,
                        &search_params,
                        None,
                        wants_full_format(params.format.as_deref()),
                    )
                    .await;
                let sections = sections
                    .into_iter()
                    .map(|(name, rows)| json_search_section(name, rows))
                    .collect::<Vec<_>>();
                let binding = crate::memory_search_ops::library_binding_receipt(
                    server,
                    search_params.project.as_deref(),
                );
                // A binding receipt is a diagnostic, not a result. This
                // workspace never enables serde_json's `preserve_order`, so a
                // response `Map` is a `BTreeMap` and `"binding"` sorts ahead
                // of `"sections"` by key name alone — an unconditional
                // 15-line receipt therefore buried the answer to every
                // successful search under a wall of paths. Keep the one-line
                // provenance summary always, and attach the full receipt only
                // when it is load-bearing:
                //   * the receipt itself has news (warned posture / unscoped
                //     global-only) — `binding_receipt_is_notable`,
                //   * `scope` was not honored as asked, or
                //   * nothing came back at all, which is the exact "there is
                //     no memory" moment the #898 receipts were built for.
                let empty_results = sections.iter().all(|section| {
                    section
                        .get("rows")
                        .and_then(serde_json::Value::as_array)
                        .is_none_or(|rows| rows.is_empty())
                });
                let incomplete = sections
                    .iter()
                    .any(|section| section.get("error").is_some());
                let mut response = serde_json::Map::new();
                response.insert(
                    "status".to_string(),
                    json!(if incomplete { "partial" } else { "completed" }),
                );
                if crate::memory_search_ops::project_recall_missing(
                    server,
                    search_params.project.as_deref(),
                    search_params.read_library,
                ) {
                    crate::memory_search_ops::mark_partial_recall(&mut response);
                }
                response.insert("query".to_string(), json!(search_params.query));
                response.insert("scope".to_string(), json!(scope));
                response.insert("scope_remapped".to_string(), json!(scope_remapped));
                response.insert("sections".to_string(), serde_json::Value::Array(sections));
                response.insert(
                    "binding_summary".to_string(),
                    json!(crate::memory_search_ops::binding_summary_line(&binding)),
                );
                if scope_remapped
                    || empty_results
                    || crate::memory_search_ops::binding_receipt_is_notable(&binding)
                {
                    response.insert("binding".to_string(), binding);
                }
                return json_string(&serde_json::Value::Object(response));
            }
            crate::facade_search_ops::handle_tachi_search(server, search_params).await
        }
        "get" => {
            let id = params
                .id
                .clone()
                .ok_or_else(|| "id is required when action='get'".to_string())?;
            let body = crate::memory_ops::handle_get_memory(
                server,
                GetMemoryParams {
                    id,
                    project: params.project.clone(),
                    include_archived: params.include_archived,
                    as_of: params.as_of.clone(),
                },
            )
            .await?;
            if wants_json(params.format.as_deref()) {
                return json_string(&parse_json_or_empty(body));
            }
            Ok(body)
        }
        "save" => {
            if let Some(body) =
                crate::cli_client::maybe_forward_server_write(server, "tachi_memory", &params)
                    .await?
            {
                return Ok(body);
            }

            let text = params
                .text
                .clone()
                .ok_or_else(|| "text is required when action='save'".to_string())?;
            let scope_is_note = params
                .scope
                .as_deref()
                .map(|s| s.eq_ignore_ascii_case("note"))
                .unwrap_or(false);
            let kind = params
                .kind
                .clone()
                .or_else(|| (!scope_is_note).then(|| "memory".to_string()));
            let mut path = params.path.clone();
            let mut category = params.category.clone();
            let mut keywords = params.keywords.clone();
            let mut metadata = params.metadata.clone();
            crate::feedback_rule_ops::normalize_feedback_rule_save(
                &kind,
                &mut path,
                &mut category,
                &mut keywords,
                &mut metadata,
            );
            let save_params = TachiSaveParams {
                text: text.clone(),
                id: params.id.clone(),
                kind,
                title: params.title.clone(),
                summary: params.summary.clone(),
                path,
                importance: params.importance,
                category,
                keywords,
                entities: params.entities.clone(),
                scope: params.scope.clone(),
                project: params.project.clone(),
                project_explicit: params.project_explicit,
                domain: params.domain.clone(),
                retention_policy: params.retention_policy.clone(),
                force: params.force,
                // tachi#1288 (Fix B): TachiMemoryParams gained a `references`
                // field mirroring `files` below -- this was previously an
                // unconditional `Vec::new()` that silently dropped anything
                // a `tachi_memory(action='save', references=[...])` caller
                // supplied, even though `files` right below threads through
                // fine.
                references: params.references.clone(),
                topic: params.topic.clone(),
                source: params.source.clone(),
                valid_from: params.valid_from.clone(),
                valid_until: params.valid_until.clone(),
                supersedes: params.supersedes.clone(),
                metadata,
                files: params.files.clone(),
                format: params.format.clone(),
            };
            let raw = handle_tachi_save(server, save_params.clone()).await?;
            finalize_tachi_save_response(&save_params, &raw, Some(text.as_str()))
        }
        "extract_facts" => {
            if let Some(body) =
                crate::cli_client::maybe_forward_server_write(server, "tachi_memory", &params)
                    .await?
            {
                return Ok(body);
            }

            let extract_params = extract_facts_params_from_facade(&params)?;
            let target_db = if let Some(project) = params.project.as_deref() {
                server.resolve_server_named_project_db_path(project)?;
                crate::DbScope::Project
            } else {
                server.resolve_caller_write_scope(params.scope.as_deref().unwrap_or("project"))?
            };
            let body = crate::pipeline_ops::handle_extract_facts_in_scope(
                server,
                extract_params,
                target_db,
            )
            .await?;
            if wants_json(params.format.as_deref()) {
                return json_string(&parse_json_or_empty(body));
            }
            Ok(format_extract_result(&body))
        }
        "briefing" => briefing_ops::handle_memory_briefing(server, &params, context_symbols).await,
        "checkpoint" => checkpoint_ops::handle_memory_checkpoint(server, params).await,
        "alerts" => readiness_ops::handle_memory_alerts(server, &params).await,
        "ask" => readiness_ops::handle_memory_ask(server, &params, context_symbols).await,
        "consolidate" => consolidate_ops::handle_memory_consolidate(server, &params).await,
        _ => Err(action
            .parse::<TachiMemoryAction>()
            .expect_err("unmatched Memory action must remain invalid")),
    }
}

/// MCP tool entry point that keeps the established text payload byte-for-byte
/// and adds query-issued ResourceLinks only for eligible project-memory hits.
pub(crate) async fn handle_tachi_memory_with_resources(
    server: &MemoryServer,
    mut params: TachiMemoryParams,
    bound_project: Option<&str>,
) -> Result<(String, Vec<rmcp::model::Resource>), String> {
    params.normalize_scopes()?;
    if !params.action.eq_ignore_ascii_case("search") {
        return handle_tachi_memory(server, params)
            .await
            .map(|body| (body, Vec::new()));
    }
    let context_symbols = params.retrieval_context_symbols()?;
    if should_forward_facade_read("search") {
        if let Some(body) =
            crate::cli_client::maybe_forward_server_read(server, "tachi_memory", &params).await?
        {
            return Ok((body, Vec::new()));
        }
    }
    let query = params
        .query
        .clone()
        .ok_or_else(|| "query is required when action='search'".to_string())?;
    let search_params = TachiSearchParams {
        conversation_scope: params.conversation_scope.clone(),
        auto_conversation_scope: params.auto_conversation_scope,
        multi_evidence_pack: params.multi_evidence_pack,
        query,
        scope: params.scope.clone().unwrap_or_else(|| "all".to_string()),
        top_k: crate::clamp_facade_top_k(params.top_k),
        path_prefix: params.path_prefix.clone(),
        project: params.project.clone(),
        read_library: params.read_library,
        project_explicit: params.project_explicit,
        domain: params.domain.clone(),
        file_context: params.file_context.clone(),
        error_context: params.error_context.clone(),
        context_symbols,
        agent_role: params.agent_role.clone(),
        category: params.category.clone(),
        include_archived: params.include_archived,
        include_training: params.include_training,
        enable_rerank: params.enable_rerank,
        as_of: params.as_of.clone(),
        include_superseded: params.include_superseded,
        include_test: params.include_test,
    };
    if wants_json(params.format.as_deref()) || wants_full_format(params.format.as_deref()) {
        let (sections, scope_remapped, scope, links) =
            crate::facade_search_ops::collect_tachi_search_sections_detailed(
                server,
                &search_params,
                bound_project,
                wants_full_format(params.format.as_deref()),
            )
            .await;
        let sections = sections
            .into_iter()
            .map(|(name, rows)| json_search_section(name, rows))
            .collect::<Vec<_>>();
        let binding = crate::memory_search_ops::library_binding_receipt(
            server,
            search_params.project.as_deref(),
        );
        let empty_results = sections.iter().all(|section| {
            section
                .get("rows")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|rows| rows.is_empty())
        });
        let mut response = serde_json::Map::new();
        response.insert(
            "status".to_string(),
            json!(if sections
                .iter()
                .any(|section| section.get("error").is_some())
            {
                "partial"
            } else {
                "completed"
            }),
        );
        if crate::memory_search_ops::project_recall_missing(
            server,
            search_params.project.as_deref(),
            search_params.read_library,
        ) {
            crate::memory_search_ops::mark_partial_recall(&mut response);
        }
        response.insert("query".to_string(), json!(search_params.query));
        response.insert("scope".to_string(), json!(scope));
        response.insert("scope_remapped".to_string(), json!(scope_remapped));
        response.insert("sections".to_string(), serde_json::Value::Array(sections));
        response.insert(
            "binding_summary".to_string(),
            json!(crate::memory_search_ops::binding_summary_line(&binding)),
        );
        if scope_remapped
            || empty_results
            || crate::memory_search_ops::binding_receipt_is_notable(&binding)
        {
            response.insert("binding".to_string(), binding);
        }
        return Ok((json_string(&serde_json::Value::Object(response))?, links));
    }
    crate::facade_search_ops::handle_tachi_search_with_resources(
        server,
        search_params,
        bound_project,
    )
    .await
}

fn should_forward_facade_read(action: &str) -> bool {
    matches!(action, "search" | "get" | "briefing" | "alerts" | "ask")
}

/// Build the same atomization payload as standalone extraction. Public facade
/// storage scope is resolved separately and passed to the shared pipeline.
fn extract_facts_params_from_facade(
    params: &TachiMemoryParams,
) -> Result<ExtractFactsParams, String> {
    let text = params
        .text
        .clone()
        .ok_or_else(|| "text is required when action='extract_facts'".to_string())?;
    Ok(ExtractFactsParams {
        text,
        // #1043 terminal review (adjudicated): omitted source defaults to
        // "extraction", matching `default_extraction_source()` in
        // tachi-params/src/memory/ingest.rs — not the older "tachi_save"
        // routing label this facade branch used to inherit by going through
        // `handle_tachi_save`'s generic dispatch. Grep-verified repo-wide:
        // no production code or test branches on source=="tachi_save" as a
        // memory-entry value (every remaining "tachi_save" literal in the
        // repo names the MCP *tool*, not this field), so keeping the new
        // "extraction" default is a straight fix, not a behavior change any
        // caller depends on.
        source: params
            .source
            .clone()
            .unwrap_or_else(|| "extraction".to_string()),
        project: params.project.clone(),
    })
}

// Re-export pub(crate) items that external modules reference.
pub(crate) use checkpoint_ops::{
    capture_latest_claude_jsonl_checkpoint, claude_jsonl_passive_watcher_status,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facade_read_actions_include_briefing_forwarding() {
        for action in ["search", "get", "briefing", "alerts", "ask"] {
            assert!(
                should_forward_facade_read(action),
                "{action} should use daemon read forwarding"
            );
        }
        // consolidate propose is dry_run but review/apply mutate; do not
        // treat the whole action as a pure read-forward.
        assert!(!should_forward_facade_read("consolidate"));
    }

    #[test]
    fn facade_write_actions_do_not_use_read_forwarding() {
        for action in ["save", "extract_facts", "checkpoint", "consolidate"] {
            assert!(
                !should_forward_facade_read(action),
                "{action} should keep its write/state-specific forwarding path"
            );
        }
    }

    /// #1043 D1 judgement test 3: the facade action and the standalone
    /// `extract_facts` tool must construct byte-identical `ExtractFactsParams`
    /// for the same caller-supplied fixture — same shape in, same real
    /// atomizer function (`pipeline_ops::handle_extract_facts`) called, same
    /// shape out. No network call needed: this proves isomorphism at the
    /// param-construction boundary, which is the only place the two call
    /// paths could still diverge post-#1043.
    #[test]
    fn extract_facts_facade_params_match_standalone_tool_params() {
        let text = "Redis and Postgres now share a connection pool cap of 200.";

        // No source/project override: standalone tool falls back to its
        // serde default ("extraction"); facade must match.
        let standalone: ExtractFactsParams =
            serde_json::from_value(serde_json::json!({ "text": text }))
                .expect("standalone extract_facts params deserialize");
        let facade_params: TachiMemoryParams = serde_json::from_value(serde_json::json!({
            "action": "extract_facts",
            "text": text,
        }))
        .expect("facade params deserialize");
        let via_facade = extract_facts_params_from_facade(&facade_params)
            .expect("facade extract_facts params build");
        assert_eq!(
            serde_json::to_value(&standalone).unwrap(),
            serde_json::to_value(&via_facade).unwrap(),
            "facade and standalone extract_facts must construct identical \
             ExtractFactsParams for the same fixture text"
        );

        // Explicit source/project override: both must honor it identically.
        let standalone_with_opts: ExtractFactsParams = serde_json::from_value(serde_json::json!({
            "text": text,
            "source": "cursor",
            "project": "sigil",
        }))
        .expect("standalone extract_facts params deserialize (with opts)");
        let facade_with_opts: TachiMemoryParams = serde_json::from_value(serde_json::json!({
            "action": "extract_facts",
            "text": text,
            "source": "cursor",
            "project": "sigil",
        }))
        .expect("facade params deserialize (with opts)");
        let via_facade_with_opts = extract_facts_params_from_facade(&facade_with_opts)
            .expect("facade extract_facts params build (with opts)");
        assert_eq!(
            serde_json::to_value(&standalone_with_opts).unwrap(),
            serde_json::to_value(&via_facade_with_opts).unwrap(),
            "facade and standalone extract_facts must honor an explicit \
             source/project override identically"
        );
    }

    /// #1043 D1 terminal-review adjudication test: omitting `source` on the
    /// facade `extract_facts` call must resolve to the literal label
    /// `"extraction"` — the atomized-pipeline's own tag, not the older
    /// `"tachi_save"` label this branch used to inherit before #1043 routed
    /// it directly to `pipeline_ops::handle_extract_facts`.
    #[test]
    fn extract_facts_facade_omitted_source_resolves_to_extraction_label() {
        let facade_params: TachiMemoryParams = serde_json::from_value(serde_json::json!({
            "action": "extract_facts",
            "text": "Omitted source must resolve to the extraction label.",
        }))
        .expect("facade params deserialize");
        let via_facade = extract_facts_params_from_facade(&facade_params)
            .expect("facade extract_facts params build");
        assert_eq!(
            via_facade.source, "extraction",
            "facade-omitted source must resolve to \"extraction\", matching \
             the standalone extract_facts tool's serde default — not the \
             older \"tachi_save\" label"
        );
    }

    #[test]
    fn extract_facts_facade_requires_text() {
        let facade_params: TachiMemoryParams = serde_json::from_value(serde_json::json!({
            "action": "extract_facts",
        }))
        .expect("facade params deserialize (no text)");
        let result = extract_facts_params_from_facade(&facade_params);
        assert!(
            result.is_err(),
            "extract_facts facade action must reject a missing text field"
        );
    }
}

pub(crate) async fn handle_runtime_info(server: &MemoryServer) -> Result<String, String> {
    let tool_profile = server
        .active_tool_profile()
        .map(|profile| profile.as_str())
        .unwrap_or_else(|| tachi_hub::default_tool_profile().as_str());
    let requested_profile = std::env::var("TACHI_PROFILE").ok();
    let derivative_identity = std::env::var("TACHI_DERIVATIVE_IDENTITY")
        .ok()
        .or_else(|| std::env::var("TACHI_PRODUCT").ok())
        .unwrap_or_else(|| "tachi".to_string());
    let binary = std::env::current_exe()
        .ok()
        .map(|path| path.display().to_string());
    let app_home = server.tachi_home_dir();
    let global_db_path = server.global_db_path_buf();
    let project_db_path = server.project_db_path_buf();
    let session_client = server.session_client();
    let session_project = server.session_project();
    let daemon = crate::status_ops::collect_daemon_status(&app_home, &global_db_path);
    let process =
        crate::status_ops::runtime_observability_json(server, &app_home, Some(&daemon), true);

    let project = project_db_path.as_ref().map(|path| {
        json!({
            "path": path.display().to_string(),
            "vec_available": server.project_vec_available(),
        })
    });
    let (plan_c_split_brain, plan_c_alias_integrity) = match project_db_path.as_deref() {
        Some(path) => {
            match crate::path_utils::inspect_plan_c_alias_for_local_db_in_home(path, &app_home) {
                crate::path_utils::PlanCAliasInspection::SplitBrain(issue) => (Some(issue), None),
                crate::path_utils::PlanCAliasInspection::Integrity(issue) => (None, Some(issue)),
                crate::path_utils::PlanCAliasInspection::Absent
                | crate::path_utils::PlanCAliasInspection::MatchingSymlink => (None, None),
            }
        }
        None => (None, None),
    };
    let binding = crate::memory_search_ops::library_binding_receipt(server, None);

    serde_json::to_string(&json!({
        "runtime": {
            "name": "tachi",
            "version": env!("CARGO_PKG_VERSION"),
            "binary": binary,
            "pid": std::process::id(),
            "tool_profile": tool_profile,
            "requested_profile": requested_profile,
            "derivative_identity": derivative_identity,
            "session_client": session_client,
            "session_project": session_project,
        },
        "process": process,
        "databases": {
            "global": {
                "path": global_db_path.display().to_string(),
                "vec_available": server.global_vec_available(),
            },
            "project": project,
            "single_db_mode": !server.has_project_db(),
            "plan_c_split_brain": plan_c_split_brain,
            "plan_c_alias_integrity": plan_c_alias_integrity,
        },
        "binding": binding,
        "env": {
            "TACHI_HOME": std::env::var("TACHI_HOME").ok(),
            "SIGIL_HOME": std::env::var("SIGIL_HOME").ok(),
            "MEMORY_DB_PATH": std::env::var("MEMORY_DB_PATH").ok(),
            "TACHI_PROFILE": std::env::var("TACHI_PROFILE").ok(),
            "TACHI_DERIVATIVE_IDENTITY": std::env::var("TACHI_DERIVATIVE_IDENTITY").ok(),
            "TACHI_PRODUCT": std::env::var("TACHI_PRODUCT").ok(),
        },
    }))
    .map_err(|e| format!("Failed to serialize runtime_info: {e}"))
}

#[cfg(test)]
mod env_drift_tests {
    use super::*;
    use crate::test_support::EnvRestore;

    #[tokio::test]
    // The process-global TACHI_HOME override must remain serialized through
    // the awaited runtime-info operation.
    #[allow(clippy::await_holding_lock)]
    async fn runtime_info_alias_health_stays_bound_after_environment_drift() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let project_root = crate::utils::find_project_git_root().expect("test project root");
        let project_name = crate::path_utils::plan_c_dir_name_from_root(&project_root)
            .expect("test project identity");
        let (server, project_db) = crate::tests::make_server_with_project_fixture(&project_name);
        let ambient_home = tempfile::tempdir().expect("ambient home");
        crate::tests::create_split_brain_alias(ambient_home.path(), &project_db);
        let _ambient_home = EnvRestore::set_path("TACHI_HOME", ambient_home.path());

        let output = handle_runtime_info(&server)
            .await
            .expect("runtime info after environment drift");
        let value: serde_json::Value = serde_json::from_str(&output).expect("runtime info JSON");

        assert!(value["databases"]["plan_c_split_brain"].is_null());
        assert!(value["databases"]["plan_c_alias_integrity"].is_null());
    }
}
