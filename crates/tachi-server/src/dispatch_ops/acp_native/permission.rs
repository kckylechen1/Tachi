use serde_json::{json, Value};

/// Typed taxonomy of ACP `session/request_permission` requests.
///
/// Derived from the Agent Client Protocol `ToolKind` enum carried on
/// `params.toolCall.kind` — the structured field the agent sends alongside a
/// permission request (see the recorded shape exercised in `tests.rs`:
/// `{"toolCall": {"kind": "read"|"edit", ...}, "options": [...]}`).
///
/// The prior authorizer keyword-grepped the *entire* serialized request (title,
/// file paths, and option labels included), so a write op whose title merely
/// mentioned "read" could flip to allow — the same fail-open disease as #919.
/// This taxonomy reads only the structured kind, matched by exact equality, and
/// treats anything it does not positively recognize as [`AcpRequestKind::Unknown`]
/// → DENY (fail-closed).
///
/// #894 S0 round 2 (leader adjudication, cross-vendor review): the earlier
/// `TACHI_ACP_PERMISSION_HEURISTIC=legacy` deprecation-cycle compat flag has
/// been REMOVED — an env-flippable switch back to an unsound substring
/// authorizer is itself a standing bypass, and native-ACP has zero production
/// consumers to migrate, so the deprecation window served nobody. This module
/// now has exactly one authorizer: the typed taxonomy below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AcpRequestKind {
    ReadOp,
    WriteOp,
    ExecuteOp,
    AdmittedMcpOp,
    Unknown,
}

impl AcpRequestKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            AcpRequestKind::ReadOp => "read_op",
            AcpRequestKind::WriteOp => "write_op",
            AcpRequestKind::ExecuteOp => "execute_op",
            AcpRequestKind::AdmittedMcpOp => "admitted_mcp_op",
            AcpRequestKind::Unknown => "unknown",
        }
    }
}

/// Outcome of authorizing one ACP permission request, carrying enough context
/// for the caller to emit a receipt naming the request kind.
pub(super) struct AcpPermissionDecision {
    pub response: Value,
    pub kind: AcpRequestKind,
    /// The raw `toolCall.kind` string seen (or `<missing>` when absent).
    pub raw_kind: String,
    pub allowed: bool,
}

/// Extract the **canonical** ACP `ToolKind` string: `params.toolCall.kind`
/// only. This is the sole field allowed to produce an ALLOW verdict.
fn canonical_tool_kind_str(params: &Value) -> Option<String> {
    params
        .get("toolCall")
        .and_then(|tool_call| tool_call.get("kind"))
        .and_then(Value::as_str)
        .map(|kind| kind.trim().to_ascii_lowercase())
        .filter(|kind| !kind.is_empty())
}

/// Extract every non-canonical "kind-shaped" field we can find (the ACP
/// `toolCall.tool_kind` alias and a stray top-level `kind`). These exist only
/// to (a) enrich the DENY receipt with what a malformed/legacy request
/// claimed, and (b) let a conflicting fallback kind force a DENY even when it
/// would otherwise look read-like — they can NEVER promote a request to
/// ReadOp/allow. See `classify_acp_request_kind` for how they're used.
fn fallback_tool_kind_strs(params: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(tool_call) = params.get("toolCall") {
        if let Some(kind) = tool_call.get("tool_kind").and_then(Value::as_str) {
            let kind = kind.trim().to_ascii_lowercase();
            if !kind.is_empty() {
                out.push(kind);
            }
        }
    }
    if let Some(kind) = params.get("kind").and_then(Value::as_str) {
        let kind = kind.trim().to_ascii_lowercase();
        if !kind.is_empty() {
            out.push(kind);
        }
    }
    out
}

fn bucket_kind(kind: &str) -> AcpRequestKind {
    match kind {
        // ACP spec `ToolKind` read-only values only (#894 hardening: grep/list/
        // view/find were legacy-parity carryover from the (now-deleted)
        // substring heuristic, not ACP spec values — they now classify
        // Unknown→DENY, an intentional safety-over-parity behavior change.
        "read" | "search" => AcpRequestKind::ReadOp,
        "write" | "edit" | "delete" | "remove" | "create" | "move" => AcpRequestKind::WriteOp,
        "execute" | "exec" | "terminal" | "shell" | "run" => AcpRequestKind::ExecuteOp,
        _ => AcpRequestKind::Unknown,
    }
}

