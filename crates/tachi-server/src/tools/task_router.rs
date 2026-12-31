use super::*;

pub(super) async fn handle_tachi_task_facade(
    server: &MemoryServer,
    mut params: TachiTaskParams,
) -> Result<String, String> {
    params.flow_id = crate::task_lifecycle::ownership::normalize_flow_id(params.flow_id.as_deref());
    // F4 (#913): typed action enum. `action` (wire string) is kept for arm
    // labels/response formatting; the dispatch below matches on
    // `params.action` (the enum) directly and exhaustively — no `_ =>`
    // catch-all — so a new `TachiTaskAction` variant fails to COMPILE here
    // until it is explicitly routed, instead of silently round-tripping
    // through an "Invalid action" string match a new variant could slip past
    // (#919 concern).
    let action = params.action.as_str().to_string();
    reject_delegate_task_action(server, &action)?;
    if matches!(
        params.action,
        TachiTaskAction::Complete | TachiTaskAction::Adjudicate
    ) {
        crate::task_lifecycle::ownership::producer_preflight(server, params.flow_id.as_deref())?;
    }
    if matches!(
        params.action,
        TachiTaskAction::Board | TachiTaskAction::Brief
    ) {
        crate::staffing_ops::presence::report_task_context(server, &params)?;
    } else if params.session_id.is_some() && params.action != TachiTaskAction::Brief {
        return Err("session_id is supported only by brief/board".into());
    }
    let raw = match params.action {
        TachiTaskAction::Brief => return handle_tachi_feature_briefing(server, &params).await,
        TachiTaskAction::Complete => {
            let dispatch_defaults = params
                .dispatch_id
                .as_deref()
                .filter(|dispatch_id| !dispatch_id.trim().is_empty())
                .and_then(|dispatch_id| {
                    read_dispatch_defaults_for_complete_with_flow(
                        &server.tachi_home_dir(),
                        params.flow_id.as_deref(),
                        dispatch_id,
                    )
                });
            let task = params
                .task
                .clone()
                .or_else(|| {
                    dispatch_defaults
                        .as_ref()
                        .and_then(|defaults| defaults.task.clone())
                })
                .ok_or_else(|| {
                    "task is required when action='complete' (or provide a dispatch_id with a readable run status/card)".to_string()
                })?;
            let agent = params
                .agent
                .clone()
                .or_else(|| {
                    dispatch_defaults
                        .as_ref()
                        .and_then(|defaults| defaults.agent.clone())
                })
                .ok_or_else(|| {
                    "agent is required when action='complete' (or provide a dispatch_id with a readable run status/card)".to_string()
                })?;
            let outcome = params
                .outcome
                .clone()
                .ok_or_else(|| "outcome is required when action='complete'".to_string())?;
            let complete_params = TachiCompleteParams {
                task_id: params.task_id.clone(),
                task,
                agent,
                outcome,
                task_type: params.task_type.clone(),
                profile: params.profile.clone().or_else(|| {
                    dispatch_defaults
                        .as_ref()
                        .and_then(|defaults| defaults.profile.clone())
                }),
                risk: params.risk.clone(),
                duration_ms: params.duration_ms,
                skills_used: params.skills_used.clone(),
                cost_tokens: params.cost_tokens,
                cost_usd: params.cost_usd,
                quality_score: params.quality_score,
                notes: params.notes.clone(),
                trajectory: params.trajectory.clone(),
                diff: params.diff.clone(),
                worktree: params.worktree.clone(),
                subagents: params.subagents.clone(),
                eval_run_ids: params.eval_run_ids.clone(),
                feedback_rules_applied: params.feedback_rules_applied.clone(),
                dispatch_id: params.dispatch_id.clone(),
                flow_id: params.flow_id.clone(),
                issue_ref: params.issue_ref.clone(),
                pr_ref: params.pr_ref.clone(),
                evidence_refs: params.evidence_refs.clone(),
                tests_run: params.tests_run.clone(),
                diff_present: params.diff_present,
                scope: params.scope.clone(),
                project: params.project.clone(),
                format: params.format.clone(),
                signatures: params.signatures.clone(),
                rulings: params.rulings.clone(),
                adjudication: params.adjudication.clone(),
            };
            // #1041 B7: forward the REAL wire explicitness signal —
            // `TachiCompleteParams.project` here can be a transport-injected
            // default (`tachi_task` IS in
            // `session_identity::project_defaults_to_bound_project`'s list),
            // and `TachiCompleteParams` itself has no field to carry that
            // distinction across this bridge.
            crate::complete_ops::handle_tachi_complete(
                server,
                complete_params,
                params.project_explicit,
            )
            .await
        }
        TachiTaskAction::Board => {
            if let Some(section) = crate::task_lifecycle::scoped_work_read_section(server, &params)
            {
                // Genuine legacy claims remain visible on the project board:
                // `work_claim_board` lists only unbound (canonical_project IS
                // NULL) rows, so the advisory compatibility view carries no
                // cross-project leakage. Omitting it here hid every legacy
                // claim from a project-bound reader (#2161: "missing target
                // retains genuine legacy claims").
                let claims = crate::claims_ops::work_claim_board(server)?;
                let mut board = json!({"board":"project_work","work_read_model":section,
                            "staff":crate::staffing_ops::presence::task_roster(server, params.project.as_deref(), params.flow_id.as_deref(), params.limit.unwrap_or(20)),
                            "work_claims":claims["work_claims"],
                            "github_state":claims["github_state"]});
                crate::a2a_ops::add_board_discussions(
                    server,
                    params.project.as_deref(),
                    &mut board,
                );
                #[cfg(unix)]
                if params.flow_id.is_none()
                    && params.issue_ref.is_none()
                    && board["work_read_model"]["available"] == true
                {
                    if let Some(observation) = crate::remote_a2a::observation(
                        server,
                        board["work_read_model"]["scope"]["project"].as_str(),
                    )
                    .await
                    {
                        board["remote_presence"] = observation;
                    }
                }
                let raw = serde_json::to_string(&board).map_err(|e| e.to_string())?;
                return format_facade_response(
                    "Tachi task board",
                    "board",
                    &raw,
                    params.format.as_deref(),
                    params.verbose.unwrap_or(false),
                );
            }
            let board_project = params.project.clone().or_else(|| {
                if server.session_project().is_none() && !server.has_project_db() {
                    params
                        .cwd
                        .as_deref()
                        .map(str::trim)
                        .filter(|cwd| !cwd.is_empty() && !cwd.chars().any(char::is_control))
                        .and_then(|cwd| server.resolve_existing_workspace_project(cwd).ok())
                } else {
                    None
                }
            });
            let board_params = TachiBoardParams {
                state_filter: params.state_filter.clone(),
                limit: params.limit,
                project: board_project,
                flow_id: params.flow_id.clone(),
                verbose: params.verbose,
            };
            let mut board: serde_json::Value = serde_json::from_str(
                &crate::dispatch_ops::handle_tachi_board(server, board_params).await?,
            )
            .map_err(|err| format!("parse dispatch board: {err}"))?;
            let claims = crate::claims_ops::work_claim_board(server)?;
            if let Some(target) = board.as_object_mut() {
                target.insert("work_claims".to_string(), claims["work_claims"].clone());
                target.insert("github_state".to_string(), claims["github_state"].clone());
                if let Some(reference) = crate::claims_ops::current_admission_receipt_ref(server)? {
                    target.insert("admission_receipt_ref".to_string(), json!(reference));
                }
                // Unbound callers retain the advisory compatibility view.
            }
            crate::a2a_ops::add_board_discussions(server, params.project.as_deref(), &mut board);
            serde_json::to_string(&board).map_err(|err| format!("serialize task board: {err}"))
        }
        TachiTaskAction::Claim => {
            serde_json::to_string(&crate::claims_ops::handle_task_claim(server, &params)?)
                .map_err(|err| err.to_string())
        }
        TachiTaskAction::Release => {
            serde_json::to_string(&crate::claims_ops::handle_task_release(server, &params)?)
                .map_err(|err| err.to_string())
        }
        TachiTaskAction::Heartbeat => {
            serde_json::to_string(&crate::claims_ops::handle_task_heartbeat(server, &params)?)
                .map_err(|err| err.to_string())
        }
        TachiTaskAction::Handoff => {
            serde_json::to_string(&crate::claims_ops::handle_task_handoff(server, &params)?)
                .map_err(|err| err.to_string())
        }
        TachiTaskAction::Status => {
            // #1712 C1b-1: dispatch_id keeps the original flat status
            // snapshot, including its exact field order and optional ACPX /
            // result branches. Any supplied dispatch_id wins over lifecycle
            // selectors so an invalid id preserves the old lookup error
            // rather than silently falling through to the cycle view.
            if params.dispatch_id.is_some()
                || (params.flow_id.is_none()
                    && params.issue_ref.is_none()
                    && params.pr_ref.is_none())
            {
                handle_tachi_task_status(server, &params).await
            } else {
                let cycle_raw =
                    crate::task_lifecycle::handle_task_cycle_status(server, &params).await?;
                let cycle: serde_json::Value = serde_json::from_str(&cycle_raw)
                    .map_err(|err| format!("parse lifecycle status response: {err}"))?;
                serde_json::to_string(&serde_json::json!({
                    "status": "ok",
                    "verification": cycle.get("verification").cloned().unwrap_or(serde_json::Value::Null),
                    "events": cycle.get("events").cloned().unwrap_or(serde_json::Value::Null),
                    "cycle": cycle,
                }))
                .map_err(|err| err.to_string())
            }
        }
        TachiTaskAction::Intake => crate::task_lifecycle::handle_task_intake(server, &params).await,
        TachiTaskAction::Adjudicate => {
            let adjudication = params
                .adjudication
                .clone()
                .ok_or_else(|| "adjudication is required when action='adjudicate'".to_string())?;
            let result = crate::complete_ops::dispatch_outcome::record_posthoc_adjudication(
                server,
                params.outcome_id.as_deref(),
                params.dispatch_id.as_deref(),
                &adjudication,
                &params.signatures,
                params.project.as_deref(),
                params.scope.as_deref(),
            );
            serde_json::to_string(&result).map_err(|e| format!("serialize adjudicate result: {e}"))
        }
    }?; // No `_ =>` catch-all: `TachiTaskAction` is exhaustively matched above
        // (#919 concern) — a new variant fails to compile here until it is
        // explicitly routed, instead of silently returning "Invalid action" for
        // a value that already deserialized successfully.
    if action == "complete" && crate::facade_memory_ops::wants_full_format(params.format.as_deref())
    {
        return Ok(raw);
    }
    format_facade_response(
        &format!("Tachi task {}", action),
        &action,
        &raw,
        params.format.as_deref(),
        params.verbose.unwrap_or(false),
    )
}

/// Defense-in-depth for the task facade; primary gate is F3
/// `facade_action_allowed` in `call_tool` (covers the MCP path). Direct
/// internal calls to `handle_tachi_task_facade` still hit this — same
/// pattern as `skill_facade::reject_delegate_skill_action` (#919 concern:
/// `tachi_task` previously forwarded straight to the router with no
/// handler-level re-check).
fn reject_delegate_task_action(server: &MemoryServer, action: &str) -> Result<(), String> {
    if !tachi_hub::facade_action_allowed("tachi_task", Some(action), server.active_tool_profile()) {
        return Err(format!(
            "tachi_task(action='{action}') is not available to the active tool profile; delegate workers may use 'complete', 'status', 'board', or 'brief'."
        ));
    }
    Ok(())
}
