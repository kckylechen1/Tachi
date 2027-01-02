use std::path::Path;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::super::dispatch_v2::append_trajectory_event;
use super::permission::{native_permission_decision_with_mcp, AcpPermissionDecision};
use super::protocol::{
    compact_json, ensure_session_id, extract_agent_session_id, extract_available_models,
    extract_model_config_option, extract_model_config_update, extract_session_id,
    extract_text_recursive, extract_update_text, format_json_rpc_error,
    is_json_rpc_notification, is_json_rpc_request, is_session_update,
    is_untagged_config_warning_chunk, response_id_matches,
};
use super::session::read_stored_acp_session_id;
use super::{
    NativeAcpConnection, NativeAcpEventTarget, NativeAcpPromptOutcome, NativeAcpRunMode,
    NativeAcpRunSpec, NativeAcpStagedEvent, ACP_PROTOCOL_VERSION,
};

impl NativeAcpConnection {
    pub(super) fn new(
        stdin: super::AdapterInput,
        stdout: super::AdapterOutput,
        spec: &NativeAcpRunSpec,
        dispatch_id: &str,
        agent: &str,
        _run_dir: &Path,
        trajectory_path: &Path,
        defer_worker_text: bool,
    ) -> Self {
        Self {
            #[cfg(any(unix, windows))]
            approval: spec.approval.clone(),
            #[cfg(any(unix, windows))]
            run_dir: _run_dir.to_path_buf(),
            workspace_cwd: spec.sandbox_cwd.clone().unwrap_or_else(|| spec.cwd.clone()),
            stdin: Some(stdin),
            stdout_lines: BufReader::new(stdout).lines(),
            raw_messages: Vec::new(),
            final_text_parts: Vec::new(),
            mapped_events: 0,
            staged_events: Vec::new(),
            observed_model: None,
            available_models: None,
            request_index: 0,
            turn_number: 0,
            session_id: None,
            agent_session_id: None,
            config_options: Value::Null,
            events_path: spec.managed.then(|| _run_dir.join("events.jsonl")),
            permission_label: spec.permission_label.clone(),
            admitted_mcp_servers: spec
                .mcp_servers
                .iter()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect(),
            startup_diagnostics_open: true,
            defer_worker_text,
            dispatch_id: dispatch_id.to_string(),
            agent: agent.to_string(),
            trajectory_path: trajectory_path.to_path_buf(),
        }
    }

