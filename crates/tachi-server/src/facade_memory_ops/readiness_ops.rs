//! Alert, ask, and readiness handlers for `tachi_memory`.
//! Consolidate lifecycle lives in `consolidate_ops` (#775).

use super::current_work_anchor::{
    compute_anchor_gated_confidence, extract_exact_issue_anchors, overall_grounding_status,
    prepend_anchor_evidence_rows, resolve_current_work_anchors, unresolved_number_anchors,
};
use super::evidence_format::{
    build_evidence_summary, evidence_rows, format_agent_status, json_string, sections_to_evidence,
    wants_json, MARKDOWN_EVIDENCE_LIMIT,
};
use crate::agent_markdown;
use crate::facade_search_ops::{
    collect_tachi_search_sections_detailed, SearchView, PROJECT_MATCH_NOTE,
};
use crate::tool_params::*;
use crate::MemoryServer;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

pub(crate) async fn handle_memory_alerts(
    server: &MemoryServer,
    params: &TachiMemoryParams,
) -> Result<String, String> {
    let mut warnings = crate::status_ops::collect_alert_health(server)
        .await
        .warnings;
    let wiki_counts = match crate::wiki_ops::wiki_hygiene_counts(server).await {
        Ok(counts) => counts,
        Err(err) => {
            warnings.push(format!("wiki hygiene unavailable: {err}"));
            json!({
                "orphans": 0,
                "stale_nodes": 0,
                "duplicates": 0,
                "pending_review": 0,
            })
        }
    };
    if wants_json(params.format.as_deref()) {
        return json_string(&json!({
            "status": "completed",
            "warnings": warnings,
            "wiki_counts": wiki_counts,
        }));
    }
    Ok(agent_markdown::format_alerts(&warnings, &wiki_counts))
}

// ---------------------------------------------------------------------------
// Ask
// ---------------------------------------------------------------------------

