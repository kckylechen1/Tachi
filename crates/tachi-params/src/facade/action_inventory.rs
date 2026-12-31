//! F0 facade action inventory (#913 / #495).
//!
//! Machine-checkable lists of MCP facade actions so action-count regressions
//! are visible. `tachi_task` primary actions and `tachi_verify` actions are
//! derived from their typed enums (`action_enums::TachiTaskAction::PRIMARY`,
//! `TachiVerifyAction::ALL`) — no duplicated `&[&str]` mirrors (#1085).
//! GitHub PR lifecycle actions were removed from `tachi_task` in #757 and then
//! retired entirely together with `tachi_gh` (2026-10-22).

/// GH PR lifecycle actions removed from `tachi_task` (#757) and retired with
/// `tachi_gh`. Kept as a machine-checkable deny-list for schema/router tests.
pub const TACHI_TASK_REMOVED_GH_LIFECYCLE_ACTIONS: &[&str] =
    &["link_pr", "pr_status", "pr_handoff", "release_note"];

/// C1a of #1611/#1683, C1b-1 of #1712, and #1713 retired these primary
/// `tachi_task` actions without leaving them in the live Task inventory. Keep
/// a machine-checkable deny-list so schemas, docs, and active profile
/// discriminators cannot keep teaching them.
pub const TACHI_TASK_RETIRED_C1A_ACTIONS: &[&str] = &[
    "plan",
    "cycle_plan",
    "recommend",
    "refine_issues",
    "merge",
    "ux_matrix",
    "briefing",
    "doc_index",
    "cycle_status",
    "build_references",
    "close_loop",
];

/// C1c of #1687 retires model-facing profile/card inspection from
/// `tachi_task`. The local operator-only `tachi card` command remains the
/// diagnostics surface; evaluators and static dispatch admission remain
/// separate owners.
pub const TACHI_TASK_RETIRED_C1C_ACTIONS: &[&str] = &["profiles", "profile", "card"];

/// Complete deny-list for retired `tachi_task` action tokens across C1a/b/c.
pub const TACHI_TASK_RETIRED_ACTIONS: &[&str] = &[
    "plan",
    "cycle_plan",
    "recommend",
    "refine_issues",
    "merge",
    "ux_matrix",
    "briefing",
    "doc_index",
    "cycle_status",
    "build_references",
    "close_loop",
    "profiles",
    "profile",
    "card",
];

/// Canonical WorkClaim lifecycle actions exposed on `tachi_task` by #1253.
#[cfg(test)]
const TACHI_TASK_WORKCLAIM_ACTIONS: &[&str] = &["claim", "release", "heartbeat", "handoff"];

/// `tachi_memory` facade actions.
pub const TACHI_MEMORY_ACTIONS: &[&str] = &[
    "search",
    "get",
    "list",
    "save",
    "briefing",
    "checkpoint",
    "alerts",
    "ask",
    "extract_facts",
    "consolidate",
];

/// Memory actions retired from the model-facing facade by #1689.
pub const TACHI_MEMORY_RETIRED_C2B_ACTIONS: &[&str] = &[
    "progress",
    "readiness",
    "delete",
    "gc",
    "doctor_scan",
    "ingest",
    "ingest_source",
    "pattern_feedback",
];

/// `tachi_event` facade actions. Single source for `facade::tachi_event_action_schema`
/// and #1098's `action_effect` completeness test — previously each kept its own
/// inline copy of this list with no shared source to catch drift.
pub const TACHI_EVENT_ACTIONS: &[&str] = &[
    "emit",
    "query",
    "metrics",
    "project",
    "promote",
    "context",
    "a2a",
    "label_eval",
];

/// Closed local advisory-mailbox actions (#1751).
pub const TACHI_A2A_ACTIONS: &[&str] = &[
    "respond", "send", "status", "receive", "peek", "post", "reply", "feed",
];

/// `tachi_wiki` facade actions. Single source for `facade::tachi_wiki_action_schema`
/// and #1098's `action_effect` completeness test.
pub const TACHI_WIKI_ACTIONS: &[&str] = &["search", "browse", "read", "write"];

/// `tachi_skill` facade actions. Single source for `facade::tachi_skill_action_schema`
/// and #1098's `action_effect` completeness test.
pub const TACHI_SKILL_ACTIONS: &[&str] = &["discover", "run"];

/// `tachi_staff` facade actions. Single source for
/// `orchestration::tachi_staff_action_schema` and #1098's `action_effect`
/// completeness test.
pub const TACHI_STAFF_ACTIONS: &[&str] = &[
    "start",
    "status",
    "cancel",
    "continue",
    "finish",
    "preflight",
    "result",
    "roster",
];

