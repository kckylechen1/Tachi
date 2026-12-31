//! Briefing handler for `tachi_memory(action="briefing")`.
//!
//! Memories/wiki are **workspace-scoped** (`project_only` search).
//!
//! #1099: the "Cross-project (global handoffs)" section that used to live
//! here is retired; `handoff_ops` itself has since been removed.
//! Cross-session coordination uses the typed A2A briefing projection.

use super::evidence_format::{
    json_string, parse_evidence_array, parse_json_or_empty, slim_kanban, slim_memory_rows,
    wants_json,
};
use crate::agent_markdown;
use crate::memory_search_ops::{
    handle_search_memory, inspect_named_projects_in_home, recent_orientation_memory_rows,
    require_named_project_exists, resolve_effective_named_project, strip_plan_c_hash_suffix,
    NamedProjectAmbiguity,
};
use crate::tool_params::*;
use crate::MemoryServer;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

const BRIEFING_COMPACT_RELEVANCE_FLOOR: f64 = 0.25;

fn compact_row_relevance(row: &Value) -> Option<f64> {
    row.get("relevance")
        .and_then(Value::as_f64)
        .or_else(|| {
            row.get("score")
                .and_then(|score| score.get("final"))
                .and_then(Value::as_f64)
        })
        .or_else(|| row.get("score").and_then(Value::as_f64))
}

fn meets_compact_relevance_floor(row: &Value) -> bool {
    compact_row_relevance(row).is_none_or(|score| score >= BRIEFING_COMPACT_RELEVANCE_FLOOR)
}

fn apply_compact_relevance_floor(value: Value) -> Value {
    match value {
        Value::Array(rows) => Value::Array(
            rows.into_iter()
                .filter(meets_compact_relevance_floor)
                .collect(),
        ),
        other => other,
    }
}

fn compact_section_is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(rows) => rows.is_empty(),
        Value::Object(map) => {
            let carries_incomplete_evidence = map
                .get("incomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || map
                    .get("warning")
                    .and_then(Value::as_str)
                    .is_some_and(|warning| !warning.is_empty())
                || map
                    .get("incomplete_reasons")
                    .and_then(Value::as_array)
                    .is_some_and(|reasons| !reasons.is_empty());
            !carries_incomplete_evidence
                && (map.is_empty()
                    || map
                        .get("count")
                        .and_then(Value::as_u64)
                        .is_some_and(|count| count == 0)
                    || map
                        .get("tasks")
                        .and_then(Value::as_array)
                        .is_some_and(|tasks| tasks.is_empty()))
        }
        _ => false,
    }
}