pub(crate) async fn handle_memory_ask(
    server: &MemoryServer,
    params: &TachiMemoryParams,
    context_symbols: Vec<String>,
) -> Result<String, String> {
    let query = params
        .query
        .clone()
        .or_else(|| params.text.clone())
        .ok_or_else(|| "query or text is required when action='ask'".to_string())?;
    // Runtime DB paths remain authoritative over historical memory evidence.
    let runtime_binding = runtime_db_binding(server);

    // #1071 fix-round checkpoint 1: exact-anchor extraction/resolution must
    // happen before EVERY confidence-return path, including the runtime-DB
    // fast path below — a query can simultaneously name an exact anchor
    // ("what is the current db path for owner/repo#1234?") and ask about
    // the runtime binding; the anchor-gating rule still applies to that
    // query's confidence even though the runtime-path answer itself is
    // authoritative and unaffected. See `current_work_anchor` module doc
    // for the frozen-contract basis and documented scope gaps (issue
    // anchors only, no bare `#N`).
    let exact_anchor_targets = extract_exact_issue_anchors(&query);
    let mut required_anchors = if exact_anchor_targets.is_empty() {
        Vec::new()
    } else {
        resolve_current_work_anchors(server, &exact_anchor_targets).await
    };
    required_anchors.extend(unresolved_number_anchors(&query));
    let grounding_status = overall_grounding_status(&required_anchors);

    if is_runtime_db_path_query(&query) {
        return answer_runtime_db_path_query(
            &query,
            &runtime_binding,
            params.format.as_deref(),
            &required_anchors,
            grounding_status,
        );
    }

    let json_output = wants_json(params.format.as_deref());
    let mut top_k = params.top_k.clamp(1, 10);
    if !json_output {
        // Required anchors precede memory and keep their existing priority.
        top_k = top_k.min(
            MARKDOWN_EVIDENCE_LIMIT
                .saturating_sub(required_anchors.len())
                .max(1),
        );
    }
    let search_params = TachiSearchParams {
        conversation_scope: params.conversation_scope.clone(),
        auto_conversation_scope: params.auto_conversation_scope,
        multi_evidence_pack: params.multi_evidence_pack,
        query: query.clone(),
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
        keywords: params.keywords.clone(),
        tag_match: params.tag_match,
        after: params.after.clone(),
        before: params.before.clone(),
        limit: params.limit,
        offset: params.offset,
        include_archived: params.include_archived,
        include_training: params.include_training,
        enable_rerank: params.enable_rerank,
        as_of: params.as_of.clone(),
        include_superseded: params.include_superseded,
        include_test: params.include_test,
    };
    let result =
        collect_tachi_search_sections_detailed(server, &search_params, None, SearchView::Compact)
            .await;
    let cross_store = result.has_global_supplement();
    let mut evidence = sections_to_evidence(&result.sections)?;
    if let Some(rows) = evidence.as_array_mut() {
        if cross_store && rows.len() > top_k {
            // Wiki may be interleaved ahead of either memory. Reserve the
            // first project note and global note, preserving relative order.
            let mut remaining = top_k - 2;
            let mut have_project = false;
            rows.retain(|row| {
                if row["section"] == "Memory" && (row["db"] == "global" || !have_project) {
                    have_project |= row["db"] == "project";
                    true
                } else if remaining > 0 {
                    remaining -= 1;
                    true
                } else {
                    false
                }
            });
        } else {
            // Memory and Wiki each have a search limit. Ask returns one list.
            rows.truncate(top_k);
        }
    }
    const CROSS_STORE_HINT: &str = "Evidence spans project and global memory. Set `project` for one project or `read_library=global` for the global layer.";
    let evidence = inject_project_tags(evidence);

    // #1071: `required_anchors`/`grounding_status` were already resolved
    // above (before the runtime-DB fast path) — see checkpoint 1's fix
    // comment there. Reused here, not re-extracted, so a live-resolved (or
    // live-failed) anchor overrides the generic evidence-volume confidence
    // heuristic — never the reverse.
    let evidence = prepend_anchor_evidence_rows(evidence, &required_anchors);

    let mut thinking = build_evidence_summary("ask", &query, &evidence);
    let anchor_confidence = if required_anchors.is_empty() {
        None
    } else {
        Some(compute_anchor_gated_confidence(&required_anchors))
    };
    if let Some(confidence) = anchor_confidence {
        if let Some(obj) = thinking.as_object_mut() {
            obj.insert("confidence".to_string(), json!(confidence));
            if confidence == "low" {
                if let Some(gaps) = obj.get_mut("gaps").and_then(Value::as_array_mut) {
                    for anchor in required_anchors.iter().filter(|anchor| {
                        anchor.grounding_status == GroundingStatusV1::MissingAnchor
                    }) {
                        for reason in &anchor.contradictions {
                            gaps.push(json!(format!(
                                "current-work anchor {} unresolved: {}",
                                anchor.source_ref, reason.description
                            )));
                        }
                    }
                }
            }
        }
    }

    let missing = crate::memory_search_ops::project_recall_missing(
        server,
        params.project.as_deref(),
        params.read_library,
    );
    if json_output {
        let mut response = json!({
            "status": "completed",
            "query": query,
            "evidence": evidence,
            "thinking": thinking,
            "synthesis": null,
            "runtime": runtime_binding,
            "cross_store": cross_store,
            "cross_store_hint": cross_store.then_some(CROSS_STORE_HINT),
            "grounding_status": grounding_status.as_str(),
            "required_anchors": required_anchors,
        });
        if let Some(coverage) = result.library_coverage {
            response["library_coverage"] = coverage;
        }
        if missing {
            crate::memory_search_ops::mark_partial_recall(
                response.as_object_mut().expect("ask object"),
            );
        }
        return json_string(&response);
    }
    let mut fields: Vec<(&str, String)> = vec![
        ("status", "completed".to_string()),
        ("query", query),
        (
            "evidence",
            format!("{} hit(s)", evidence_rows(&evidence).len()),
        ),
        (
            "confidence",
            thinking
                .get("confidence")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_string(),
        ),
        (
            "project_db",
            runtime_binding
                .get("project_db")
                .and_then(Value::as_str)
                .unwrap_or("(none)")
                .to_string(),
        ),
        (
            "global_db",
            runtime_binding
                .get("global_db")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
        ),
    ];
    if result.library_coverage.is_some() {
        fields.push(("library_coverage", PROJECT_MATCH_NOTE.to_string()));
    }
    if missing {
        fields.insert(
            0,
            (
                "recall_status",
                format!(
                    "partial — {}",
                    crate::memory_search_ops::PROJECT_RECALL_WARNING
                ),
            ),
        );
    }
    if !required_anchors.is_empty() {
        fields.push(("grounding_status", grounding_status.as_str().to_string()));
    }
    if cross_store {
        fields.push(("cross_store", CROSS_STORE_HINT.to_string()));
    }
    Ok(format_agent_status(
        "Tachi ask",
        &fields,
        Some(&evidence),
        None,
    ))
}

/// Authoritative live DB paths from the running server (not memory evidence).
fn runtime_db_binding(server: &MemoryServer) -> Value {
    json!({
        "global_db": server.global_db_path_buf().display().to_string(),
        "project_db": server.project_db_path_buf().map(|p| p.display().to_string()),
        "single_db_mode": !server.has_project_db(),
        "source": "runtime_binding",
    })
}

