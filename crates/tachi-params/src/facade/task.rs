use super::{
    string_enum_schema, AdjudicationParams, CompletionPredicate, DispatchMcpAccessParams,
    RulingRecordParams, SignatureRecordParams, TachiSubagentEvalParams, TachiTaskAction,
};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Why execution is leaving the host harness instead of using its native
/// subagent. Tachi is memory/ledger by default; these are the only admitted
/// exceptions for its legacy durable dispatch backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TachiDispatchReason {
    ExplicitUserRequest,
    DurableCrossSession,
    CrossDeviceRemote,
    NativeSubagentUnavailable,
}

fn tachi_task_action_schema(
    generator: &mut rmcp::schemars::SchemaGenerator,
) -> rmcp::schemars::Schema {
    // #757: GH PR lifecycle is not accepted by tachi_task (retired with tachi_gh).
    // #1319-C2: worker launch/wait/cancel left Task; use tachi_staff instead.
    string_enum_schema(
        &super::action_enums::TachiTaskAction::primary_wire_strings(),
        "Required Tachi task facade action. Harness-native subagents are the default for ordinary local delegation; worker launch is tachi_staff(action='start'), not tachi_task. action='brief' returns the feature-scoped handoff and layered source board; action='status'/'board' read existing worker state, while status also returns the lifecycle read model when flow_id, issue_ref, or pr_ref is supplied (Task is a unified work read model, not a worker-status authority); action='complete' records eval; action='adjudicate' records a post-hoc terminal judgment on an existing outcome; action='intake' binds issues.",
        generator,
    )
}