fn insert_non_empty_compact_section(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !compact_section_is_empty(&value) {
        map.insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod compact_section_tests {
    use super::*;

    #[test]
    fn incomplete_empty_kanban_is_not_omitted_from_compact_briefing() {
        let board = json!({
            "count": 0,
            "tasks": [],
            "incomplete": true,
            "warning": "bounded fallback is incomplete",
            "incomplete_reasons": ["run_fallback_scan_truncated"],
        });

        assert!(
            !compact_section_is_empty(&board),
            "incomplete board evidence must survive compact briefing shaping"
        );
    }
}

async fn compact_health_summary(server: &MemoryServer, wiki_counts: Value) -> Value {
    // Health-only consumer: derive the compact health block from the typed
    // digest (`collect_agent_health_digest`) — the SAME authoritative
    // snapshot and warning assembly the agent status surface reports —
    // instead of building the full status payload and round-tripping it
    // through stringify/parse. The blocking snapshot collection runs on
    // Tokio's blocking pool. On failure this keeps the exact pre-existing
    // degradation shape (score 0, empty warnings) — no new warning lines.
    let digest = crate::status_ops::collect_agent_health_digest(server)
        .await
        .unwrap_or_default();
    json!({
        "health_score": digest.health_score,
        "warnings": digest.warnings,
        "wiki": wiki_counts,
        "compact": true,
    })
}

fn is_wiki_failure_warning(line: &str) -> bool {
    line.contains("wiki recall unavailable") || line.contains("wiki hygiene unavailable")
}

fn warning_already_present(target: &[Value], line: &str) -> bool {
    target.iter().any(|warning| warning.as_str() == Some(line))
}

/// Keep leftover-wiki refuse visible when the health warning list is full.
fn evict_non_priority_warning(target: &mut Vec<Value>) -> bool {
    if let Some(index) = target.iter().rposition(|warning| {
        warning
            .as_str()
            .is_none_or(|line| !is_wiki_failure_warning(line))
    }) {
        target.remove(index);
        true
    } else {
        false
    }
}

fn ensure_priority_warnings(target: &mut Vec<Value>, lines: &[String], cap: usize) {
    for line in lines {
        if warning_already_present(target, line) {
            continue;
        }
        if target.len() >= cap && !evict_non_priority_warning(target) {
            continue;
        }
        target.insert(0, json!(line));
    }
}

fn push_warning_capped(target: &mut Vec<Value>, line: &str, cap: usize) {
    if warning_already_present(target, line) {
        return;
    }
    if target.len() >= cap {
        if is_wiki_failure_warning(line) {
            if !evict_non_priority_warning(target) {
                return;
            }
        } else {
            return;
        }
    }
    target.push(json!(line));
}

/// Add the project-name warnings that fit under `cap`. When they do not all
/// fit, every kind of ambiguity gets a line before any kind gets a second one,
/// and the last line counts what was left out: many warnings of one kind must
/// not silently push out the only warning of another.
fn push_ambiguity_warnings(target: &mut Vec<Value>, items: &[NamedProjectAmbiguity], cap: usize) {
    let mut seen_of_kind: HashMap<&str, usize> = HashMap::new();
    let mut ranked: Vec<(usize, &str)> = items
        .iter()
        .filter(|item| !warning_already_present(target, &item.warning))
        .map(|item| {
            let seen = seen_of_kind.entry(item.kind).or_default();
            *seen += 1;
            (*seen, item.warning.as_str())
        })
        .collect();
    let room = cap.saturating_sub(target.len());
    let shown = if ranked.len() > room {
        ranked.sort_by_key(|(nth_of_kind, _)| *nth_of_kind);
        room.saturating_sub(1)
    } else {
        ranked.len()
    };
    target.extend(ranked[..shown].iter().map(|(_, warning)| json!(warning)));
    let omitted = ranked.len() - shown;
    if omitted > 0 {
        target.push(json!(format!(
            "{omitted} more project-name warning(s) not shown — call briefing with format=json and read project_ambiguities for all of them"
        )));
    }
}

fn default_briefing_query(named_project: Option<&str>) -> String {
    match named_project {
        Some(name) => format!("{name} current task recent decisions blockers next steps"),
        None => "current task recent decisions blockers next steps".to_string(),
    }
}

/// Session readiness for the briefing header (#2238): what this connection can
/// do, and the exact client config that unlocks the rest. Derived from the same
/// admission and binding the claim/a2a/staff/write paths check.
fn session_readiness(server: &MemoryServer) -> Value {
    let connection = server.work_claim_connection();
    let admission = connection
        .as_ref()
        .map_or("not_initialized", |(_, _, admission)| admission.as_str())
        .to_string();
    let identity = connection.and_then(|(identity, _, _)| identity);
    let local_identity =
        identity.is_some() && matches!(admission.as_str(), "self_asserted" | "verified");
    let project_bound = server.session_project().is_some();
    let mut fix = Vec::new();
    match admission.as_str() {
        "self_asserted" | "verified" => {}
        "unavailable" => fix.push(
            "identity: remote identities need verified admission (#1170); connect over loopback for self-asserted identity",
        ),
        _ => fix.push(
            "identity: send header X-Tachi-Agent-Identity: <stable agent name> in this host's MCP config",
        ),
    }
    if !project_bound {
        fix.push(
            "project: send header X-Tachi-Workspace-Root: <repo path> (or X-Tachi-Project: <project>) in this host's MCP config, or pass project=<repo path> per call when X-Tachi-Agent-Identity is admitted",
        );
    }
    json!({
        "ready": fix.is_empty(),
        "identity": identity,
        "identity_admission": admission,
        "project_bound": project_bound,
        "available": {
            "project_writes": project_bound,
            "claims": local_identity && project_bound,
            "a2a": local_identity,
            "staff_start": project_bound,
        },
        "fix": fix,
    })
}

fn readiness_markdown(readiness: &Value) -> Option<String> {
    if readiness["ready"].as_bool().unwrap_or(false) {
        return None;
    }
    let mut out = String::from("**Session readiness: limited.**");
    let available = &readiness["available"];
    let unavailable: Vec<&str> = ["project_writes", "claims", "a2a", "staff_start"]
        .into_iter()
        .filter(|key| !available[*key].as_bool().unwrap_or(false))
        .collect();
    if !unavailable.is_empty() {
        out.push_str(&format!(" Unavailable: {}.", unavailable.join(", ")));
    }
    for line in readiness["fix"].as_array().into_iter().flatten() {
        if let Some(line) = line.as_str() {
            out.push_str(&format!("\n- {line}"));
        }
    }
    Some(out)
}

/// `project_store_bound` is the binding receipt's verdict on where this
/// caller's implicit save lands. A session that is neither bound nor the
/// process itself is refused at the entrance, whatever the daemon has open.
fn unbound_write_notice(
    readiness: &Value,
    project_store_bound: bool,
) -> Option<(&'static str, &'static str)> {
    if project_store_bound {
        return None;
    }
    let identity_admitted = readiness["identity"].is_string()
        && matches!(
            readiness["identity_admission"].as_str(),
            Some("self_asserted" | "verified")
        );
    if identity_admitted {
        Some((
            "unbound",
            "Project writes are not auto-bound for this session: implicit project saves will be refused. Pass project=<absolute workspace path> (or files=[...]) on save calls, or bind X-Tachi-Workspace-Root in MCP config.",
        ))
    } else {
        Some((
            "unavailable",
            "Project writes are unavailable: session has neither a project binding nor an admitted X-Tachi-Agent-Identity. Set X-Tachi-Workspace-Root (or X-Tachi-Agent-Identity for multi-repo hosts) in MCP config.",
        ))
    }
}

fn briefing_empty_reason(
    memories: &Value,
    wiki: &Value,
    knowledge: Option<&super::knowledge_context::BriefingKnowledge>,
    project_bound: bool,
    named: bool,
) -> Option<&'static str> {
    let empty = |v: &Value| v.as_array().is_none_or(Vec::is_empty);
    if !empty(memories) || !empty(wiki) || knowledge.is_some_and(|context| context.query_matched) {
        return None;
    }
    Some(if !project_bound && !named {
        "no project binding: only global/shared knowledge was searched"
    } else {
        "no memories or wiki matched the briefing query"
    })
}

pub(crate) async fn handle_memory_briefing(
    server: &MemoryServer,
    params: &TachiMemoryParams,
    context_symbols: Vec<String>,
) -> Result<String, String> {
    static SEATS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let seats = SEATS.get_or_init(|| {
        let capacity = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(4);
        Arc::new(Semaphore::new(capacity))
    });
    handle_memory_briefing_with_seats(server, params, context_symbols, seats.clone()).await
}

async fn handle_memory_briefing_with_seats(
    server: &MemoryServer,
    params: &TachiMemoryParams,
    context_symbols: Vec<String>,
    seats: Arc<Semaphore>,
) -> Result<String, String> {
    let server = server.clone();
    let params = params.clone();
    let runtime = tokio::runtime::Handle::current();
    // All briefing phases, including manifest resolution, Wiki, checkpoints
    // and binding, may synchronously open files or wait for SQLite. Drive the
    // unchanged future off the executor. These seats are separate from recall
    // admission: the nested memory leg needs its own recall seat. Four seats
    // cap threads awaiting nested work. Cancellation keeps ownership until the
    // native operation completes; it does not cancel native open.
    crate::executor_offload::run_bounded_blocking(seats, move || {
        runtime.block_on(handle_memory_briefing_inner(
            &server,
            &params,
            context_symbols,
        ))
    })
    .await
    .map_err(|error| format!("briefing {error}"))?
}

async fn handle_memory_briefing_inner(
    server: &MemoryServer,
    params: &TachiMemoryParams,
    context_symbols: Vec<String>,
) -> Result<String, String> {
    // #1575: an explicit `project=` that names a store which does not exist
    // must fail loudly here — the same shape as the non-`project_only`
    // search error (`Project '<name>' not found (expected DB at …)`) —
    // rather than being handed to the `project_only` search below, whose
    // "no project matched" branch falls back to workspace/bound-store
    // resolution instead of erroring (`search_memory/rows.rs`). This check
    // only fires for an explicit name; the no-project (global) and
    // workspace-inferred-project cases below are unchanged.
    //
    // #1575 fix-round: normalize ONCE at this seam — trim the caller's name,
    // validate the TRIMMED form (path-based project resolution builds a
    // directory component from the literal string, so an untrimmed lookup
    // for a name the guard just validated trimmed would itself miss and
    // silently re-trigger the same fallback this guard exists to close),
    // then shadow `params` with a copy whose `.project` is the trimmed name
    // so every downstream consumer in this function (search calls, the
    // response's `project` echo, checkpoint/board scoping, the binding
    // receipt) resolves the SAME identity the guard validated. Empty-after-
    // trim is a loud typed error, not a silent fallback to "unnamed".
    if let Some(request) = params.metadata.as_ref().and_then(|m| m.get("handoff")) {
        return super::handoff::read(server, params, request);
    }
    let normalized_project = match params.project.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("project name cannot be empty".to_string());
            }
            require_named_project_exists(server, trimmed)?;
            Some(trimmed.to_string())
        }
        None => None,
    };
    let mut normalized_params = params.clone();
    normalized_params.project = normalized_project;
    let knowledge_request = super::knowledge_context::Request::parse(&normalized_params)?;
    if knowledge_request.is_some() {
        // A selection prefix is independent of retained knowledge. Root means
        // both knowledge roots; a trailing slash is a directory delimiter.
        normalized_params.path_prefix = normalized_params
            .path_prefix
            .as_deref()
            .map(|prefix| prefix.trim_end_matches('/').to_string())
            .filter(|prefix| !prefix.is_empty());
    }
    let params = &normalized_params;
    let knowledge_now = knowledge_request
        .as_ref()
        .map(|_| memcore::time_compat::millis_z(jiff::Timestamp::now()));
    let named_project = params
        .project
        .clone()
        .or_else(|| resolve_effective_named_project(server, None));
    let project_catalog = inspect_named_projects_in_home(&server.tachi_home_dir());
    let (available_projects, project_ambiguities) = match named_project.as_deref() {
        None => (
            project_catalog.available_projects,
            project_catalog.ambiguities,
        ),
        Some(selected) => {
            let selected_prefix = strip_plan_c_hash_suffix(selected).0;
            let selected_db = server
                .resolve_server_named_project_db_path(selected)
                .ok()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .map(|p| p.display().to_string());
            let filtered = project_catalog
                .ambiguities
                .into_iter()
                .filter(|item| {
                    item.projects.iter().any(|p| p == selected)
                        || item.prefix.eq_ignore_ascii_case(selected_prefix)
                        || selected_db
                            .as_deref()
                            .is_some_and(|db| item.db_paths.iter().any(|d| d == db))
                })
                .collect();
            (Vec::new(), filtered)
        }
    };
    let explicit_query = params
        .query
        .as_deref()
        .or(params.topic.as_deref())
        .or(params.title.as_deref())
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_string);
    let use_recent_orientation = explicit_query.is_none()
        && knowledge_request.is_none()
        && context_symbols.is_empty()
        && params
            .file_context
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && params
            .error_context
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && params.as_of.is_none()
        && !params.include_archived
        && !params.include_superseded;
    let query = explicit_query.unwrap_or_else(|| default_briefing_query(named_project.as_deref()));
    let compact = params.compact;
    let top_k = params.top_k.max(1).min(if compact { 6 } else { 12 });
    let include_wiki = !matches!(
        params
            .scope
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("memory")
    );
    let memory_cap = if compact { 6 } else { 12 };
    let wiki_cap = if compact { 3 } else { 5 };
    let kanban_cap = if compact { 3 } else { 5 };
    let checkpoint_cap = if compact { 2 } else { 3 };
    let verification_cap = if compact { 3 } else { 6 };

    let mem_params = SearchMemoryParams {
        query: query.clone(),
        query_vec: None,
        top_k: top_k.saturating_mul(2).max(top_k),
        path_prefix: params.path_prefix.clone(),
        include_training: params.include_training,
        include_archived: params.include_archived,
        candidates_per_channel: 20,
        mmr_threshold: Some(0.85),
        graph_expand_hops: 1,
        graph_relation_filter: None,
        weights: None,
        context_symbols: context_symbols.clone(),
        agent_role: knowledge_request.as_ref().and(params.agent_role.clone()),
        project: named_project.clone(),
        domain: params.domain.clone(),
        file_context: params.file_context.clone(),
        error_context: params.error_context.clone(),
        enable_rerank: params.enable_rerank,
        conversation_scope: None,
        auto_conversation_scope: true,
        multi_evidence_pack: true,
        as_of: params.as_of.clone(),
        include_superseded: params.include_superseded,
        include_test: params.include_test,
        tags: Vec::new(),
        tag_match: None,
        category: None,
        after: None,
        before: None,
        limit: None,
        offset: 0,
        include_metadata: false,
        // tachi#1201 k3: search_memory now defaults to markdown when `format`
        // is omitted; this internal consumer parses the body as JSON via
        // `handle_search_memory` below, so it must opt in explicitly.
        format: Some("json".to_string()),
    };

    let wiki_params = if include_wiki {
        Some(SearchMemoryParams {
            query: query.clone(),
            query_vec: None,
            // Knowledge mode applies current applicability before its final
            // limit; ordinary briefing keeps the established retrieval size.
            top_k: if knowledge_request.is_some() {
                50
            } else {
                top_k.min(wiki_cap)
            },
            path_prefix: Some(
                params
                    .path_prefix
                    .clone()
                    .unwrap_or_else(|| "/wiki".to_string()),
            ),
            include_training: params.include_training,
            include_archived: params.include_archived,
            candidates_per_channel: 20,
            mmr_threshold: Some(0.85),
            graph_expand_hops: 1,
            graph_relation_filter: None,
            weights: None,
            context_symbols,
            agent_role: knowledge_request.as_ref().and(params.agent_role.clone()),
            // If the caller did not explicitly target a project, keep wiki
            // search unscoped so the /wiki retrieval path can merge the
            // canonical project:wiki library with the active workspace.
            project: params.project.clone(),
            domain: params.domain.clone(),
            file_context: params.file_context.clone(),
            error_context: params.error_context.clone(),
            enable_rerank: false,
            conversation_scope: None,
            auto_conversation_scope: true,
            multi_evidence_pack: true,
            as_of: knowledge_now.clone().or_else(|| params.as_of.clone()),
            include_superseded: params.include_superseded,
            include_test: params.include_test,
            tags: Vec::new(),
            tag_match: None,
            category: None,
            after: None,
            before: None,
            limit: None,
            offset: 0,
            include_metadata: false,
            // Goes through the typed Wiki row planner below, so format is
            // compile-only here.
            format: None,
        })
    } else {
        None
    };

    let (memories_result, wiki_result) = tokio::join!(
        async {
            if use_recent_orientation {
                let rows = recent_orientation_memory_rows(server, &mem_params, true)?;
                serde_json::to_string(&rows).map_err(|e| format!("serialize recent memories: {e}"))
            } else {
                handle_search_memory(server, mem_params, true).await
            }
        },
        async {
            if let Some(wp) = wiki_params.clone() {
                let plan = WikiReadPlan::from_project(wp.project.as_deref())?;
                crate::wiki_ops::search_wiki_rows_for_plan(server, wp, &plan, None, false)
                    .await
                    .map(|result| result.rows)
            } else {
                Ok(vec![])
            }
        },
    );

    let memory_rows = parse_evidence_array(memories_result?);
    let mut memory_rows = if compact {
        apply_compact_relevance_floor(memory_rows)
    } else {
        memory_rows
    };
    // Retrieval overfetches for filtering; both response formats share the
    // final caller-visible budget after that filtering has completed.
    if let Some(rows) = memory_rows.as_array_mut() {
        if knowledge_request.is_some() {
            rows.retain(|row| {
                !row["path"]
                    .as_str()
                    .is_some_and(super::knowledge_context::is_knowledge_path)
            });
        }
        rows.truncate(top_k.min(memory_cap));
    }
    let memories = slim_memory_rows(memory_rows);
    let mut wiki_warnings = Vec::new();
    let wiki_rows = if include_wiki {
        match wiki_result {
            Ok(rows) => {
                let wiki_rows = Value::Array(rows);
                if compact && knowledge_request.is_none() {
                    apply_compact_relevance_floor(wiki_rows)
                } else {
                    wiki_rows
                }
            }
            Err(err) => {
                // Wiki federation is best-effort (#1761). A leftover schema
                // or stamp refuse must not kill session-start memory/kanban.
                // Explicit missing `project=` stays loud above.
                wiki_warnings.push(format!("wiki recall unavailable: {err}"));
                json!([])
            }
        }
    } else {
        json!([])
    };
    let knowledge = if let Some(request) = &knowledge_request {
        Some(
            super::knowledge_context::build(
                server,
                params,
                request,
                named_project.as_deref(),
                wiki_params
                    .as_ref()
                    .expect("knowledge request requires Wiki content"),
                wiki_rows.as_array().map(Vec::as_slice).unwrap_or_default(),
                wiki_warnings.clone(),
            )
            .await?,
        )
    } else {
        None
    };
    let wiki = if knowledge.is_some() {
        json!([])
    } else {
        slim_memory_rows(wiki_rows)
    };
    let (alert_health, board_res, checkpoints_res, wiki_counts_res) = tokio::join!(
        async {
            if compact {
                crate::status_ops::AgentHealthDigest::default()
            } else {
                crate::status_ops::collect_alert_health(server).await
            }
        },
        crate::dispatch_ops::handle_tachi_board_for_context(
            server,
            TachiBoardParams {
                state_filter: Some("active".to_string()),
                limit: Some(top_k.min(kanban_cap)),
                project: named_project.clone(),
                flow_id: None,
                verbose: None,
            },
            params.include_test,
        ),
        async {
            if let Some(project_name) = named_project.as_deref() {
                crate::status_ops::list_recent_checkpoint_entries_for_project(
                    server,
                    project_name,
                    checkpoint_cap,
                    params.include_test,
                )
            } else {
                crate::status_ops::list_recent_checkpoint_entries(
                    server,
                    checkpoint_cap,
                    params.include_test,
                )
            }
        },
        async { crate::wiki_ops::wiki_hygiene_counts(server).await },
    );
    let mut priority_warnings = wiki_warnings;
    let mut warnings: Vec<String> = Vec::new();
    let board = slim_kanban(parse_json_or_empty(board_res?));
    let checkpoints = json!(checkpoints_res);
    let verification = crate::verify_ops::recent_verification_summaries(server, verification_cap);
    let wiki_counts: Value = match wiki_counts_res {
        Ok(counts) => counts,
        Err(err) => {
            priority_warnings.push(format!("wiki hygiene unavailable: {err}"));
            json!({
                "orphans": 0,
                "stale_nodes": 0,
                "duplicates": 0,
            })
        }
    };
    // Wiki refuse stays in front so take(6)/cap-10 cannot hide it behind
    // a full status-warning list (#1761 review: empty wiki + dropped
    // warning is silent degradation).
    warnings.extend(priority_warnings.iter().cloned());
    warnings.extend(alert_health.warnings);
    let mut health_summary = if compact {
        compact_health_summary(server, wiki_counts).await
    } else {
        json!({
            "health_score": alert_health.health_score,
            "warnings": warnings.iter().take(6).cloned().collect::<Vec<_>>(),
            "wiki": wiki_counts,
        })
    };
    if let Some(health_obj) = health_summary.as_object_mut() {
        let health_warnings = health_obj
            .entry("warnings".to_string())
            .or_insert_with(|| json!([]))
            .as_array_mut();
        if let Some(health_warnings) = health_warnings {
            ensure_priority_warnings(health_warnings, &priority_warnings, 10);
            for line in &warnings {
                push_warning_capped(health_warnings, line, 10);
            }
        }
    }

    // Presence 工位表 (#1001): read-only, failure-safe projection of live
    // session claims. `issue_ref` only scopes these read-only collision
    // warnings; WorkClaim ownership and mutation remain on tachi_task.
    // Single call point (Scope item 3) — see `claims_ops::presence_briefing_section`.
    let presence_section =
        crate::claims_ops::presence_briefing_section(server, params.issue_ref.as_deref());
    let presence_board = presence_section["board"].clone();
    let presence_warnings: Vec<String> = presence_section["warnings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut binding =
        crate::memory_search_ops::library_binding_receipt(server, params.project.as_deref());
    if !project_ambiguities.is_empty() {
        if let Some(binding_warnings) = binding.get_mut("warnings").and_then(Value::as_array_mut) {
            push_ambiguity_warnings(binding_warnings, &project_ambiguities, 10);
        }
    }
    let missing = crate::memory_search_ops::project_recall_missing(
        server,
        named_project.as_deref(),
        params.read_library,
    );
    // Surface binding warnings inside health so compact agents cannot miss them.
    // Ensure `warnings` exists even if health summary shape drifts (Gemini #900).
    if let Some(health_obj) = health_summary.as_object_mut() {
        let health_warnings = health_obj
            .entry("warnings".to_string())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut();
        if let Some(health_warnings) = health_warnings {
            if let Some(binding_warnings) = binding.get("warnings").and_then(Value::as_array) {
                for w in binding_warnings {
                    if let Some(line) = w.as_str() {
                        push_warning_capped(health_warnings, line, 10);
                    }
                }
            }
        }
    }

    let readiness = session_readiness(server);
    let write_notice = unbound_write_notice(
        &readiness,
        binding["project_store_bound"].as_bool().unwrap_or(false),
    );
    let empty_reason = briefing_empty_reason(
        &memories,
        &wiki,
        knowledge.as_ref(),
        readiness["project_bound"].as_bool().unwrap_or(false),
        named_project.is_some(),
    );
    if wants_json(params.format.as_deref()) {
        if compact {
            let mut response = Map::new();
            response.insert("status".to_string(), json!("completed"));
            if missing {
                crate::memory_search_ops::mark_partial_recall(&mut response);
            }
            if let Some((write_status, write_warning)) = write_notice {
                response.insert("write_status".to_string(), json!(write_status));
                response.insert("write_warning".to_string(), json!(write_warning));
            }
            response.insert("readiness".to_string(), readiness);
            if let Some(reason) = empty_reason {
                response.insert("empty_reason".to_string(), json!(reason));
            }
            response.insert("query".to_string(), json!(query));
            response.insert("project".to_string(), json!(named_project));
            response.insert("available_projects".to_string(), json!(available_projects));
            if !project_ambiguities.is_empty() {
                response.insert(
                    "project_ambiguities".to_string(),
                    json!(project_ambiguities),
                );
            }
            response.insert("binding".to_string(), binding);
            response.insert("health".to_string(), health_summary);
            insert_non_empty_compact_section(&mut response, "memories", memories);
            insert_non_empty_compact_section(&mut response, "wiki", wiki);
            if let Some(knowledge) = knowledge {
                response.insert("knowledge".to_string(), knowledge.packet);
            }
            insert_non_empty_compact_section(&mut response, "verification", json!(verification));
            insert_non_empty_compact_section(&mut response, "kanban", board);
            if presence_board["count"].as_u64().unwrap_or(0) > 0 || !presence_warnings.is_empty() {
                response.insert(
                    "presence".to_string(),
                    json!({ "board": presence_board.clone(), "warnings": presence_warnings.clone() }),
                );
            }
            insert_non_empty_compact_section(&mut response, "recent_checkpoints", checkpoints);
            response.insert("compact".to_string(), json!(true));
            return json_string(&Value::Object(response));
        }
        let mut response = json!({
            "status": "completed",
            "readiness": readiness,
            "empty_reason": empty_reason,
            "query": query,
            "project": named_project,
            "available_projects": available_projects,
            "binding": binding,
            "memories": memories,
            "wiki": wiki,
            "health": health_summary,
            "verification": verification,
            "kanban": board,
            "presence": {
                "board": presence_board,
                "warnings": presence_warnings,
            },
            "recent_checkpoints": checkpoints,
            "layer_authority": {
                "docs_specs": "highest; use tachi_task(action='brief') for feature-scoped canonical docs/specs",
                "guide_sop": "high; procedural workflow guidance",
                "wiki": "medium-high; synthesized durable knowledge",
                "memory": "low-medium; fragmented decisions/checkpoints/evidence",
                "eval_verification": "evidence; supports routing/review but does not override docs/specs",
                "kanban": "workflow state; current task board and dispatch ledger",
            },
            "compact": compact,
            "limits": {
                "memories": memory_cap,
                "wiki": wiki_cap,
                "kanban": kanban_cap,
                "checkpoints": checkpoint_cap,
                "verification": verification_cap,
            },
        });
        if let Some(obj) = response.as_object_mut() {
            if missing {
                crate::memory_search_ops::mark_partial_recall(obj);
            }
            if let Some((write_status, write_warning)) = write_notice {
                obj.insert("write_status".to_string(), json!(write_status));
                obj.insert("write_warning".to_string(), json!(write_warning));
            }
            if !project_ambiguities.is_empty() {
                obj.insert(
                    "project_ambiguities".to_string(),
                    json!(project_ambiguities),
                );
            }
        }
        if let Some(knowledge) = knowledge {
            response["knowledge"] = knowledge.packet;
        }
        return json_string(&response);
    }

    let presence_for_markdown = json!({
        "board": presence_board,
        "warnings": presence_warnings,
    });
    let mut markdown = agent_markdown::format_briefing(
        &query,
        named_project.as_deref(),
        &memories,
        &wiki,
        &health_summary,
        &verification,
        &board,
        &checkpoints,
        &presence_for_markdown,
        compact,
    );
    // Insert binding receipt after the project-focus line so unscoped sessions are obvious.
    let mut binding_md = crate::memory_search_ops::format_binding_markdown(&binding);
    if let Some((write_status, write_warning)) = write_notice {
        binding_md.insert_str(
            0,
            &format!("write_status: {write_status} — {write_warning}\n"),
        );
    }
    if missing {
        binding_md.insert_str(
            0,
            &format!(
                "recall_status: partial — {}\n",
                crate::memory_search_ops::PROJECT_RECALL_WARNING
            ),
        );
    }
    if let Some(line) = readiness_markdown(&readiness) {
        binding_md.push_str(&format!("\n{line}"));
    }
    if let Some(reason) = empty_reason {
        binding_md.push_str(&format!("\n_Empty briefing: {reason}._"));
    }
    if let Some(idx) = markdown.find('\n') {
        markdown.insert_str(idx + 1, &format!("{binding_md}\n"));
    } else {
        markdown.push('\n');
        markdown.push_str(&binding_md);
    }
    if let Some(knowledge) = knowledge {
        // Render the same complete units and receipt in both formats. No
        // Markdown truncation may turn a body receipt into a summary receipt.
        markdown.push_str("\n\n## Wiki / Guide context\n\n```json\n");
        markdown.push_str(
            &serde_json::to_string_pretty(&knowledge.packet).map_err(|error| error.to_string())?,
        );
        markdown.push_str("\n```\n");
    }
    Ok(markdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_names_what_is_missing_and_what_it_blocks() {
        let server = crate::tests::make_server();
        let bare = session_readiness(&server);
        assert_eq!(bare["ready"], json!(false));
        assert_eq!(
            bare["available"],
            json!({"project_writes": false, "claims": false, "a2a": false, "staff_start": false})
        );
        let fix = bare["fix"].as_array().expect("fix list");
        assert_eq!(fix.len(), 2, "{fix:?}");
        assert!(readiness_markdown(&bare).is_some_and(|md| md.contains("X-Tachi-Agent-Identity")));

        server.set_work_claim_connection(
            Some("claude-code".to_string()),
            "conn-test".to_string(),
            "self_asserted".to_string(),
        );
        let identity_only = session_readiness(&server);
        assert_eq!(
            identity_only["available"],
            json!({"project_writes": false, "claims": false, "a2a": true, "staff_start": false})
        );

        server.set_session_identity(None, Some("readiness-fixture".to_string()), None);
        let ready = session_readiness(&server);
        assert_eq!(ready["ready"], json!(true));
        assert_eq!(ready["fix"], json!([]));
        assert!(readiness_markdown(&ready).is_none());
    }

    #[test]
    fn empty_briefing_says_why() {
        let none = json!([]);
        let some = json!([{"id": "m1"}]);
        assert!(briefing_empty_reason(&some, &none, None, false, false).is_none());
        assert!(briefing_empty_reason(&none, &none, None, false, false)
            .is_some_and(|r| r.contains("no project binding")));
        assert!(briefing_empty_reason(&none, &none, None, true, true)
            .is_some_and(|r| r.contains("matched")));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn single_briefing_seat_completes_nested_recall() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (server, project) =
            crate::tests::make_server_with_project_fixture("nested-recall-fixture");
        let _home =
            crate::test_support::EnvRestore::set_path("TACHI_HOME", &server.tachi_home_dir());
        let _workspace = crate::test_support::EnvRestore::set_path(
            "TACHI_PROJECT_ROOT",
            project.parent().unwrap().parent().unwrap(),
        );
        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action":"briefing", "project":"nested-recall-fixture", "compact":true,
            "format":"json", "query":"nested recall fixture", "scope":"memory", "enable_rerank":false,
        })).expect("briefing params");
        let seats = Arc::new(Semaphore::new(1));
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            handle_memory_briefing_with_seats(&server, &params, Vec::new(), seats.clone()),
        )
        .await
        .expect("nested recall must not share the enclosing seat")
        .expect("briefing");
        let body: Value = serde_json::from_str(&body).expect("briefing JSON");
        assert_eq!(body["status"], "completed");
        assert_eq!(
            body["binding"]["effective_named_project"],
            "nested-recall-fixture"
        );
        assert_eq!(seats.available_permits(), 1);
    }

    #[test]
    fn compact_relevance_floor_drops_low_scores_and_keeps_unscored_rows() {
        let rows = json!([
            {"id": "low", "relevance": 0.24},
            {"id": "floor", "relevance": BRIEFING_COMPACT_RELEVANCE_FLOOR},
            {"id": "score-low", "score": {"final": 0.10}},
            {"id": "score-high", "score": 0.80},
            {"id": "unscored", "summary": "no relevance"}
        ]);

        let filtered = apply_compact_relevance_floor(rows);
        let ids = filtered
            .as_array()
            .expect("filtered rows")
            .iter()
            .filter_map(|row| row.get("id").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["floor", "score-high", "unscored"]);
    }

    #[test]
    fn compact_sections_treat_null_as_empty() {
        let mut response = Map::new();

        insert_non_empty_compact_section(&mut response, "empty_null", Value::Null);
        insert_non_empty_compact_section(&mut response, "non_empty", json!({"count": 1}));

        assert!(!response.contains_key("empty_null"));
        assert!(response.contains_key("non_empty"));
    }

    #[test]
    fn wiki_failure_warning_survives_a_full_health_cap() {
        let mut warnings = (0..10)
            .map(|i| json!(format!("status warning {i}")))
            .collect::<Vec<_>>();
        ensure_priority_warnings(
            &mut warnings,
            &["wiki recall unavailable: leftover schema".to_string()],
            10,
        );
        assert_eq!(warnings.len(), 10);
        assert_eq!(
            warnings[0],
            json!("wiki recall unavailable: leftover schema")
        );
        push_warning_capped(&mut warnings, "another status warning", 10);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.as_str() == Some("wiki recall unavailable: leftover schema")),
            "a later capped push must not evict the leftover wiki refuse: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn unqueried_project_briefing_returns_freshest_active_memories_across_languages() {
        let (server, _home) = crate::tests::make_server_with_temp_home();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("recent-orientation-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let project = server
            .resolve_or_register_workspace_root(repo.to_str().unwrap())
            .unwrap();
        server
            .with_named_project_store(&project, |store| {
                let mut stale_english = crate::tests::make_entry("june-english-fossil");
                stale_english.path = "/engineering/tachi/cycle-plan".into();
                stale_english.summary =
                    "Current task recent decisions blockers next steps from June".into();
                stale_english.text = stale_english.summary.clone();
                stale_english.timestamp = "2026-06-28T14:26:31Z".into();
                stale_english.valid_from = stale_english.timestamp.clone();
                store.upsert(&stale_english).map_err(|e| e.to_string())?;

                let mut superseded_recent = crate::tests::make_entry("dec-superseded");
                superseded_recent.path = "/decisions/sigil/old".into();
                superseded_recent.summary = "已被取代的 12 月旧结论".into();
                superseded_recent.text = superseded_recent.summary.clone();
                superseded_recent.timestamp = "2026-12-14T10:00:00Z".into();
                superseded_recent.valid_from = superseded_recent.timestamp.clone();
                store
                    .upsert(&superseded_recent)
                    .map_err(|e| e.to_string())?;

                let mut eval_noise = crate::tests::make_entry("dec-eval-noise");
                eval_noise.path = "/eval/2026-12-15/run-1".into();
                eval_noise.summary = "评测噪声不应混入常规记忆区".into();
                eval_noise.text = eval_noise.summary.clone();
                eval_noise.timestamp = "2026-12-15T06:00:00Z".into();
                eval_noise.valid_from = eval_noise.timestamp.clone();
                store.upsert(&eval_noise).map_err(|e| e.to_string())?;

                let mut fresh_chinese = crate::tests::make_entry("dec-chinese-fresh");
                fresh_chinese.path = "/eng/ci/nextest-reuse".into();
                fresh_chinese.summary =
                    "2026-12-15 同树 PR 与 main 复用全量 nextest 结果并校验 acceptance 标记".into();
                fresh_chinese.text = fresh_chinese.summary.clone();
                fresh_chinese.timestamp = "2026-12-15T07:15:22Z".into();
                fresh_chinese.valid_from = fresh_chinese.timestamp.clone();
                store.upsert(&fresh_chinese).map_err(|e| e.to_string())?;
                store
                    .supersede_memory("dec-superseded", "dec-chinese-fresh")
                    .map_err(|e| e.to_string())
                    .map(|_| ())
            })
            .unwrap();

        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action": "briefing",
            "project": project,
            "compact": true,
            "scope": "memory",
            "format": "json"
        }))
        .unwrap();
        let raw = crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&raw).unwrap();
        let ids: Vec<&str> = body["memories"]
            .as_array()
            .expect("memories array")
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(
            ids.first().copied(),
            Some("dec-chinese-fresh"),
            "freshest active CJK project memory must lead unqueried orientation: {body:#}"
        );
        assert!(
            !ids.contains(&"dec-superseded") && !ids.contains(&"dec-eval-noise"),
            "superseded and eval rows must stay excluded: {ids:?}"
        );
    }

    /// A daemon can hold a project DB open and still refuse an unbound
    /// session's implicit save: the briefing must not call that store bound.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // reason=Serialize process-wide TACHI_HOME and cwd overrides across the awaited briefing; expires=2027-03-07; owner=kckylechen1
    async fn briefing_does_not_call_a_daemon_held_project_store_bound_for_an_unbound_session() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (server, _) = crate::tests::make_server_with_project_fixture("held-open");
        let home = server.tachi_home_dir();
        let _home_env = crate::test_support::EnvRestore::set_path("TACHI_HOME", &home);
        let outside = tempfile::tempdir().expect("outside dir");
        let _cwd = crate::test_support::CwdRestore::set(outside.path());
        server.set_work_claim_connection(
            Some("antigravity".to_string()),
            "conn-static".to_string(),
            "self_asserted".to_string(),
        );

        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action": "briefing",
            "compact": true,
            "format": "json"
        }))
        .unwrap();
        let raw = crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(body["binding"]["project_store_bound"], json!(false));
        assert_eq!(body["write_status"], json!("unbound"));
        assert!(
            body["write_warning"]
                .as_str()
                .is_some_and(|w| w.contains("implicit project saves will be refused")),
            "{body}"
        );
    }

    /// Naming a project in the briefing call targets that call only. The same
    /// client's next save without a project is refused, so the briefing must
    /// keep saying so; a binding sent with the request metadata does count.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // reason=Serialize process-wide TACHI_HOME and cwd overrides across the awaited briefing; expires=2027-03-07; owner=kckylechen1
    async fn briefing_for_a_named_project_does_not_claim_the_session_is_bound() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let server = crate::tests::make_server();
        let home = server.tachi_home_dir();
        let _home_env = crate::test_support::EnvRestore::set_path("TACHI_HOME", &home);
        let outside = tempfile::tempdir().expect("outside dir");
        let _cwd = crate::test_support::CwdRestore::set(outside.path());
        crate::tests::create_named_project_db(&home, "widget");
        server.set_work_claim_connection(
            Some("antigravity".to_string()),
            "conn-call-target".to_string(),
            "self_asserted".to_string(),
        );

        let call = json!({
            "action": "briefing", "project": "widget", "compact": true, "format": "json"
        });
        let mut arguments = call.as_object().cloned();
        let targeted = server
            .clone_for_admitted_call_target("tachi_memory", &mut arguments)
            .unwrap()
            .expect("the call is targeted at the named project");
        assert_eq!(targeted.session_project().as_deref(), Some("widget"));

        let mut save = json!({"action": "save", "text": "x"}).as_object().cloned();
        assert!(server
            .clone_for_admitted_call_target("tachi_memory", &mut save)
            .unwrap()
            .is_none());
        crate::session_identity::reject_unbound_cross_project_write(
            "tachi_memory",
            &save,
            server.session_project().as_deref(),
            "http",
        )
        .expect_err("the next save without a project is refused");

        let mut bound = server.clone();
        bound.request_project = Some("widget".to_string());
        for (caller, store_bound) in [(&targeted, false), (&bound, true)] {
            let raw = crate::facade_memory_ops::handle_tachi_memory(
                caller,
                serde_json::from_value(call.clone()).unwrap(),
            )
            .await
            .unwrap();
            let body: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                body["binding"]["project_store_bound"],
                json!(store_bound),
                "{body}"
            );
            let status = (!store_bound).then_some("unbound");
            assert_eq!(body["write_status"].as_str(), status, "{body}");
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // reason=Serialize process-wide TACHI_HOME and cwd overrides across the awaited briefing; expires=2027-03-07; owner=kckylechen1
    async fn briefing_surfaces_unbound_write_notice_and_same_prefix_project_ambiguities() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let server = crate::tests::make_server();
        let home = server.tachi_home_dir();
        let _home_env = crate::test_support::EnvRestore::set_path("TACHI_HOME", &home);
        // Detach cwd from any workspace DB so unbound posture is exercised cleanly.
        let outside = tempfile::tempdir().expect("outside dir");
        let _cwd = crate::test_support::CwdRestore::set(outside.path());

        server.set_work_claim_connection(
            Some("antigravity".to_string()),
            "conn-2586".to_string(),
            "self_asserted".to_string(),
        );

        let projects_dir = home.join("projects");
        // 1) Same physical DB under two generational names (gen-2/3 + gen-4).
        let shared_repo = outside.path().join("Quant_Analyzer_2026");
        let shared_db_dir = shared_repo.join(".tachi");
        std::fs::create_dir_all(&shared_db_dir).unwrap();
        let shared_db = shared_db_dir.join(memcore::MEMORY_DB_FILENAME);
        drop(memcore::MemoryStore::open(shared_db.to_str().unwrap()).unwrap());

        let gen3_name = "Quant_Analyzer_2026-a5c4bf5d";
        let gen4_name = "Quant_Analyzer_2026-64b4e4e2e5b3e54938151007";
        for alias in [gen3_name, gen4_name] {
            let dir = projects_dir.join(alias);
            std::fs::create_dir_all(&dir).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&shared_db, dir.join(memcore::MEMORY_DB_FILENAME)).unwrap();
            #[cfg(not(unix))]
            std::fs::copy(&shared_db, dir.join(memcore::MEMORY_DB_FILENAME)).unwrap();
        }

        // 2) Two distinct physical DBs sharing prefix `Hyperion`.
        for distinct in ["Hyperion-11111111", "Hyperion-222222222222222222222222"] {
            let dir = projects_dir.join(distinct);
            std::fs::create_dir_all(&dir).unwrap();
            let db = dir.join(memcore::MEMORY_DB_FILENAME);
            drop(memcore::MemoryStore::open(db.to_str().unwrap()).unwrap());
        }

        let params: TachiMemoryParams = serde_json::from_value(json!({
            "action": "briefing",
            "compact": true,
            "format": "json"
        }))
        .unwrap();
        let raw = crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(body["binding"]["project_store_bound"], json!(false));
        assert_eq!(body["write_status"], json!("unbound"));
        assert!(body["write_warning"]
            .as_str()
            .is_some_and(|w| w.contains("project=<absolute workspace path>")));

        let available: Vec<&str> = body["available_projects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        #[cfg(unix)]
        {
            assert!(
                available.contains(&gen4_name) && !available.contains(&gen3_name),
                "same-store aliases must collapse to canonical gen-4 name: {available:?}"
            );
        }
        assert!(
            available.contains(&"Hyperion-11111111")
                && available.contains(&"Hyperion-222222222222222222222222"),
            "distinct stores must remain selectable: {available:?}"
        );

        let ambiguities = body["project_ambiguities"].as_array().expect("ambiguities");
        assert!(
            ambiguities
                .iter()
                .any(|item| item["prefix"] == json!("Hyperion")
                    && item["kind"] == json!("same_prefix_multiple_stores")),
            "expected same_prefix_multiple_stores for Hyperion: {ambiguities:?}"
        );
        #[cfg(unix)]
        assert!(
            ambiguities
                .iter()
                .any(|item| item["prefix"] == json!("Quant_Analyzer_2026")
                    && item["kind"] == json!("same_store_multiple_names")
                    && item["canonical_project"] == json!(gen4_name)),
            "expected same_store_multiple_names for Quant_Analyzer_2026: {ambiguities:?}"
        );
        assert!(body["health"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("Hyperion"))));
    }

    /// Ten look-alike pairs fill the warning list on their own. The one shared
    /// name must still be reported, and the reader told that lines are missing.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // reason=Serialize process-wide TACHI_HOME and cwd overrides across the awaited briefing; expires=2027-03-07; owner=kckylechen1
    async fn briefing_markdown_keeps_every_kind_of_project_name_warning() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let server = crate::tests::make_server();
        let home = server.tachi_home_dir();
        let _home_env = crate::test_support::EnvRestore::set_path("TACHI_HOME", &home);
        let outside = tempfile::tempdir().expect("outside dir");
        let _cwd = crate::test_support::CwdRestore::set(outside.path());
        let mut entries = Vec::new();
        for suffix in ["11111111", "22222222"] {
            let db = outside
                .path()
                .join(suffix)
                .join(memcore::MEMORY_DB_FILENAME);
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            drop(memcore::MemoryStore::open(db.to_str().unwrap()).unwrap());
            let names = (1..=10).map(|n| format!("p{n:02}-{suffix}"));
            for name in names.chain(["ledger".to_string()]) {
                entries.push(json!({
                    "path": &db, "role": "project", "owner": "test", "schema_kind": "tachi",
                    "vec_enabled": false, "allow_write": true, "last_doctor_at": "",
                    "last_classification": "", "scope_hint": format!("project:{name}"),
                }));
            }
        }
        std::fs::write(
            home.join("manifest.json"),
            json!({ "schema_version": 1, "generated_at": "", "dbs": entries }).to_string(),
        )
        .unwrap();
        let mut briefings = Vec::new();
        for format in ["json", "markdown"] {
            let params = json!({
                "action": "briefing", "project": "p01-11111111", "compact": true, "format": format
            });
            briefings.push(
                crate::facade_memory_ops::handle_tachi_memory(
                    &server,
                    serde_json::from_value(params).unwrap(),
                )
                .await
                .unwrap(),
            );
        }

        let body: Value = serde_json::from_str(&briefings[0]).unwrap();
        let all = body["project_ambiguities"].as_array().expect("ambiguities");
        assert!(all.len() > 10, "{all:#?}");
        let lines: Vec<&str> = briefings[1]
            .lines()
            .filter_map(|line| line.strip_prefix("[!] binding: "))
            .collect();
        assert!(lines.len() <= 10, "{lines:#?}");
        let (shown, omitted): (Vec<&Value>, Vec<&Value>) = all
            .iter()
            .partition(|item| lines.contains(&item["warning"].as_str().unwrap()));
        for kind in [
            "same_prefix_multiple_stores",
            "same_name_multiple_stores",
            "same_store_multiple_names",
        ] {
            assert!(
                shown.iter().any(|item| item["kind"] == json!(kind)),
                "no {kind} warning in {lines:#?}"
            );
        }
        let count = format!("{} more project-name warning(s) not shown", omitted.len());
        assert!(
            lines.iter().any(|line| line.starts_with(&count)),
            "{count}: {lines:#?}"
        );
    }
}