/// Classify an ACP permission request into the typed taxonomy.
///
/// **Only the canonical `toolCall.kind` field may produce
/// [`AcpRequestKind::ReadOp`] (i.e. an ALLOW-capable classification).** A
/// request with no canonical `toolCall.kind` is `Unknown` — full stop — even
/// if a fallback field (`toolCall.tool_kind`, or a stray top-level `kind`)
/// looks read-like; those fields are receipt/deny-enrichment only. If a
/// fallback field disagrees with the canonical kind (or exists when the
/// canonical kind is absent) in a way that would itself classify as
/// write/execute, that also forces `Unknown` so a crafted conflicting request
/// cannot be argued into an allow by a reviewer relying on the raw kind
/// string alone — the returned `raw_kind` always reflects the canonical
/// field (or `<missing>`), so receipts still show what was actually decided.
pub(super) fn classify_acp_request_kind(params: &Value) -> (AcpRequestKind, String) {
    classify_acp_request_kind_with_mcp(params, &[])
}

pub(super) fn classify_acp_request_kind_with_mcp(
    params: &Value,
    admitted_mcp_servers: &[String],
) -> (AcpRequestKind, String) {
    let canonical = canonical_tool_kind_str(params);
    let fallbacks = fallback_tool_kind_strs(params);

    match canonical {
        Some(kind) => {
            let mut variant = bucket_kind(&kind);
            // A canonical ReadOp classification can still be forced to Unknown
            // if any fallback field disagrees with it — a crafted request that
            // sets a benign toolCall.kind while carrying a conflicting
            // tool_kind/kind must not sail through as an allow.
            if variant == AcpRequestKind::ReadOp && fallbacks.iter().any(|fb| fb != &kind) {
                variant = AcpRequestKind::Unknown;
            } else if variant == AcpRequestKind::Unknown
                && kind == "other"
                && fallbacks.iter().all(|fb| fb == "other")
                && is_admitted_mcp_tool_request(params, admitted_mcp_servers)
            {
                variant = AcpRequestKind::AdmittedMcpOp;
            }
            (variant, kind)
        }
        None => (AcpRequestKind::Unknown, "<missing>".to_string()),
    }
}

fn is_strict_mcp_ident_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// True only when `params.toolCall` names a tool belonging to an MCP server
/// explicitly injected into this session (`spec.mcp_servers`), using an exact
/// structured identifier (no whitespace, path separators, or prose matching).
/// Actual facade/action authorization remains enforced at the Tachi HTTP `/mcp`
/// endpoint via the session's scoped `ExecutionGrant`.
fn is_admitted_mcp_tool_request(params: &Value, admitted_mcp_servers: &[String]) -> bool {
    if admitted_mcp_servers.is_empty() {
        return false;
    }
    let Some(tool_call) = params.get("toolCall") else {
        return false;
    };
    let raw_input = tool_call.get("rawInput");
    let candidate = if raw_input
        .and_then(|ri| ri.get("variant"))
        .and_then(Value::as_str)
        == Some("MCPTool")
    {
        raw_input
            .and_then(|ri| ri.get("tool_name"))
            .and_then(Value::as_str)
    } else if let Some(name) = tool_call.get("name").and_then(Value::as_str) {
        Some(name)
    } else {
        tool_call.get("title").and_then(Value::as_str)
    };
    let Some(ident) = candidate.map(str::trim).filter(|s| !s.is_empty() && s.len() <= 128) else {
        return false;
    };
    if !ident
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/' | b':'))
    {
        return false;
    }
    for server in admitted_mcp_servers {
        let srv = server.trim();
        if !is_strict_mcp_ident_token(srv) {
            continue;
        }
        for prefix in [
            format!("mcp__{srv}__"),
            format!("{srv}__"),
            format!("{srv}/"),
            format!("{srv}:"),
        ] {
            if let Some(tool) = ident.strip_prefix(&prefix) {
                if is_strict_mcp_ident_token(tool) {
                    return true;
                }
            }
        }
        // OpenCode ACP names `tachi` server tools `tachi_tachi_<facade>` (single
        // underscore). Require the tool suffix itself to begin with `{srv}_` so
        // an admitted server name never collides with ordinary snake_case tools.
        let single_prefix = format!("{srv}_{srv}_");
        if let Some(rest) = ident.strip_prefix(&single_prefix) {
            if is_strict_mcp_ident_token(rest) {
                return true;
            }
        }
    }
    false
}