/// True when the question is about which memory DB path is currently active.
fn is_runtime_db_path_query(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    let asks_path = q.contains("memory.db")
        || q.contains("db path")
        || q.contains("database path")
        || q.contains("which database")
        || q.contains("which db")
        || q.contains("current db")
        || q.contains("active db")
        || (q.contains("project db") && (q.contains("path") || q.contains("where")))
        || (q.contains("global db") && (q.contains("path") || q.contains("where")));
    if !asks_path {
        return false;
    }
    q.contains("where is")
        || q.contains("what is")
        || q.contains("which")
        || q.contains("current")
        || q.contains("active")
        || q.contains("runtime")
        || q.contains("using")
}

/// #1071 fix-round checkpoint 1: `required_anchors`/`grounding_status` are
/// resolved by the caller BEFORE it decides to route into this fast path
/// (see `handle_memory_ask`), so a query that both asks about the runtime
/// DB path AND names an exact anchor still gets its confidence gated on
/// that anchor's resolution — the runtime-binding answer text itself is
/// unaffected (it's a different, always-authoritative claim), only
/// `confidence`/`grounding_status` reflect the anchor outcome.
fn answer_runtime_db_path_query(
    query: &str,
    runtime_binding: &Value,
    format: Option<&str>,
    required_anchors: &[RecallEvidenceV1],
    grounding_status: GroundingStatusV1,
) -> Result<String, String> {
    let global = runtime_binding
        .get("global_db")
        .and_then(Value::as_str)
        .unwrap_or("");
    let project = runtime_binding
        .get("project_db")
        .and_then(Value::as_str)
        .unwrap_or("(none — single-DB / global-only)");
    let answer = format!(
        "Authoritative runtime binding (not from memory evidence):\n\
         - global_db: {global}\n\
         - project_db: {project}\n\
         This runtime binding is authoritative. Memory hits mentioning other paths are historical and may be stale."
    );
    let confidence = if required_anchors.is_empty() {
        "high"
    } else {
        compute_anchor_gated_confidence(required_anchors)
    };
    // The runtime binding itself is authoritative, but a mixed query that
    // also names an unresolved current-work anchor cannot represent the
    // whole answer as verified-current. Keep the authority scope explicit.
    let current_fact_status = if grounding_status == GroundingStatusV1::Grounded {
        "verified_current"
    } else {
        "not_verified_current"
    };
    let gaps: Vec<Value> = if confidence == "low" {
        required_anchors
            .iter()
            .filter(|anchor| anchor.grounding_status == GroundingStatusV1::MissingAnchor)
            .flat_map(|anchor| {
                anchor.contradictions.iter().map(move |reason| {
                    json!(format!(
                        "current-work anchor {} unresolved: {}",
                        anchor.source_ref, reason.description
                    ))
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    if wants_json(format) {
        return json_string(&json!({
            "status": "completed",
            "query": query,
            "evidence": [],
            "thinking": {
                "confidence": confidence,
                "gaps": gaps,
                "basis": "runtime_binding",
                "current_fact_status": current_fact_status,
                "current_fact_scope": "runtime_db_binding",
            },
            "synthesis": {
                "status": "completed",
                "answer": answer,
                "source": "runtime_binding",
            },
            "runtime": runtime_binding,
            "grounding_status": grounding_status.as_str(),
            "required_anchors": required_anchors,
        }));
    }
    let mut fields = vec![
        ("status", "completed".to_string()),
        ("query", query.to_string()),
        ("confidence", confidence.to_string()),
        ("basis", "runtime_binding".to_string()),
        ("current_fact_status", current_fact_status.to_string()),
        ("current_fact_scope", "runtime_db_binding".to_string()),
        ("project_db", project.to_string()),
        ("global_db", global.to_string()),
    ];
    if !required_anchors.is_empty() {
        fields.push(("grounding_status", grounding_status.as_str().to_string()));
    }
    Ok(format_agent_status(
        "Tachi ask",
        &fields,
        None,
        Some(&answer),
    ))
}

/// Preserve the originating store alongside each evidence row.
fn inject_project_tags(evidence: Value) -> Value {
    let Value::Array(rows) = evidence else {
        return evidence;
    };
    let tagged: Vec<Value> = rows
        .into_iter()
        .map(|mut row| {
            let db = row
                .get("db")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            if let Some(obj) = row.as_object_mut() {
                obj.insert("project_db".to_string(), Value::String(db));
            }
            row
        })
        .collect();
    Value::Array(tagged)
}