/// Internal orchestrator actions (retired from MCP router; retained for
/// internal hard_state TODOs and handoffs accounting).
pub const TACHI_ORCHESTRATOR_ACTIONS: &[&str] = &[
    "todo_list",
    "todo_update",
    "handoff_write",
    "handoff_read",
    "recovery_briefing",
];

// ─── P3 (agent-facing action input cost): compact action-parameter guide ─────
//
// The flat model-facing facades advertise the UNION of every action's fields
// (`tachi_task` 65, `tachi_memory` 43 top-level properties at the
// time of writing), so a caller cannot tell from the schema which fields its
// chosen action actually reads. This guide is the compact, action-scoped answer
// rendered into each facade's `action` property description at the MCP boundary.
//
// It is deliberately NOT a second field authority:
// - every note names an action that already exists in the canonical inventory
//   above, and fields that already exist on the owning params struct;
// - `action_parameter_notes_reference_real_actions_and_fields` cross-checks both
//   against the live inventory and the generated params schema, so the guide
//   cannot drift into teaching a non-existent action or field;
// - it is filtered by the visible/allow-listed actions at render time, so it can
//   never advertise an operator-forbidden action to a narrower profile;
// - it is intentionally CURATED, not exhaustive: it covers the most common
//   read/status shapes (owner-chosen examples) rather than multiplying the
//   schema with a full per-action matrix.
#[derive(Debug, Clone, Copy)]
pub struct ActionParamNote {
    pub action: &'static str,
    /// Fields the handler reads and that the action refuses without.
    pub required: &'static [&'static str],
    /// Fields the action reads when present; safely omitted otherwise.
    pub optional: &'static [&'static str],
    /// `(field, default)` pairs where the handler applies a default.
    pub defaults: &'static [(&'static str, &'static str)],
    /// A minimal, self-contained request body for this action.
    pub example: &'static str,
    /// Optional result-semantics precision clause, rendered verbatim. Used to
    /// keep the discovery text honest about what a state label does and does
    /// not prove.
    pub note: Option<&'static str>,
}

/// Shared result-semantics clause for the Task read actions. `COMPLETED` is an
/// execution/legacy inference, never independent acceptance; `state_basis` +
/// managed-run evidence and canonical adjudication are separate facts.
const TASK_COMPLETION_SEMANTICS_NOTE: &str = "COMPLETED is execution/legacy inference, not independent acceptance; read state_basis + managed-run evidence, and treat canonical adjudication as a separate fact";

/// Curated `tachi_task` notes.
///
/// KNOWN FROZEN-CONTRACT CONFLICT (reported, not worked around): `status` reads
/// an existing dispatch by `dispatch_id` as well as the flow-scoped lifecycle
/// model, so `dispatch_id` is part of the correct minimal guidance. But the
/// standard `tachi_task` action description is guarded by a blanket
/// `!description.contains("dispatch")` assertion (#1319-C2), which also matches
/// the legitimate read field `dispatch_id`. Rather than omit correct product
/// guidance to satisfy an over-broad substring guard, the field is kept; this is
/// reported for adjudication (narrow the guard to the authority phrases it
/// targets: `dispatch_reason` / `action=dispatch` / `explicit_user_request`).
pub const TACHI_TASK_ACTION_NOTES: &[ActionParamNote] = &[
    ActionParamNote {
        action: "status",
        required: &[],
        // Curated; the full optional set and defaults stay in each property's
        // own schema description.
        optional: &["flow_id", "issue_ref", "pr_ref", "dispatch_id"],
        defaults: &[],
        example: r#"{"action":"status","flow_id":"flow-1"}"#,
        note: Some(TASK_COMPLETION_SEMANTICS_NOTE),
    },
    ActionParamNote {
        action: "board",
        required: &[],
        optional: &["state_filter", "limit"],
        defaults: &[("limit", "20"), ("state_filter", "all")],
        example: r#"{"action":"board","state_filter":"active","limit":20}"#,
        note: Some(TASK_COMPLETION_SEMANTICS_NOTE),
    },
    ActionParamNote {
        action: "brief",
        required: &[],
        optional: &["task", "flow_id", "stage", "compact"],
        defaults: &[("compact", "true")],
        example: r#"{"action":"brief","task":"fix recall","stage":"build"}"#,
        note: None,
    },
    ActionParamNote {
        action: "claim",
        required: &[
            "claim_role",
            "claim_mode",
            "claim_scope",
            "expected_head",
            "lease_expires_at",
        ],
        optional: &["issue_ref", "worktree_path", "branch"],
        defaults: &[],
        example: r#"{"action":"claim","claim_role":"builder","claim_mode":"writable","claim_scope":["crates/memcore"],"expected_head":"abc1234","lease_expires_at":"2026-12-23T15:00:00Z","worktree_path":"/tmp/wt"}"#,
        note: None,
    },
    ActionParamNote {
        action: "complete",
        required: &["task", "outcome"],
        optional: &["agent", "flow_id", "issue_ref", "pr_ref", "notes"],
        defaults: &[],
        example: r#"{"action":"complete","task":"fix recall","outcome":"success","agent":"claude"}"#,
        note: None,
    },
];