// ─── Facade: task (briefing / status / board / lifecycle / claims) ───────────

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TachiTaskParams {
    /// Primary actions (F4 enum): intake, claim, heartbeat, handoff, release,
    /// board, status, complete, adjudicate, brief.
    /// Worker launch/wait/cancel left Task in #1319-C2 — use
    /// tachi_staff(action='start'|'status') for worker lifecycle.
    /// action="intake" binds a GitHub issue to a flow.
    /// action="status" with flow_id/issue_ref/pr_ref is a read-only lifecycle model;
    /// dispatch_id takes precedence and preserves the flat status snapshot.
    // Lifecycle responses also carry the CurrentTruth→WorkReadModel projection
    // for exact requested issue/PR identities and admitted links. Item views
    // share a work token/revision; legacy heuristics are non-authoritative.
    /// GitHub PR and closure lifecycle actions were retired (#757, #1713, tachi_gh removal).
    #[schemars(schema_with = "tachi_task_action_schema")]
    pub action: TachiTaskAction,
    /// JSON by default. Use markdown for text. Intake and complete accept full for details.
    #[serde(default)]
    pub format: Option<String>,
    /// [board|status] Full details. Board expands terminal rows and includes identity and acpx_events.
    #[serde(default)]
    pub verbose: Option<bool>,
    // task text fields
    #[serde(default)]
    #[schemars(
        description = "[action=brief|board] Short public work summary for session presence; never secrets or raw prompts. [action=complete|intake] Task description."
    )]
    pub task: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Requesting agent label; brief/board publish it as self-reported presence, never as admitted AgentIdentity."
    )]
    pub agent_id: Option<String>,
    /// [brief|board] Stable conversation ID across reconnects and stateless calls. Never reuse it across conversations. Omit on dedicated sessions.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "Task area, e.g. rust or mcp.")]
    pub domain: Option<String>,
    #[serde(default)]
    #[schemars(description = "Task recall path prefix.")]
    pub path_prefix: Option<String>,
    #[serde(default)]
    #[schemars(description = "Maximum context fragments.")]
    pub top_k: Option<usize>,
    // feature briefing fields
    #[serde(default)]
    #[schemars(description = "Canonical documents for task context and lifecycle records.")]
    pub doc_paths: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Canonical specs, separate from memory and Wiki.")]
    pub spec_paths: Vec<String>,
    #[serde(default)]
    #[schemars(description = "[brief] Include global context. Default false.")]
    pub include_global: bool,
    // #527: agent-facing default is compact when omitted; set false for full boards.
    // For status, explicit compact=true omits whole snapshot bodies, event replay,
    // and cached free-form content while retaining decision evidence and nulls.
    // Omitted/false preserves full status. Intake defaults to body-free receipts;
    // format=full retains its whole snapshot.
    #[serde(default)]
    #[schemars(
        description = "[brief] Default true. Set false for a full board. [status] True omits bodies and replay."
    )]
    pub compact: Option<bool>,
    // complete fields
    #[serde(default)]
    #[schemars(
        description = "[action=complete] Agent backend that ran the completed task, e.g. claude, codex, grok, kimi. When omitted, the dispatched run's agent is used (requires a readable dispatch_id)."
    )]
    pub agent: Option<String>,
    /// [action=complete] Outcome: success | failure | partial | aborted.
    #[serde(default)]
    pub outcome: Option<String>,
    /// [action=complete] Optional task id.
    #[serde(default)]
    pub task_id: Option<String>,
    /// [action=complete] Standard task type, e.g. fix_request or plan_request.
    #[serde(default)]
    pub task_type: Option<String>,
    /// [action=complete] Execution duration in milliseconds.
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_u64_from_string_or_number"
    )]
    #[schemars(schema_with = "crate::coerce::opt_integer_from_string_or_number_schema")]
    pub duration_ms: Option<u64>,
    /// [action=complete] Skills actually used.
    #[serde(default)]
    pub skills_used: Vec<String>,
    /// [action=complete] Cost in tokens.
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_u64_from_string_or_number"
    )]
    #[schemars(schema_with = "crate::coerce::opt_integer_from_string_or_number_schema")]
    pub cost_tokens: Option<u64>,
    /// [action=complete] Cost in USD.
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_f64_from_string_or_number"
    )]
    #[schemars(schema_with = "crate::coerce::opt_number_from_string_or_number_schema")]
    pub cost_usd: Option<f64>,
    /// [action=complete] Quality score 0.0-1.0.
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_f64_from_string_or_number"
    )]
    #[schemars(schema_with = "crate::coerce::opt_number_from_string_or_number_schema")]
    pub quality_score: Option<f64>,
    /// [action=complete] Completion notes or summary.
    #[serde(default)]
    pub notes: Option<String>,
    /// [complete] Compact steps only. Omit raw transcripts.
    #[serde(default)]
    pub trajectory: Option<serde_json::Value>,
    /// [action=complete] Unified diff or patch evidence.
    #[serde(default)]
    pub diff: Option<String>,
    /// [action=complete] Structured subagent eval records.
    #[serde(default)]
    pub subagents: Vec<TachiSubagentEvalParams>,
    /// [complete] Mirror run IDs. Skip missing, unadjudicated, unusable, self-evaluated or human-overridden runs.
    #[serde(default)]
    pub eval_run_ids: Vec<String>,
    /// [complete] Applied feedback rule IDs.
    #[serde(default)]
    pub feedback_rules_applied: Vec<String>,
    /// [complete] Adjudicated error signatures for this role and vendor.
    #[serde(default)]
    pub signatures: Vec<SignatureRecordParams>,
    /// [complete] Leader decisions to keep as precedents.
    #[serde(default)]
    pub rulings: Vec<RulingRecordParams>,
    /// [complete|adjudicate] Append a judgment to the new or existing outcome.
    #[serde(default)]
    pub adjudication: Option<AdjudicationParams>,
    /// [action=complete] Evidence references for verification.
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    /// [action=complete] Verification commands run.
    #[serde(default)]
    pub tests_run: Vec<String>,
    /// [action=complete] Whether a diff was present; inferred from diff if absent.
    #[serde(default)]
    pub diff_present: Option<bool>,
    /// [action=complete] Target DB scope: global or project.
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Working directory used to resolve relative doc_paths/spec_paths and shared by task context/lifecycle records; also echoed into the brief packet."
    )]
    pub cwd: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub env_id: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub unmanaged_cwd: Option<bool>,
    #[serde(default)]
    #[schemars(skip)]
    pub skills: Vec<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub context_query: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_u64_from_string_or_number"
    )]
    #[schemars(
        schema_with = "crate::coerce::opt_integer_from_string_or_number_schema",
        description = "[status] ACP command timeout in seconds (default 30, max 300)."
    )]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    #[schemars(skip)]
    pub permission_profile: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub completion_predicate: Option<CompletionPredicate>,
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_u32_from_string_or_number"
    )]
    #[schemars(skip)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    #[schemars(skip)]
    pub sandbox: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub inject_tachi_mcp: Option<bool>,
    #[serde(default)]
    #[schemars(skip)]
    pub command: Vec<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub harness_transport: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub harness_server_url: Option<String>,
    #[serde(default)]
    #[schemars(description = "Named project library. Defaults to the bound workspace.")]
    pub project: Option<String>,
    /// The session boundary records whether the caller supplied `project`
    /// before it applies the session's default project (#1041).
    #[serde(default, rename = "__tachi_project_explicit")]
    #[schemars(skip)]
    pub project_explicit: bool,
    #[serde(default)]
    #[schemars(description = "[action=brief] Workflow stage hint, e.g. plan, build, review.")]
    pub stage: Option<String>,
    #[serde(default, alias = "dispatch_profile")]
    #[schemars(description = "Worker profile ID, distinct from the server tool profile.")]
    pub profile: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub credential_profiles: Vec<String>,
    #[serde(default)]
    #[schemars(description = "[intake] owner/repo when using number instead of a full issue_ref.")]
    pub repo: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::coerce::opt_u64_from_string_or_number"
    )]
    #[schemars(
        schema_with = "crate::coerce::opt_integer_from_string_or_number_schema",
        description = "[intake] Issue number with repo."
    )]
    pub number: Option<u64>,
    #[serde(default)]
    #[schemars(description = "[intake|complete|claim] GitHub issue: owner/repo#123 or URL.")]
    pub issue_ref: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "[action=complete|status] GitHub PR ref, e.g. owner/repo#123 or URL."
    )]
    pub pr_ref: Option<String>,
    #[serde(default)]
    #[schemars(description = "[brief|intake|status|complete] Feature flow ID.")]
    pub flow_id: Option<String>,
    /// [action=complete|status] Dispatch id linked to this task lifecycle event.
    #[serde(default)]
    pub dispatch_id: Option<String>,
    /// [action=adjudicate] Direct outcome id to adjudicate. When omitted,
    /// `dispatch_id` is resolved to an outcome via `find_outcome_by_dispatch_id`.
    /// Supplying neither → error (do not guess).
    #[serde(default)]
    pub outcome_id: Option<String>,
    /// [action=status] When true, include the size-capped content of result.md
    /// from the dispatch run directory in the response. Lets a leader whose FS
    /// access doesn't include ~/.tachi read the lane's report without local
    /// file access (#878-C).
    #[serde(default)]
    pub include_result: bool,
    #[serde(default)]
    #[schemars(description = "Risk override for intake: low | medium | high | critical.")]
    pub risk: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub tool_profile: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub mcp_access: Option<DispatchMcpAccessParams>,
    #[serde(default)]
    #[schemars(skip)]
    pub allowed_mcp_servers: Vec<String>,
    // board fields
    #[serde(default)]
    #[schemars(description = "[action=board] Filter dispatch ledger rows by state.")]
    pub state_filter: Option<String>,
    #[serde(default)]
    #[schemars(description = "[action=board] Maximum ledger rows to return.")]
    pub limit: Option<usize>,
    // #1426: proposal review/apply left Task (and were later removed with
    // `tachi_tune`), so no surviving `tachi_task` action reads these two. They stay
    // on the struct for stored-JSON back-compat but are hidden from the public
    // schema — the same treatment [1319-C2] gave its orphaned dispatch knobs.
    #[serde(default)]
    #[schemars(skip)]
    pub proposal_id: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub review_status: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "[action=complete] Local dispatched worktree path recorded for completion evidence."
    )]
    pub worktree: Option<String>,
    #[serde(default)]
    #[schemars(description = "[action=claim] Branch associated with a WorkClaim.")]
    pub branch: Option<String>,
    // --- canonical WorkClaim fields (#1253) ---
    #[serde(default)]
    #[schemars(
        description = "[action=claim|handoff] Stable AgentIdentity id. It is never a session id or connection id."
    )]
    pub agent_identity_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "[claim|handoff] Required claimant role.")]
    pub claim_role: Option<String>,
    #[serde(default)]
    #[schemars(description = "[claim|handoff] Required mode: read_only or writable.")]
    pub claim_mode: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "[claim|handoff] Canonical worktree path required for writable; no default."
    )]
    pub worktree_path: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "[claim|handoff] Required non-empty file scope; overlaps across same-issue worktrees conflict."
    )]
    pub claim_scope: Vec<String>,
    #[serde(default)]
    #[schemars(description = "[claim|handoff] Required Git head; same-issue claims must match.")]
    pub expected_head: Option<String>,
    #[serde(default)]
    #[schemars(description = "[claim|heartbeat|handoff] Required UTC RFC3339 lease expiry.")]
    pub lease_expires_at: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "[heartbeat|handoff|release] Required current claim version for compare-and-swap."
    )]
    pub transition_version: Option<i64>,
    #[serde(default)]
    #[schemars(description = "[action=heartbeat|handoff|release] WorkClaim id.")]
    pub claim_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "[action=release] Explicit release reason.")]
    pub release_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::TachiTaskParams;

    /// #1319-C2: worker launch/wait/cancel left Task. `dispatch_reason` and
    /// `inject_card` were strictly dispatch-only fields and are removed from
    /// `TachiTaskParams` together with the Dispatch arm. The typed staffing
    /// vocabulary now lives on `TachiStaffParams` / `TachiDispatchParams`
    /// (TachiArenaParams was deleted in [1319-D2]). Pin that `tachi_task` no
    /// longer accepts `dispatch`/`wait`/`cancel` and points callers at
    /// `tachi_staff`.
    #[test]
    fn dispatch_wait_cancel_actions_left_task() {
        use std::str::FromStr;

        use super::super::action_enums::TachiTaskAction;

        // Serde path (the wire/MCP path): route through TachiTaskAction's
        // canonical FromStr parser so the typed staffing guidance remains
        // visible at the boundary.
        for retired in ["dispatch", "wait", "cancel"] {
            let err =
                serde_json::from_str::<TachiTaskParams>(&format!("{{\"action\":\"{retired}\"}}"))
                    .expect_err("retired action must not deserialize as tachi_task action");
            let msg = err.to_string();
            assert!(
                !msg.contains("unknown variant") && msg.contains("tachi_staff"),
                "retired action {retired} must retain typed tachi_staff guidance, got: {msg}"
            );
        }

        // FromStr path (the typed-action parse used by router-side matching):
        // #1319-C2 points callers at tachi_staff for the retired worker
        // lifecycle actions.
        for retired in ["dispatch", "wait", "cancel"] {
            let err = TachiTaskAction::from_str(retired)
                .expect_err("retired action must not parse as tachi_task action");
            assert!(
                err.contains("tachi_staff"),
                "retired action {retired} error should point at tachi_staff, got: {err}"
            );
        }
    }

    #[test]
    fn task_wire_actions_require_exact_lowercase_primary_tokens() {
        use super::super::action_enums::TachiTaskAction;

        for &action in TachiTaskAction::PRIMARY {
            let token = action.as_str();
            let exact = serde_json::json!({"action": token});
            let params: TachiTaskParams = serde_json::from_value(exact)
                .expect("every exact lowercase primary action must deserialize");
            assert_eq!(params.action, action);

            for malformed in [
                token.to_ascii_uppercase(),
                format!(" {token}"),
                format!("{token} "),
                format!(" {token} "),
            ] {
                let wire = serde_json::json!({"action": malformed});
                let error = serde_json::from_value::<TachiTaskParams>(wire)
                    .expect_err("normalized action aliases must not deserialize");
                let message = error.to_string();
                assert!(
                    message.contains("must exactly match one of")
                        && !message.contains("unknown variant"),
                    "wire action {malformed:?} must receive an exact-token refusal, got: {message}"
                );
            }
        }

        let unknown = serde_json::json!({"action": "not_a_task_action"});
        let error = serde_json::from_value::<TachiTaskParams>(unknown)
            .expect_err("unknown action must not deserialize");
        assert!(
            error.to_string().contains("must exactly match one of"),
            "unknown wire action must receive an exact-token refusal: {error}"
        );
    }

    #[test]
    fn c1a_actions_left_task() {
        use std::str::FromStr;

        use super::super::action_enums::TachiTaskAction;

        for retired in [
            "plan",
            "cycle_plan",
            "recommend",
            "refine_issues",
            "merge",
            "ux_matrix",
        ] {
            let err =
                serde_json::from_str::<TachiTaskParams>(&format!("{{\"action\":\"{retired}\"}}"))
                    .expect_err("retired action must not deserialize as tachi_task action");
            let msg = err.to_string();
            assert!(
                !msg.contains("unknown variant") && msg.contains("#1683 C1a"),
                "retired action {retired} must retain typed #1683 C1a guidance, got: {msg}"
            );

            let err = TachiTaskAction::from_str(retired)
                .expect_err("retired action must not parse as tachi_task action");
            assert!(
                err.contains("#1683 C1a"),
                "retired action {retired} error should name #1683 C1a, got: {err}"
            );
        }
    }

    #[test]
    fn c1b_folded_actions_left_task() {
        use std::str::FromStr;

        use super::super::action_enums::TachiTaskAction;

        for retired in ["briefing", "doc_index", "cycle_status"] {
            let err =
                serde_json::from_str::<TachiTaskParams>(&format!("{{\"action\":\"{retired}\"}}"))
                    .expect_err("folded action must not deserialize as tachi_task action");
            let msg = err.to_string();
            assert!(
                !msg.contains("unknown variant") && msg.contains("#1712 C1b"),
                "folded action {retired} must retain typed #1712 C1b guidance, got: {msg}"
            );

            let err = TachiTaskAction::from_str(retired)
                .expect_err("folded action must not parse as tachi_task action");
            assert!(
                err.contains("#1712 C1b"),
                "folded action {retired} error should name #1712 C1b, got: {err}"
            );
        }
    }

    #[test]
    fn c1c_profile_actions_left_task() {
        use std::str::FromStr;

        use super::super::action_enums::TachiTaskAction;

        for retired in ["profiles", "profile", "card"] {
            let err =
                serde_json::from_str::<TachiTaskParams>(&format!("{{\"action\":\"{retired}\"}}"))
                    .expect_err("retired profile action must not deserialize as tachi_task action");
            let msg = err.to_string();
            assert!(
                !msg.contains("unknown variant")
                    && msg.contains("tachi card")
                    && msg.contains("append-only eval")
                    && msg.contains("static profile admission"),
                "retired profile action {retired} must retain typed operator/eval/admission guidance, got: {msg}"
            );

            let err = TachiTaskAction::from_str(retired)
                .expect_err("retired profile action must not parse as tachi_task action");
            assert!(
                err.contains("tachi card")
                    && err.contains("append-only eval")
                    && err.contains("static profile admission"),
                "retired profile action {retired} guidance is incomplete: {err}"
            );
        }
    }

    #[test]
    fn explicit_retired_actions_keep_typed_guidance_on_wire() {
        use std::str::FromStr;

        use super::super::action_enums::TachiTaskAction;

        let cases = [
            ("dispatch", "tachi_staff"),
            ("wait", "tachi_staff"),
            ("cancel", "tachi_staff"),
            ("plan", "#1683 C1a"),
            ("cycle_plan", "#1683 C1a"),
            ("recommend", "#1683 C1a"),
            ("refine_issues", "#1683 C1a"),
            ("merge", "#1683 C1a"),
            ("ux_matrix", "#1683 C1a"),
            ("briefing", "#1712 C1b"),
            ("doc_index", "#1712 C1b"),
            ("cycle_status", "#1712 C1b"),
            ("profiles", "#1687 C1c"),
            ("profile", "#1687 C1c"),
            ("card", "#1687 C1c"),
            ("build_references", "#1713"),
            ("close_loop", "#1713"),
            ("route_simulate", "removed together with tachi_tune"),
            ("proposals", "removed together with tachi_tune"),
            ("review_proposal", "removed together with tachi_tune"),
            ("apply_proposals", "removed together with tachi_tune"),
            ("link_pr", "removed together with tachi_gh"),
            ("pr_status", "removed together with tachi_gh"),
            ("pr_handoff", "removed together with tachi_gh"),
            ("release_note", "removed together with tachi_gh"),
        ];

        for (retired, guidance) in cases {
            let wire = format!("{{\"action\":\"{retired}\"}}");
            let serde_error = serde_json::from_str::<TachiTaskParams>(&wire)
                .expect_err("explicit retired action must fail on the wire")
                .to_string();
            let typed_error = TachiTaskAction::from_str(retired)
                .expect_err("explicit retired action must fail in the typed parser");
            assert!(
                !serde_error.contains("unknown variant"),
                "wire error for {retired} must not fall back to generic serde text: {serde_error}"
            );
            assert!(
                serde_error.contains(guidance) && serde_error.contains(&typed_error),
                "wire error for {retired} must preserve typed guidance {guidance:?}: {serde_error}"
            );
        }
    }
}