/// Authorize one ACP permission request under the given profile label, returning
/// both the JSON-RPC outcome and the receipt context.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn native_permission_decision(
    permission_label: &str,
    params: &Value,
) -> AcpPermissionDecision {
    native_permission_decision_with_mcp(permission_label, params, &[])
}

pub(super) fn native_permission_decision_with_mcp(
    permission_label: &str,
    params: &Value,
    admitted_mcp_servers: &[String],
) -> AcpPermissionDecision {
    let (kind, raw_kind) = classify_acp_request_kind_with_mcp(params, admitted_mcp_servers);
    // profile -> verdict table. `approve-reads` is the only label the spec layer
    // emits for unmanaged runs; anything else reaches the authorizer only for
    // server-managed profiles or in error (fail-closed). Under `approve-reads`
    // only a `ReadOp` is allowed; write/execute/unknown all DENY with a receipt.
    let allowed = match permission_label {
        "approve-reads" => kind == AcpRequestKind::ReadOp,
        "server-read-only" => matches!(
            kind,
            AcpRequestKind::ReadOp | AcpRequestKind::ExecuteOp | AcpRequestKind::AdmittedMcpOp
        ),
        "server-workspace-write" => matches!(
            kind,
            AcpRequestKind::ReadOp
                | AcpRequestKind::WriteOp
                | AcpRequestKind::ExecuteOp
                | AcpRequestKind::AdmittedMcpOp
        ),
        _ => false,
    };
    let response = outcome_for(params, allowed);

    AcpPermissionDecision {
        response,
        kind,
        raw_kind,
        allowed,
    }
}

fn outcome_for(params: &Value, allowed: bool) -> Value {
    let selected = if allowed {
        select_allow_option(params)
    } else {
        select_deny_option(params)
    };
    selected
        .map(selected_outcome)
        .unwrap_or_else(cancelled_outcome)
}

#[cfg(any(unix, windows))]
use std::path::{Component, Path};

#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AcpInteractiveAction {
    AutoAllow,
    AskOwner,
    AutoDeny,
}

#[cfg(any(unix, windows))]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn interactive_permission_action(
    permission_label: &str,
    params: &Value,
    workspace_cwd: &Path,
) -> AcpInteractiveAction {
    interactive_permission_action_with_mcp(permission_label, params, workspace_cwd, &[])
}

#[cfg(any(unix, windows))]
pub(super) fn interactive_permission_action_with_mcp(
    permission_label: &str,
    params: &Value,
    workspace_cwd: &Path,
    admitted_mcp_servers: &[String],
) -> AcpInteractiveAction {
    let kind = classify_acp_request_kind_with_mcp(params, admitted_mcp_servers).0;
    let can_ask = single_allow_option(params).is_some();
    match permission_label {
        "approve-reads" => {
            if kind == AcpRequestKind::ReadOp && can_ask {
                AcpInteractiveAction::AskOwner
            } else {
                AcpInteractiveAction::AutoDeny
            }
        }
        "server-read-only" => match kind {
            AcpRequestKind::ReadOp | AcpRequestKind::AdmittedMcpOp
                if select_allow_option(params).is_some() =>
            {
                AcpInteractiveAction::AutoAllow
            }
            AcpRequestKind::ExecuteOp if can_ask => AcpInteractiveAction::AskOwner,
            _ => AcpInteractiveAction::AutoDeny,
        },
        "server-workspace-write" => match kind {
            AcpRequestKind::ReadOp | AcpRequestKind::AdmittedMcpOp
                if select_allow_option(params).is_some() =>
            {
                AcpInteractiveAction::AutoAllow
            }
            AcpRequestKind::WriteOp => {
                if write_locations_confined_to_cwd(params, workspace_cwd)
                    && select_allow_option(params).is_some()
                {
                    AcpInteractiveAction::AutoAllow
                } else if can_ask {
                    AcpInteractiveAction::AskOwner
                } else {
                    AcpInteractiveAction::AutoDeny
                }
            }
            AcpRequestKind::ExecuteOp if can_ask => AcpInteractiveAction::AskOwner,
            _ => AcpInteractiveAction::AutoDeny,
        },
        _ => AcpInteractiveAction::AutoDeny,
    }
}