    pub(super) async fn run_prompt_turn(
        &mut self,
        spec: &NativeAcpRunSpec,
    ) -> Result<NativeAcpPromptOutcome, String> {
        if let Some(session_id) = self.session_id.clone() {
            return self.prompt_existing(spec, session_id, true).await;
        }
        let initialize = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": {
                            "readTextFile": false,
                            "writeTextFile": false,
                        },
                        "terminal": false,
                    },
                    "clientInfo": {
                        "name": "tachi",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
            .await?;

        if spec.mcp_servers.iter().any(|entry| entry["type"] == "http")
            && initialize["agentCapabilities"]["mcpCapabilities"]["http"] != true
        {
            return Err("native ACP agent did not advertise mcpCapabilities.http=true; requested HTTP MCP injection cannot be silently dropped".into());
        }

        if spec.managed && initialize["protocolVersion"] != ACP_PROTOCOL_VERSION {
            return Err("native Session requires ACP protocolVersion=1".into());
        }
        let stored_session_id = if !spec.managed && spec.mode == NativeAcpRunMode::Session {
            spec.session_record_path
                .as_ref()
                .and_then(|path| read_stored_acp_session_id(path))
        } else {
            None
        };

        let mut used_existing_session = false;
        let session_result = if let Some(session_id) = stored_session_id.as_deref() {
            match self
                .resume_or_load_session(session_id, &spec.cwd, &spec.mcp_servers)
                .await
            {
                Ok(result) => {
                    used_existing_session = true;
                    result
                }
                Err(err) => {
                    return Err(format!(
                        "session recovery failed; refusing replacement session: {err}"
                    ))
                }
            }
        } else {
            self.new_session(&spec.cwd, &spec.mcp_servers).await?
        };

        let session_id = extract_session_id(&session_result).ok_or_else(|| {
            format!(
                "Native ACP session response did not include sessionId: {}",
                compact_json(&session_result)
            )
        })?;
        // A session result with configOptions is a complete current snapshot;
        // an absent configOptions field is not. In particular, session/load
        // may send a config_option_update before its response, and that
        // interleaved carrier evidence must survive a response that simply
        // omits the optional config surface.
        if session_result.get("configOptions").is_some() {
            self.observed_model = extract_model_config_option(&session_result);
        }
        if let Some(available) = extract_available_models(&session_result) {
            self.available_models = Some(available);
        }
        self.agent_session_id = extract_agent_session_id(&session_result);
        self.session_id = Some(session_id.clone());
        self.config_options = session_result
            .get("configOptions")
            .cloned()
            .unwrap_or(Value::Null);
        if spec.managed {
            self.negotiate_profile(spec, &session_id).await?;
        }
        crate::staffing_ops::presence::worker_event("ready", "acp_session_initialized");
        self.prompt_existing(spec, session_id, used_existing_session)
            .await
    }

    async fn prompt_existing(
        &mut self,
        spec: &NativeAcpRunSpec,
        session_id: String,
        used_existing_session: bool,
    ) -> Result<NativeAcpPromptOutcome, String> {
        self.final_text_parts.clear();
        if used_existing_session || self.turn_number > 1 {
            self.startup_diagnostics_open = false;
        }
        if spec.managed {
            self.check_profile(spec)?;
        }
        crate::staffing_ops::presence::worker_event("busy", "acp_prompt_sent");
        let prompt_result = self
            .request_with_profile(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": [{"type":"text", "text":spec.prompt}],
                }),
                spec.managed.then_some(spec),
            )
            .await?;
        self.startup_diagnostics_open = false;
        if spec.managed {
            self.check_profile(spec)?;
            match prompt_result["stopReason"].as_str() {
                Some("end_turn") => {}
                Some(reason) => {
                    return Err(format!(
                        "native turn stopped with {reason}; no automatic retry"
                    ))
                }
                None => return Err("native turn returned without a terminal stopReason".into()),
            }
        }
        let output = if self.final_text_parts.is_empty() {
            extract_text_recursive(&prompt_result).unwrap_or_default()
        } else {
            self.final_text_parts.join("")
        };
        if spec.managed && output.trim().is_empty() {
            return Err(
                "native terminal turn has no result text; execution is not accepted".into(),
            );
        }
        Ok(NativeAcpPromptOutcome {
            output,
            session_id,
            agent_session_id: self.agent_session_id.clone(),
            raw_messages: self.raw_messages.clone(),
            mapped_events: self.mapped_events,
            prompt_result,
            used_existing_session,
            observed_model: self.observed_model.clone(),
            staged_events: self.staged_events.clone(),
        })
    }

    async fn resume_or_load_session(
        &mut self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: &[Value],
    ) -> Result<Value, String> {
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        // ACP session/load carries replacement MCP descriptors. A resume-only
        // adapter may retain the old seat/project, so injected sessions use the
        // load contract explicitly rather than assume resume applied headers.
        if !mcp_servers.is_empty() {
            return self
                .request("session/load", params)
                .await
                .map(|result| ensure_session_id(result, session_id));
        }
        match self.request("session/resume", params.clone()).await {
            Ok(result) => Ok(ensure_session_id(result, session_id)),
            Err(resume_err) => match self.request("session/load", params).await {
                Ok(result) => Ok(ensure_session_id(result, session_id)),
                Err(load_err) => Err(format!(
                    "session/resume failed: {resume_err}; session/load failed: {load_err}"
                )),
            },
        }
    }

    async fn new_session(&mut self, cwd: &Path, mcp_servers: &[Value]) -> Result<Value, String> {
        self.request(
            "session/new",
            json!({
                "cwd": cwd.to_string_lossy(),
                "mcpServers": mcp_servers,
            }),
        )
        .await
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with_profile(method, params, None).await
    }

    async fn request_with_profile(
        &mut self,
        method: &str,
        params: Value,
        profile: Option<&NativeAcpRunSpec>,
    ) -> Result<Value, String> {
        self.request_index += 1;
        let id = format!("tachi-acp-{}", self.request_index);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send_message(request).await?;
        loop {
            let message = self.read_message().await?;
            if response_id_matches(&message, &id) {
                if let Some(error) = message.get("error") {
                    return Err(format!(
                        "ACP request '{method}' failed: {}",
                        format_json_rpc_error(error)
                    ));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            if is_json_rpc_request(&message) {
                self.handle_agent_request(message).await?;
            } else if is_session_update(&message) {
                self.map_session_update(&message);
                if let Some(spec) = profile {
                    // Fail on the first mismatch, before a later update or tool approval.
                    self.check_profile(spec)?;
                }
            } else if is_json_rpc_notification(&message) {
                self.map_generic_notification(&message);
            }
        }
    }

    pub(super) async fn send_message(&mut self, message: Value) -> Result<(), String> {
        let line = serde_json::to_string(&message)
            .map_err(|err| format!("serialize ACP message: {err}"))?;
        self.record_raw("client", &message)?;
        self.raw_messages.push(message);
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "Native ACP adapter stdin is closed".to_string())?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|err| format!("write ACP request: {err}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|err| format!("write ACP request newline: {err}"))?;
        stdin
            .flush()
            .await
            .map_err(|err| format!("flush ACP request: {err}"))
    }

    pub(super) async fn read_message(&mut self) -> Result<Value, String> {
        loop {
            let line = self
                .stdout_lines
                .next_line()
                .await
                .map_err(|err| format!("read ACP response: {err}"))?
                .ok_or_else(|| "Native ACP adapter exited before responding".to_string())?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message = serde_json::from_str::<Value>(trimmed)
                .map_err(|err| format!("parse ACP JSON-RPC line '{trimmed}': {err}"))?;
            self.record_raw("agent", &message)?;
            self.raw_messages.push(message.clone());
            return Ok(message);
        }
    }

    pub(super) async fn handle_agent_request(&mut self, message: Value) -> Result<(), String> {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let response = if method.contains("permission") {
            let mut decision = native_permission_decision_with_mcp(
                &self.permission_label,
                &params,
                &self.admitted_mcp_servers,
            );
            #[cfg(any(unix, windows))]
            if let Some(context) = &self.approval {
                let action = if method == "session/request_permission" && !self.defer_worker_text {
                    super::permission::interactive_permission_action_with_mcp(
                        &self.permission_label,
                        &params,
                        &self.workspace_cwd,
                        &self.admitted_mcp_servers,
                    )
                } else {
                    super::permission::AcpInteractiveAction::AutoDeny
                };
                let approved = match action {
                    super::permission::AcpInteractiveAction::AutoAllow => true,
                    super::permission::AcpInteractiveAction::AskOwner => {
                        match context
                            .decide(&self.run_dir, &self.dispatch_id, &params)
                            .await
                        {
                            Ok(approved) => approved,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "Native ACP interactive permission denied"
                                );
                                false
                            }
                        }
                    }
                    super::permission::AcpInteractiveAction::AutoDeny => false,
                };
                decision = super::permission::interactive_permission_decision_with_mcp(
                    &self.permission_label,
                    &params,
                    &self.workspace_cwd,
                    &self.admitted_mcp_servers,
                    approved,
                );
            }
            self.append_permission_receipt(&decision);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": decision.response,
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Tachi native ACP client does not implement '{method}'"),
                },
            })
        };
        self.send_message(response).await
    }

    /// Emit a fail-closed receipt for every ACP permission decision, naming the
    /// typed request kind and the verdict (#894 S0). A DENY additionally logs
    /// loudly so an unexpected auto-deny is visible in the daemon log.
    ///
    /// #894 S0 round 2: there is exactly one authorizer now (the typed
    /// taxonomy in `permission.rs`) — the earlier `legacy_heuristic` /
    /// `typed_taxonomy` distinction is gone along with the deprecated
    /// substring authorizer it described. `authorizer` stays in the receipt
    /// schema as a fixed constant so existing consumers don't need a schema
    /// migration for this field.
    fn append_permission_receipt(&mut self, decision: &AcpPermissionDecision) {
        let verdict = if decision.allowed { "allow" } else { "deny" };
        const AUTHORIZER: &str = "typed_taxonomy";
        // `raw_kind` is attacker-influenced (it comes straight off the child
        // ACP agent's request, not our own code) — sanitize before it lands
        // in the trajectory log or the tracing log line, so a hostile agent
        // can't inject control characters / newlines or blow up the log with
        // an oversized field.
        let raw_kind = if self.defer_worker_text {
            "[withheld pending exec_env_postflight]".to_string()
        } else {
            sanitize_receipt_field(&decision.raw_kind)
        };
        let event = json!({
            "event": "acp_native_permission_receipt",
            "dispatch_id": self.dispatch_id,
            "agent": self.agent,
            "permission_profile": self.permission_label,
            "request_kind": decision.kind.as_str(),
            "raw_tool_kind": raw_kind,
            "verdict": verdict,
            "authorizer": AUTHORIZER,
            "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        });
        if self.defer_worker_text {
            self.staged_events.push(NativeAcpStagedEvent {
                target: NativeAcpEventTarget::PostflightReceipt,
                payload: event,
            });
        } else {
            append_trajectory_event(&self.trajectory_path, event);
        }
        if !decision.allowed {
            tracing::warn!(
                target: "tachi::acp::permission",
                dispatch_id = %self.dispatch_id,
                agent = %self.agent,
                request_kind = decision.kind.as_str(),
                raw_tool_kind = %raw_kind,
                authorizer = AUTHORIZER,
                "ACP permission request DENIED under profile '{}' (request kind '{}')",
                self.permission_label,
                decision.kind.as_str(),
            );
        }
    }

    pub(super) fn map_session_update(&mut self, message: &Value) {
        let Some(params) = message.get("params") else {
            return;
        };
        if self
            .session_id
            .as_deref()
            .is_some_and(|session| params["sessionId"].as_str() != Some(session))
        {
            return;
        }
        let update = params.get("update").unwrap_or(params);
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("type"))
            .or_else(|| update.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("session/update");
        let text = extract_update_text(update).or_else(|| extract_update_text(params));
        let lower = kind.to_ascii_lowercase();
        if let Some(model) = extract_model_config_update(update) {
            // ACP sends the complete current option list for this update. A
            // missing model category means the carrier no longer gives us
            // model evidence, so do not retain an older value as observed.
            self.observed_model = model;
            self.config_options = update["configOptions"].clone();
        }
        if let Some(available) = extract_available_models(update) {
            self.available_models = Some(available);
        }
        let event = if lower.contains("message") || text.is_some() {
            "acp_native_message"
        } else if lower.contains("tool") {
            "acp_native_tool_event"
        } else if lower.contains("permission") || lower.contains("approval") {
            "acp_native_permission_event"
        } else if lower.contains("diff") || lower.contains("edit") {
            "acp_native_diff_event"
        } else if lower.contains("error") || lower.contains("cancel") || lower.contains("status") {
            "acp_native_lifecycle_event"
        } else {
            "acp_native_event"
        };
        if matches!(
            kind,
            "agent_thought_chunk" | "tool_call" | "tool_call_update"
        ) {
            self.startup_diagnostics_open = false;
        }
        if kind == "agent_message_chunk" {
            if let Some(text) = text.as_deref() {
                if self.startup_diagnostics_open && is_untagged_config_warning_chunk(update, text) {
                    // Drop pre-answer startup diagnostic chunks from final_text_parts
                    // while still recording the mapped progress/trajectory event below.
                } else {
                    self.startup_diagnostics_open = false;
                    self.final_text_parts.push(text.to_string());
                }
            }
        }
        self.append_mapped_event(event, kind, text);
    }

    fn map_generic_notification(&mut self, message: &Value) {
        let kind = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("notification");
        let text = extract_text_recursive(message);
        self.append_mapped_event("acp_native_notification", kind, text);
    }

    fn append_mapped_event(&mut self, event: &str, kind: &str, text: Option<String>) {
        let mapped = json!({
            "event": event,
            "dispatch_id": self.dispatch_id,
            "agent": self.agent,
            "acp_event": kind,
            "text": text,
            "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        });
        let target = if event == "acp_native_message" {
            NativeAcpEventTarget::Progress
        } else {
            NativeAcpEventTarget::Trajectory
        };
        self.staged_events.push(NativeAcpStagedEvent {
            target,
            payload: mapped,
        });
        self.mapped_events += 1;
    }

    pub(super) async fn close_stdin(&mut self) -> Result<(), String> {
        if let Some(mut stdin) = self.stdin.take() {
            stdin
                .shutdown()
                .await
                .map_err(|err| format!("shutdown ACP stdin: {err}"))?;
        }
        Ok(())
    }
}

/// Sanitize an attacker-influenced string (the raw ACP `toolCall.kind` value,
/// sent by the child agent process, not by our own code) before it lands in a
/// trajectory event or a tracing log line: strip control characters (no
/// injected newlines / escape sequences into the log stream) and cap the
/// length at 64 chars (no unbounded-size field from a hostile agent).
pub(super) fn sanitize_receipt_field(value: &str) -> String {
    const MAX_LEN: usize = 64;
    let cleaned: String = value.chars().filter(|ch| !ch.is_control()).collect();
    let truncated: String = cleaned.chars().take(MAX_LEN).collect();
    if truncated.is_empty() {
        "<empty>".to_string()
    } else {
        truncated
    }
}

impl NativeAcpConnection {
    pub(super) fn record_raw(&self, direction: &str, message: &Value) -> Result<(), String> {
        match &self.events_path {
            Some(path) => super::supervised::append_raw_event(path, direction, message),
            None => Ok(()),
        }
    }

    pub(super) fn current_option(&self, category: &str) -> Option<&str> {
        self.config_options
            .as_array()?
            .iter()
            .find(|option| option["category"] == category)?["currentValue"]
            .as_str()
    }

    pub(super) async fn negotiate_profile(
        &mut self,
        spec: &NativeAcpRunSpec,
        session: &str,
    ) -> Result<(), String> {
        for (category, field) in [("model", "model"), ("thought_level", "effort")] {
            let Some(requested) = spec.metadata["profile_contract"][field].as_str() else {
                continue;
            };
            let option = self.config_options.as_array().and_then(|options| options.iter()
                .find(|option| option["category"] == category)).cloned()
                .ok_or_else(|| format!("native adapter does not advertise {category}; cannot verify requested {requested}"))?;
            let id = option["id"]
                .as_str()
                .ok_or("native configuration option lacks an ACP v1 id")?;
            if !advertises(&option["options"], requested) {
                return Err(format!(
                    "native adapter does not offer requested {category}={requested}; no fallback"
                ));
            }
            if category == "model" {
                if let Some(available) = &self.available_models {
                    if !available.iter().any(|id| id == requested) {
                        return Err(format!(
                            "native adapter models.availableModels does not permit requested model={requested}; no fallback"
                        ));
                    }
                }
            }
            // Always send session/set_config_option even when currentValue already
            // matches: adapters such as OpenCode report an unpinned session/new default
            // that later async catalog refreshes overwrite unless explicitly pinned.
            let response = self
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session, "configId": id, "value": requested,
                    }),
                )
                .await?;
            self.config_options = response
                .get("configOptions")
                .cloned()
                .ok_or("native config selection returned no observed options")?;
            if let Some(available) = extract_available_models(&response) {
                self.available_models = Some(available);
            }
            self.observed_model = self.current_option("model").map(str::to_owned);
            if self.current_option(category) != Some(requested) {
                return Err(format!(
                    "native adapter did not acknowledge {category}={requested}; no prompt sent"
                ));
            }
        }
        self.check_profile(spec)
    }

    pub(super) fn check_profile(&self, spec: &NativeAcpRunSpec) -> Result<(), String> {
        for (category, field) in [("model", "model"), ("thought_level", "effort")] {
            if let Some(requested) = spec.metadata["profile_contract"][field].as_str() {
                if self.current_option(category) != Some(requested) {
                    return Err(format!("native model identity mismatch: requested {category}={requested}, observed={:?}; no automatic retry", self.current_option(category)));
                }
                if category == "model" {
                    if let Some(available) = &self.available_models {
                        if !available.iter().any(|id| id == requested) {
                            return Err(format!(
                                "native adapter models.availableModels does not permit requested model={requested}; no automatic retry"
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn cancel_session(&mut self) -> Result<(), String> {
        if let Some(session) = &self.session_id {
            self.send_message(
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
            )
            .await?;
        }
        Ok(())
    }
}

fn advertises(options: &Value, value: &str) -> bool {
    options.as_array().is_some_and(|options| {
        options
            .iter()
            .any(|option| option["value"] == value || advertises(&option["options"], value))
    })
}

impl super::supervised::SessionDriver for NativeAcpConnection {
    type IdleMessage = Value;

    fn dispatch_id(&self) -> &str {
        &self.dispatch_id
    }

    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn observed(&self) -> Value {
        json!({"model":self.current_option("model"),"effort":self.current_option("thought_level")})
    }

    fn turn_number(&self) -> u64 {
        self.turn_number
    }

    fn set_turn_number(&mut self, turn: u64) {
        self.turn_number = turn;
    }

    fn check_profile(&self, spec: &NativeAcpRunSpec) -> Result<(), String> {
        NativeAcpConnection::check_profile(self, spec)
    }

    fn record_raw(&self, direction: &str, message: &Value) -> Result<(), String> {
        NativeAcpConnection::record_raw(self, direction, message)
    }

    async fn run_turn(
        &mut self,
        spec: &NativeAcpRunSpec,
        _control: Option<&mut crate::managed_run_control::native_session::NativeSessionControl>,
    ) -> Result<NativeAcpPromptOutcome, String> {
        self.run_prompt_turn(spec).await
    }

    async fn next_idle_message(&mut self) -> Result<Value, String> {
        self.read_message().await
    }

    async fn handle_idle_message(
        &mut self,
        message: Value,
        spec: &NativeAcpRunSpec,
    ) -> Result<(), String> {
        if super::protocol::is_session_update(&message) {
            self.map_session_update(&message);
            NativeAcpConnection::check_profile(self, spec)?;
        } else if super::protocol::is_json_rpc_request(&message) {
            self.handle_agent_request(message).await?;
        }
        Ok(())
    }

    async fn cancel_session(&mut self) -> Result<(), String> {
        NativeAcpConnection::cancel_session(self).await
    }

    async fn close_stdin(&mut self) -> Result<(), String> {
        NativeAcpConnection::close_stdin(self).await
    }
}