/// Curated `tachi_memory` notes.
pub const TACHI_MEMORY_ACTION_NOTES: &[ActionParamNote] = &[
    ActionParamNote {
        action: "briefing",
        required: &[],
        optional: &["project"],
        defaults: &[("compact", "true")],
        example: r#"{"action":"briefing"}"#,
        note: None,
    },
    ActionParamNote {
        action: "ask",
        required: &["query"],
        optional: &["as_of"],
        defaults: &[],
        example: r#"{"action":"ask","query":"Which stocktake day was approved?"}"#,
        note: Some("Evidence only. Interpret the sources yourself."),
    },
    ActionParamNote {
        action: "save",
        required: &["text"],
        optional: &[
            "title",
            "path",
            "summary",
            "references",
            "supersedes",
            "category",
            "storage_scope",
            "scope",
        ],
        defaults: &[("importance", "0.5"), ("scope", "memory")],
        example: r#"{"action":"save","storage_scope":"project","scope":"project","category":"decision","text":"Redwood approved Wednesday stocktakes.","path":"/redwood/decisions/stocktake","summary":"Stocktake on Wednesdays","references":["example/redwood#42"]}"#,
        note: None,
    },
    ActionParamNote {
        action: "checkpoint",
        required: &[],
        optional: &["text", "summary"],
        defaults: &[],
        example: r#"{"action":"checkpoint","summary":"Schedule approved. Check delivery receipt next."}"#,
        note: Some("Supply text or summary."),
    },
    ActionParamNote {
        action: "search",
        required: &["query"],
        optional: &["scope", "content_scope", "read_library", "top_k"],
        defaults: &[("top_k", "6"), ("scope", "all")],
        example: r#"{"action":"search","query":"briefing cap"}"#,
        note: None,
    },
    ActionParamNote {
        action: "get",
        required: &["id"],
        optional: &[],
        defaults: &[],
        example: r#"{"action":"get","id":"mem-abc123"}"#,
        note: None,
    },
    ActionParamNote {
        action: "list",
        required: &[],
        optional: &[
            "path_prefix",
            "category",
            "keywords",
            "tag_match",
            "after",
            "before",
            "limit",
            "offset",
        ],
        defaults: &[("limit", "20"), ("offset", "0")],
        example: r#"{"action":"list","path_prefix":"/project","limit":20,"offset":0}"#,
        note: None,
    },
    ActionParamNote {
        action: "consolidate",
        required: &[],
        optional: &["proposal_id", "review_status", "confirm", "state_filter"],
        defaults: &[],
        example: r#"{"action":"consolidate","state_filter":"pending"}"#,
        note: None,
    },
];

/// Curated `tachi_staff` notes.
pub const TACHI_STAFF_ACTION_NOTES: &[ActionParamNote] = &[
    ActionParamNote {
        action: "continue", required: &["dispatch_id", "expected_status_revision", "task"],
        optional: &[], defaults: &[],
        example: r#"{"action":"continue","dispatch_id":"run-id","expected_status_revision":3,"task":"Verify the outstanding result."}"#,
        note: Some("Owning daemon and identity only, at an awaiting_instruction boundary. Same session, profile and turn ceiling."),
    },
    ActionParamNote {
        action: "finish", required: &["dispatch_id", "expected_status_revision"],
        optional: &[], defaults: &[],
        example: r#"{"action":"finish","dispatch_id":"run-id","expected_status_revision":3}"#,
        note: Some("Finish an idle supervised session; result remains execution evidence, not acceptance."),
    },
    ActionParamNote { action: "roster", required: &[], optional: &["project", "flow_id"], defaults: &[],
        example: r#"{"action":"roster"}"#,
        note: Some("Uses the bound project. Daemon observations and work claims are advisory; preflight separately probes CLI installation."), },
    ActionParamNote {
        action: "status",
        required: &[],
        optional: &["dispatch_id", "submission_id"],
        defaults: &[],
        example: r#"{"action":"status","dispatch_id":"20260823T010101Z-custom-deadbeef"}"#,
        note: Some("Supply exactly one of dispatch_id or submission_id. Unconfirmed recovery never authorizes retry."),
    },
    ActionParamNote {
        action: "result",
        required: &["dispatch_id"],
        optional: &[],
        defaults: &[],
        example: r#"{"action":"result","dispatch_id":"20260823T010101Z-custom-deadbeef"}"#,
        note: Some(
            "Full UTF-8 report, at most 64 KiB; larger files refused. No staffing_reason required.",
        ),
    },
    ActionParamNote {
        action: "preflight",
        required: &["worker"],
        optional: &["profile"],
        defaults: &[],
        example: r#"{"action":"preflight","worker":"codex"}"#,
        note: None,
    },
];