#[cfg(any(unix, windows))]
fn write_locations_confined_to_cwd(params: &Value, workspace_cwd: &Path) -> bool {
    let Some(locations) = params
        .get("toolCall")
        .and_then(|tc| tc.get("locations"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    if locations.is_empty() || locations.len() > 64 {
        return false;
    }
    let canonical_cwd = std::fs::canonicalize(workspace_cwd).ok();
    for item in locations {
        let Some(raw_path) = item.get("path").and_then(Value::as_str) else {
            return false;
        };
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return false;
        }
        let candidate = Path::new(trimmed);
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return false;
        }
        let joined = if candidate.is_absolute() {
            if !workspace_cwd.is_absolute() || !candidate.starts_with(workspace_cwd) {
                return false;
            }
            candidate.to_path_buf()
        } else {
            workspace_cwd.join(candidate)
        };
        if let Some(ref canon_root) = canonical_cwd {
            let mut probe: &Path = &joined;
            while !probe.exists() {
                let Some(parent) = probe.parent() else {
                    break;
                };
                probe = parent;
            }
            if probe.exists() {
                let Ok(canon_probe) = std::fs::canonicalize(probe) else {
                    return false;
                };
                if !canon_probe.starts_with(canon_root) {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(test)]
pub(super) fn interactive_permission_eligible(
    permission_label: &str,
    params: &Value,
    workspace_cwd: &Path,
) -> bool {
    interactive_permission_action(permission_label, params, workspace_cwd)
        == AcpInteractiveAction::AskOwner
}

#[cfg(any(unix, windows))]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn interactive_permission_decision(
    permission_label: &str,
    params: &Value,
    workspace_cwd: &Path,
    approved: bool,
) -> AcpPermissionDecision {
    interactive_permission_decision_with_mcp(permission_label, params, workspace_cwd, &[], approved)
}

#[cfg(any(unix, windows))]
pub(super) fn interactive_permission_decision_with_mcp(
    permission_label: &str,
    params: &Value,
    workspace_cwd: &Path,
    admitted_mcp_servers: &[String],
    approved: bool,
) -> AcpPermissionDecision {
    let (kind, raw_kind) = classify_acp_request_kind_with_mcp(params, admitted_mcp_servers);
    let action = interactive_permission_action_with_mcp(
        permission_label,
        params,
        workspace_cwd,
        admitted_mcp_servers,
    );
    let want_allow = match action {
        AcpInteractiveAction::AutoAllow => true,
        AcpInteractiveAction::AskOwner => approved,
        AcpInteractiveAction::AutoDeny => false,
    };
    let chosen_allow = if want_allow {
        if action == AcpInteractiveAction::AutoAllow {
            select_allow_option(params)
        } else {
            single_allow_option(params)
        }
    } else {
        None
    };
    let allowed = chosen_allow.is_some();
    let response = if let Some(option_id) = chosen_allow {
        selected_outcome(option_id)
    } else {
        interactive_deny_option(params)
            .map(selected_outcome)
            .unwrap_or_else(cancelled_outcome)
    };
    AcpPermissionDecision {
        response,
        kind,
        raw_kind,
        allowed,
    }
}

#[cfg(any(unix, windows))]
fn single_allow_option(params: &Value) -> Option<String> {
    let options = params["options"].as_array()?;
    let option = options
        .iter()
        .find(|option| option["kind"] == "allow_once")?;
    unique_option_id(options, option)
}

#[cfg(any(unix, windows))]
fn interactive_deny_option(params: &Value) -> Option<String> {
    let options = params["options"].as_array()?;
    let option = options.iter().find(|option| {
        matches!(
            option["kind"].as_str(),
            Some("reject_once" | "reject_always")
        )
    })?;
    unique_option_id(options, option)
}

fn unique_option_id(options: &[Value], option: &Value) -> Option<String> {
    let id = option["optionId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 1024)?;
    // The wire carries only the selected ID, so aliases cannot give it a
    // second meaning in another option, including an allow option on denial.
    if options
        .iter()
        .filter(|candidate| {
            candidate["optionId"].as_str() == Some(id)
                || candidate.get("id").and_then(Value::as_str) == Some(id)
        })
        .count()
        != 1
        || option.get("id").is_some_and(|alias| alias != id)
    {
        return None;
    }
    Some(id.to_string())
}

fn selected_outcome(option_id: String) -> Value {
    json!({
        "outcome": {
            "outcome": "selected",
            "optionId": option_id,
        }
    })
}

fn cancelled_outcome() -> Value {
    json!({
        "outcome": {
            "outcome": "cancelled",
        }
    })
}

/// ALLOW-path option selection. #894 S0 round 2: selects strictly by the ACP
/// typed `PermissionOption.kind` field — `allow_once` preferred, else
/// `allow_always` — **never** by substring-matching `optionId`/`name`. No
/// substring matching exists anywhere in option selection any more (neither
/// ALLOW nor DENY). If no option advertises an allow kind, there is no
/// ACP-legal way to positively approve, so the caller falls back to the
/// `cancelled` outcome — the same legal-refusal shape DENY uses when it has
/// nothing to select either.
///
/// The response carries only the option's ID, so an ID that another option
/// also answers to is skipped for the next candidate, exactly as the
/// interactive path does: a denial could otherwise be read as the approval
/// sharing its ID.
fn select_allow_option(params: &Value) -> Option<String> {
    let options = params.get("options").and_then(Value::as_array)?;
    for wanted_kind in ["allow_once", "allow_always"] {
        for option in options
            .iter()
            .filter(|option| option.get("kind").and_then(Value::as_str) == Some(wanted_kind))
        {
            if let Some(id) = unique_option_id(options, option) {
                return Some(id);
            }
        }
    }
    None
}

/// DENY-path option selection. Selects strictly by the ACP typed
/// `PermissionOption.kind` field (`reject_once` / `reject_always`) — **never**
/// by substring-matching the option's `optionId`/`name`. If no option
/// advertises a reject kind, there is no ACP-legal way to positively refuse,
/// so the caller falls back to the `cancelled` outcome, which the ACP spec
/// defines as the client's own refusal to select any option — a legal DENY
/// response that does not require a reject-kind option to exist.
fn select_deny_option(params: &Value) -> Option<String> {
    let options = params.get("options").and_then(Value::as_array)?;
    for option in options.iter().filter(|option| {
        matches!(
            option.get("kind").and_then(Value::as_str),
            Some("reject_once" | "reject_always")
        )
    }) {
        if let Some(id) = unique_option_id(options, option) {
            return Some(id);
        }
    }
    None
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn native_interactive_permission_denial_never_selects_an_ambiguous_option() {
        let cancelled = json!({"outcome":{"outcome":"cancelled"}});
        for options in [
            json!([
                {"optionId":"shared","kind":"allow_once"},
                {"optionId":"shared","kind":"reject_once"}
            ]),
            json!([
                {"optionId":"once","kind":"allow_once"},
                {"optionId":"shared","kind":"allow_always"},
                {"optionId":"shared","kind":"reject_once"}
            ]),
            json!([
                {"optionId":"once","kind":"allow_once"},
                {"optionId":"deny","id":"once","kind":"reject_once"}
            ]),
            json!([
                {"optionId":"once","kind":"allow_once"},
                {"id":"deny","kind":"reject_once"}
            ]),
        ] {
            let request = json!({"toolCall":{"kind":"read"},"options":options});
            let decision =
                interactive_permission_decision("approve-reads", &request, Path::new("."), false);
            assert!(!decision.allowed);
            assert_eq!(decision.response, cancelled, "request={request}");
        }
        let valid = json!({"toolCall":{"kind":"read"},"options":[
            {"optionId":"once","kind":"allow_once"},
            {"optionId":"deny","id":"deny","kind":"reject_once"}
        ]});
        assert_eq!(
            interactive_permission_decision("approve-reads", &valid, Path::new("."), false)
                .response,
            json!({"outcome":{"outcome":"selected","optionId":"deny"}})
        );
        assert_eq!(
            interactive_permission_decision("approve-reads", &valid, Path::new("."), true).response,
            json!({"outcome":{"outcome":"selected","optionId":"once"}})
        );
        let mut alias_collision = valid;
        alias_collision["options"][1]["id"] = json!("once");
        let decision = interactive_permission_decision(
            "approve-reads",
            &alias_collision,
            Path::new("."),
            true,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.response, cancelled);
    }

    #[test]
    fn managed_interactive_escalation_preserves_ceiling_and_checks_write_locations() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let opts = json!([
            {"optionId":"once","kind":"allow_once"},
            {"optionId":"deny","kind":"reject_once"}
        ]);

        // Read-only profile: ReadOp auto-allows, ExecuteOp escalates to AskOwner,
        // WriteOp and Unknown auto-deny (monotone ceiling).
        let read_req = json!({"toolCall":{"kind":"read"},"options":opts});
        let exec_req = json!({"toolCall":{"kind":"execute","title":"git status"},"options":opts});
        let write_in_cwd = json!({
            "toolCall":{"kind":"edit","locations":[{"path":"src/lib.rs"}]},
            "options":opts
        });
        assert_eq!(
            interactive_permission_action("server-read-only", &read_req, &cwd),
            AcpInteractiveAction::AutoAllow
        );
        assert_eq!(
            interactive_permission_action("server-read-only", &exec_req, &cwd),
            AcpInteractiveAction::AskOwner
        );
        assert_eq!(
            interactive_permission_action("server-read-only", &write_in_cwd, &cwd),
            AcpInteractiveAction::AutoDeny,
            "interactive mode must never widen a read-only ceiling to allow writes"
        );

        // Workspace-write profile: in-cwd WriteOp auto-allows; unlocated or
        // escaping WriteOp and ExecuteOp escalate to AskOwner; Unknown denies.
        assert_eq!(
            interactive_permission_action("server-workspace-write", &write_in_cwd, &cwd),
            AcpInteractiveAction::AutoAllow
        );
        let write_no_loc = json!({"toolCall":{"kind":"edit","title":"Edit files"},"options":opts});
        let write_escape = json!({
            "toolCall":{"kind":"edit","locations":[{"path":"../outside.rs"}]},
            "options":opts
        });
        assert_eq!(
            interactive_permission_action("server-workspace-write", &write_no_loc, &cwd),
            AcpInteractiveAction::AskOwner
        );
        assert_eq!(
            interactive_permission_action("server-workspace-write", &write_escape, &cwd),
            AcpInteractiveAction::AskOwner
        );
        assert_eq!(
            interactive_permission_action("server-workspace-write", &exec_req, &cwd),
            AcpInteractiveAction::AskOwner
        );
        let unknown_req = json!({"toolCall":{"kind":"other"},"options":opts});
        assert_eq!(
            interactive_permission_action("server-workspace-write", &unknown_req, &cwd),
            AcpInteractiveAction::AutoDeny
        );
    }

    #[test]
    fn admitted_mcp_tool_permission_allows_injected_server_once_and_rejects_unadmitted_or_prose() {
        let admitted = vec!["tachi".to_string()];
        let opts = json!([
            {"optionId":"always-allow","kind":"allow_always"},
            {"optionId":"allow-once","kind":"allow_once"},
            {"optionId":"reject-once","kind":"reject_once"}
        ]);

        let grok_mcp = json!({
            "toolCall": {
                "kind": "other",
                "title": "tachi__tachi_memory",
                "rawInput": {
                    "variant": "MCPTool",
                    "tool_name": "tachi__tachi_memory",
                    "tool_input": {"action": "briefing"}
                }
            },
            "options": opts
        });
        let dec = native_permission_decision_with_mcp("server-read-only", &grok_mcp, &admitted);
        assert!(dec.allowed);
        assert_eq!(dec.kind, AcpRequestKind::AdmittedMcpOp);
        assert_eq!(dec.response["outcome"]["optionId"], "allow-once");

        // Unmanaged `approve-reads` and runs with no admitted MCP servers still deny.
        assert!(!native_permission_decision_with_mcp("approve-reads", &grok_mcp, &admitted).allowed);
        assert!(!native_permission_decision_with_mcp("server-read-only", &grok_mcp, &[]).allowed);

        // Foreign MCP server, built-in `other` tools, prose titles, and conflicting kinds deny.
        for bad in [
            json!({"toolCall":{"kind":"other","title":"other__tachi_memory"},"options":opts}),
            json!({"toolCall":{"kind":"other","title":"search_tool"},"options":opts}),
            json!({"toolCall":{"kind":"other","title":"run tachi__tachi_memory now"},"options":opts}),
            json!({"toolCall":{"kind":"other","title":"tachi__tachi_memory"},"kind":"edit","options":opts}),
        ] {
            assert!(
                !native_permission_decision_with_mcp("server-read-only", &bad, &admitted).allowed,
                "must reject {bad}"
            );
        }
    }
}