/// Render the compact guide for the actions a caller can actually invoke.
///
/// `visible_actions` is the same allow-list the caller used to narrow the action
/// enum, so the guide can never mention an action the profile denies. Returns
/// `None` when no note applies (e.g. every noted action was denied), so the
/// caller can leave the description untouched.
pub fn render_action_param_guides(
    notes: &[ActionParamNote],
    visible_actions: &[&str],
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut last_note: Option<&str> = None;
    for note in notes {
        if !visible_actions.contains(&note.action) {
            continue;
        }
        // Compact labels: the full per-field prose already lives in the schema
        // property descriptions, so the guide only adds required/optional shape,
        // keyed defaults, and a minimal example.
        // Compact: required set, a short curated optional set, a minimal example,
        // and (once) the result-semantics note. Defaults and the full optional
        // set are NOT restated — each field already has an action-tagged
        // property description in the schema.
        let mut line = format!("{} req=[{}]", note.action, note.required.join(","));
        if !note.optional.is_empty() {
            line.push_str(&format!(" opt=[{}]", note.optional.join(",")));
        }
        line.push_str(&format!(" ex={}", note.example));
        // Emit each distinct precision note once (status/board share one), so
        // the guide does not duplicate shared prose.
        if let Some(text) = note.note {
            if last_note != Some(text) {
                line.push_str(&format!(" note={text}"));
                last_note = Some(text);
            }
        }
        lines.push(line);
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" | "))
    }
}

/// Soft ceilings for F0 monitoring (primary schema actions only).
pub const TACHI_TASK_PRIMARY_ACTION_SOFT_MAX: usize = 30;
pub const TACHI_MEMORY_ACTION_SOFT_MAX: usize = 25;

#[cfg(test)]
mod tests {
    use super::super::action_enums::{TachiTaskAction, TachiVerifyAction};
    use super::*;

    #[test]
    fn f0_task_primary_does_not_advertise_gh_lifecycle() {
        let primary = TachiTaskAction::primary_wire_strings();
        for action in TACHI_TASK_REMOVED_GH_LIFECYCLE_ACTIONS {
            assert!(
                !primary.contains(action),
                "primary task schema must not advertise retired {action}"
            );
        }
        for action in TACHI_TASK_WORKCLAIM_ACTIONS {
            assert!(
                primary.contains(action),
                "#1253 WorkClaim action {action} must be advertised on tachi_task"
            );
        }
        for action in TACHI_TASK_RETIRED_C1A_ACTIONS {
            assert!(
                !primary.contains(action),
                "#1683 C1a / #1712 C1b retired task action {action} must not be advertised"
            );
        }
        for action in TACHI_TASK_RETIRED_C1C_ACTIONS {
            assert!(
                !primary.contains(action),
                "#1687 C1c retired task action {action} must not be advertised"
            );
        }
        assert_eq!(
            primary,
            [
                "intake",
                "claim",
                "heartbeat",
                "handoff",
                "release",
                "board",
                "status",
                "complete",
                "adjudicate",
                "brief",
            ]
        );
        // #1683 C1a plus #1712 C1b-1 plus #1713 contract the Task surface.
        // Keep this exact so the next inventory addition gets explicit review.
        assert_eq!(primary.len(), 10);
        assert!(primary.len() <= TACHI_TASK_PRIMARY_ACTION_SOFT_MAX);
    }

    #[test]
    fn f0_memory_and_verify_counts() {
        assert_eq!(TACHI_MEMORY_ACTIONS.len(), 10);
        assert!(TACHI_MEMORY_ACTIONS.len() <= TACHI_MEMORY_ACTION_SOFT_MAX);
        assert_eq!(TachiVerifyAction::ALL.len(), 5);
    }

    #[test]
    fn f1689_memory_inventory_is_exactly_the_nine_survivors() {
        assert_eq!(
            TACHI_MEMORY_ACTIONS,
            &[
                "search",
                "get",
                "list",
                "save",
                "briefing",
                "checkpoint",
                "alerts",
                "ask",
                "extract_facts",
                "consolidate",
            ],
            "must pin the literal Memory inventory",
        );

        assert_eq!(
            crate::facade::memory::TachiMemoryAction::ALL
                .iter()
                .map(|action| action.as_str())
                .collect::<Vec<_>>(),
            TACHI_MEMORY_ACTIONS,
            "the typed Memory action enum and published inventory must not drift",
        );
    }

    /// P3 drift ratchet: the compact action-parameter guide may only name
    /// actions from the canonical inventory and fields that actually exist on
    /// the owning params schema, and every example must self-identify its
    /// action. This is what lets the guide be hand-curated without becoming a
    /// silent second authority.
    #[test]
    fn action_parameter_notes_reference_real_actions_and_fields() {
        use std::collections::BTreeSet;

        fn schema_properties_of(schema: rmcp::schemars::Schema) -> BTreeSet<String> {
            let value = serde_json::to_value(schema).expect("params schema serializes");
            value["properties"]
                .as_object()
                .expect("params properties")
                .keys()
                .cloned()
                .collect()
        }

        fn check(notes: &[ActionParamNote], actions: &[&str], props: &BTreeSet<String>) {
            for note in notes {
                assert!(
                    actions.contains(&note.action),
                    "guide note action '{}' is not in the canonical inventory",
                    note.action
                );
                for field in note
                    .required
                    .iter()
                    .chain(note.optional.iter())
                    .chain(note.defaults.iter().map(|(field, _)| field))
                {
                    assert!(
                        props.contains(*field),
                        "guide note '{}' references field '{field}' that is not on the params schema",
                        note.action
                    );
                }
                let example: serde_json::Value =
                    serde_json::from_str(note.example).expect("guide example is valid JSON");
                assert_eq!(
                    example["action"], note.action,
                    "guide example for '{}' must set action={}",
                    note.action, note.action
                );
            }
        }

        check(
            TACHI_TASK_ACTION_NOTES,
            &TachiTaskAction::primary_wire_strings(),
            &schema_properties_of(rmcp::schemars::schema_for!(super::super::TachiTaskParams)),
        );
        check(
            TACHI_MEMORY_ACTION_NOTES,
            TACHI_MEMORY_ACTIONS,
            &schema_properties_of(rmcp::schemars::schema_for!(super::super::TachiMemoryParams)),
        );
        check(
            TACHI_STAFF_ACTION_NOTES,
            TACHI_STAFF_ACTIONS,
            &schema_properties_of(rmcp::schemars::schema_for!(super::super::TachiStaffParams)),
        );

        // Rendering is filtered by the visible allow-list.
        assert!(render_action_param_guides(TACHI_STAFF_ACTION_NOTES, &["status"]).is_some());
        assert!(
            render_action_param_guides(TACHI_STAFF_ACTION_NOTES, &["cancel"]).is_none(),
            "a denied action must never be taught by the guide"
        );
        let rendered = render_action_param_guides(TACHI_STAFF_ACTION_NOTES, TACHI_STAFF_ACTIONS)
            .expect("staff notes render");
        assert!(rendered.contains("preflight") && rendered.contains("worker"));
    }

    #[test]
    fn f0_skill_and_staff_and_wiki_and_a2a_counts() {
        assert_eq!(TACHI_SKILL_ACTIONS, &["discover", "run"]);
        assert_eq!(
            TACHI_STAFF_ACTIONS,
            &[
                "start",
                "status",
                "cancel",
                "continue",
                "finish",
                "preflight",
                "result",
                "roster"
            ]
        );
        assert_eq!(TACHI_WIKI_ACTIONS, &["search", "browse", "read", "write"]);
        assert_eq!(
            TACHI_A2A_ACTIONS,
            &["respond", "send", "status", "receive", "peek", "post", "reply", "feed"]
        );
        assert_eq!(
            TACHI_EVENT_ACTIONS,
            &[
                "emit",
                "query",
                "metrics",
                "project",
                "promote",
                "context",
                "a2a",
                "label_eval",
            ]
        );
    }
}
