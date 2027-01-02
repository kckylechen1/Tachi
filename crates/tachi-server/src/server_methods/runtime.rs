use crate::server_state::MemoryServer;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use tachi_hub::ToolProfile;

/// RAII guard that removes a managed native worker's root PID from the
/// daemon-wide active-worker registry when the worker process finishes.
pub(crate) struct ManagedWorkerPidGuard {
    pids: Arc<StdMutex<std::collections::HashSet<u32>>>,
    pid: u32,
}

impl Drop for ManagedWorkerPidGuard {
    fn drop(&mut self) {
        self.pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.pid);
    }
}

impl MemoryServer {
    /// Scope host-provided workspace context to this call. Keep the admitted
    /// connection runtime shared so Presence updates survive subsequent calls.
    pub(crate) fn clone_for_workspace_call(
        &self,
        meta: &rmcp::model::RequestMetaObject,
    ) -> Result<Option<Self>, rmcp::ErrorData> {
        let invalid = |message| rmcp::ErrorData::invalid_params(message, None);
        use crate::session_identity::{aliased_meta_identity_string, zcode_workspace_path};
        let project =
            aliased_meta_identity_string(meta, "tachiProject", "tachi.project").map_err(invalid)?;
        let root = aliased_meta_identity_string(meta, "tachiWorkspaceRoot", "tachi.workspaceRoot")
            .map_err(invalid)?;
        let zcode = zcode_workspace_path(meta).map_err(invalid)?;
        if project.is_none() && root.is_none() && zcode.is_none() {
            return Ok(None);
        }
        // An explicit project name has the same precedence as at initialize.
        let roots: Vec<_> = root
            .filter(|_| project.is_none())
            .into_iter()
            .chain(zcode)
            .collect();
        let bound = self.session_project();
        let project = self
            .resolve_workspace_binding(bound.as_deref(), project.as_deref(), &roots)
            .map_err(invalid)?;
        let mut request_server = self.clone();
        request_server.request_project = project;
        Ok(Some(request_server))
    }

    /// A fixed project may be confirmed, never switched or used to create a
    /// conflicting library. Only an unbound, unique workspace can register.
    pub(crate) fn resolve_workspace_binding(
        &self,
        bound: Option<&str>,
        requested: Option<&str>,
        roots: &[String],
    ) -> Result<Option<String>, String> {
        let mut selected = bound.map(str::to_owned);
        if let Some(requested) = requested {
            let (project, _) = self.resolve_server_named_project_binding(requested)?;
            if let Some(bound) = selected.as_deref() {
                self.require_same_workspace_library(bound, &project)?;
            } else {
                selected = Some(project);
            }
        }
        if let Some(project) = selected.as_deref() {
            for root in roots {
                let candidate = self.resolve_existing_workspace_project(root)?;
                self.require_same_workspace_library(project, &candidate)?;
            }
            Ok(selected)
        } else {
            self.resolve_or_register_workspaces(roots)
        }
    }

    fn require_same_workspace_library(&self, bound: &str, candidate: &str) -> Result<(), String> {
        if self.resolve_server_named_project_db_identity(bound)?
            != self.resolve_server_named_project_db_identity(candidate)?
        {
            return Err("Workspace context conflicts with the connection's project binding; reconnect with the correct workspace".into());
        }
        Ok(())
    }

    /// Roots is an optional compatibility input. Fetch it for each unbound
    /// project call so workspace changes never mutate a shared connection.
    #[allow(deprecated)]
    pub(crate) async fn clone_for_roots_call(
        &self,
        request: &rmcp::model::CallToolRequestParams,
        context: &rmcp::service::RequestContext<rmcp::service::RoleServer>,
        mode: crate::mcp_peer::McpPeerMode,
    ) -> Result<
        std::ops::ControlFlow<rmcp::model::InputRequiredResult, Option<Self>>,
        rmcp::ErrorData,
    > {
        use rmcp::model::{InputRequest, InputRequiredResult, ListRootsResult};
        use std::ops::ControlFlow;
        const INPUT_ID: &str = "tachi-workspace-roots";
        let empty = serde_json::Map::new();
        let args = request.arguments.as_ref().unwrap_or(&empty);
        if self.session_project().is_some()
            || !(crate::session_identity::project_defaults_to_bound_project(&request.name, args)
                || request.name == "tachi_staff")
            || crate::session_identity::requested_global_scope(&request.name, args)?
            || (args
                .get("project")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|project| !project.trim().is_empty())
                && crate::session_identity::unbound_explicit_project_read_allowed(
                    &request.name,
                    args,
                ))
            || !context
                .client_capabilities()
                .is_some_and(|caps| caps.roots.is_some())
        {
            return Ok(ControlFlow::Continue(None));
        }
        let invalid = |message| rmcp::ErrorData::invalid_params(message, None);
        let roots = match mode {
            crate::mcp_peer::McpPeerMode::Modern20260728 => {
                match request
                    .input_responses
                    .as_ref()
                    .and_then(|inputs| inputs.get(INPUT_ID))
                {
                    Some(value) => serde_json::from_value::<ListRootsResult>(value.clone())
                        .map_err(|_| invalid("Invalid workspace roots response".into()))?,
                    None if request.input_responses.is_some() => {
                        return Err(invalid(
                            "Workspace roots response is missing; provide the current workspace"
                                .into(),
                        ));
                    }
                    None => {
                        return Ok(ControlFlow::Break(
                            InputRequiredResult::from_input_requests(
                                std::collections::BTreeMap::from([(
                                    INPUT_ID.to_string(),
                                    InputRequest::ListRoots(Default::default()),
                                )]),
                            ),
                        ))
                    }
                }
            }
            crate::mcp_peer::McpPeerMode::Legacy => tokio::select! {
                _ = context.ct.cancelled() => return Err(invalid("Workspace discovery was cancelled".into())),
                result = tokio::time::timeout(std::time::Duration::from_secs(2), context.peer.list_roots()) => {
                    result.map_err(|_| invalid("Workspace discovery timed out; configure X-Tachi-Workspace-Root or tachiWorkspaceRoot".into()))?
                        .map_err(|_| invalid("Client could not provide workspace roots; configure X-Tachi-Workspace-Root or tachiWorkspaceRoot".into()))?
                }
            },
        };
        if roots.roots.is_empty() || roots.roots.len() > 64 {
            return Err(invalid("Workspace discovery requires 1–64 roots; provide the current workspace, or explicitly select storage_scope=global".into()));
        }
        let paths = roots
            .roots
            .into_iter()
            .map(|root| {
                let uri = url::Url::parse(&root.uri).map_err(|_| {
                    invalid("Workspace roots must be local file:// directory URIs".into())
                })?;
                if uri.scheme() != "file"
                    || uri.host_str().is_some_and(|host| host != "localhost")
                    || uri.query().is_some()
                    || uri.fragment().is_some()
                    || !uri.username().is_empty()
                    || uri.password().is_some()
                {
                    return Err(invalid(
                        "Workspace roots must be local file:// directory URIs".into(),
                    ));
                }
                uri.to_file_path()
                    .ok()
                    .and_then(|path| path.to_str().map(str::to_owned))
                    .ok_or_else(|| {
                        invalid("Workspace root must be an absolute local directory".into())
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let project = self
            .resolve_or_register_workspaces(&paths)
            .map_err(invalid)?;
        let mut request_server = self.clone();
        request_server.request_project = project;
        Ok(ControlFlow::Continue(Some(request_server)))
    }

    pub(crate) fn has_admitted_agent_identity(&self) -> bool {
        self.work_claim_connection()
            .is_some_and(|(identity, _, admission)| {
                identity.is_some() && matches!(admission.as_str(), "self_asserted" | "verified")
            })
    }

    fn with_request_project(&self, project: String) -> Self {
        let mut request_server = self.clone();
        request_server.request_project = Some(project);
        request_server.request_project_from_arguments = true;
        request_server
    }

    fn strip_glob_to_path_prefix(raw: &str) -> &str {
        let prefix = match raw.find(['*', '?', '[']) {
            Some(idx) => &raw[..idx],
            None => raw,
        };
        let trimmed = prefix.trim_end_matches('/');
        if trimmed.is_empty() && prefix.starts_with('/') {
            "/"
        } else {
            trimmed
        }
    }

    fn resolve_call_workspace_path(
        &self,
        raw_path: &str,
        allow_git_auto_register: bool,
        allow_planned_child: bool,
    ) -> Result<String, String> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err("workspace path cannot be empty".into());
        }
        let candidate = std::path::Path::new(trimmed);
        if !candidate.is_absolute() {
            return Err(format!(
                "workspace path '{trimmed}' must be an absolute path on the daemon host"
            ));
        }
        let dir = match std::fs::metadata(candidate) {
            Ok(metadata) if metadata.is_dir() => candidate.to_path_buf(),
            Ok(metadata) if metadata.is_file() => candidate
                .parent()
                .ok_or_else(|| format!("workspace file '{trimmed}' has no parent directory"))?
                .to_path_buf(),
            Ok(_) => {
                return Err(format!(
                    "workspace path '{trimmed}' must be a local directory or regular file"
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && allow_planned_child => {
                let parent = candidate.parent().ok_or_else(|| {
                    format!("workspace path '{trimmed}' does not exist on the daemon host")
                })?;
                match std::fs::metadata(parent) {
                    Ok(meta) if meta.is_dir() => parent.to_path_buf(),
                    _ => {
                        return Err(format!(
                            "workspace path '{trimmed}' does not exist on the daemon host"
                        ))
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "workspace path '{trimmed}' does not exist on the daemon host"
                ))
            }
            Err(error) => {
                return Err(format!(
                    "cannot inspect workspace path '{trimmed}': {error}"
                ))
            }
        };
        let canonical_dir = std::fs::canonicalize(&dir)
            .map_err(|error| format!("cannot canonicalize workspace path '{trimmed}': {error}"))?;
        let dir_str = canonical_dir
            .to_str()
            .ok_or_else(|| format!("workspace path '{trimmed}' is not valid UTF-8"))?;
        match self.resolve_existing_workspace_project(dir_str) {
            Ok(project) => Ok(project),
            Err(_)
                if allow_git_auto_register
                    && crate::utils::find_git_root_from(&canonical_dir).is_some() =>
            {
                self.resolve_or_register_workspace_root(dir_str)
            }
            Err(error) => {
                if crate::utils::find_git_root_from(&canonical_dir).is_none() {
                    Err(format!(
                        "workspace path '{trimmed}' is not inside a Git repository or an already-registered Tachi workspace; pass a repository path or initialize the directory explicitly"
                    ))
                } else {
                    Err(error)
                }
            }
        }
    }

    fn infer_unambiguous_workspace_from_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        allow_planned_child: bool,
    ) -> Result<Option<String>, String> {
        let mut resolved = std::collections::BTreeMap::new();
        for raw in paths {
            let candidate = Self::strip_glob_to_path_prefix(raw.trim());
            if candidate.is_empty() || !std::path::Path::new(candidate).is_absolute() {
                continue;
            }
            let Ok(project) =
                self.resolve_call_workspace_path(candidate, true, allow_planned_child)
            else {
                continue;
            };
            let db_identity = self.resolve_server_named_project_db_identity(&project)?;
            resolved.entry(db_identity).or_insert(project);
        }
        if resolved.len() > 1 {
            return Err(
                "Tool arguments reference multiple distinct workspaces; pass an explicit `project` workspace path or name"
                    .into(),
            );
        }
        Ok(resolved.into_values().next())
    }

    /// Dynamically scope a single tool call to its target workspace/project
    /// library when the HTTP connection has an admitted local agent identity
    /// (`self_asserted` or `verified`) and no static session project binding.
    /// Never mutates `agent_runtime.session_project` on the shared connection.
    pub(crate) fn clone_for_admitted_call_target(
        &self,
        tool_name: &str,
        arguments: &mut Option<rmcp::model::JsonObject>,
    ) -> Result<Option<Self>, rmcp::ErrorData> {
        if self.session_project().is_some() {
            return Ok(None);
        }
        let Some(args) = arguments.as_mut() else {
            return Ok(None);
        };
        // Handoffs require a transport or roots binding. An object, explicit
        // project or file hint must never mint that binding.
        if tool_name == "tachi_memory"
            && args
                .get("action")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|action| action.eq_ignore_ascii_case("briefing"))
            && args
                .get("metadata")
                .and_then(|m| m.get("handoff"))
                .is_some()
        {
            return Ok(None);
        }
        let invalid = |message| rmcp::ErrorData::invalid_params(message, None);
        if !self.has_admitted_agent_identity() {
            // Unbound recall may name an existing library by directory. Keep
            // the explicit selector and never confer a request binding.
            if tool_name != "tachi_memory"
                || self.has_project_db()
                || !matches!(
                    args.get("action").and_then(serde_json::Value::as_str),
                    Some("search" | "ask" | "briefing")
                )
            {
                return Ok(None);
            }
            if let Some(path) = args
                .get("project")
                .and_then(serde_json::Value::as_str)
                .filter(|path| std::path::Path::new(path).is_absolute())
            {
                let project = self
                    .resolve_existing_workspace_project(path)
                    .map_err(invalid)?;
                args.insert("project".into(), serde_json::Value::String(project));
            }
            return Ok(None);
        }
        let global_scope = crate::session_identity::requested_global_scope(tool_name, args)?;

        if tool_name == "tachi_staff" {
            let Some(action) = args.get("action").and_then(serde_json::Value::as_str) else {
                return Ok(None);
            };
            let action_trimmed = action.trim();
            if action_trimmed.eq_ignore_ascii_case("start")
                || action_trimmed.eq_ignore_ascii_case("roster")
            {
                if let Some(explicit_val) = args.get("project").filter(|v| !v.is_null()).cloned() {
                    let Some(raw_project) = explicit_val.as_str() else {
                        return Ok(None);
                    };
                    let trimmed = raw_project.trim();
                    if trimmed.is_empty() {
                        return Err(invalid("project name cannot be empty".into()));
                    }
                    let canonical = if std::path::Path::new(trimmed).is_absolute() {
                        self.resolve_call_workspace_path(trimmed, true, false)
                            .map_err(invalid)?
                    } else {
                        match self.resolve_server_named_project_binding(trimmed) {
                            Ok((project, _)) => project,
                            Err(_) if action_trimmed.eq_ignore_ascii_case("roster") => {
                                return Ok(None)
                            }
                            Err(err) => return Err(invalid(err)),
                        }
                    };
                    args.insert("project".to_string(), serde_json::json!(canonical.clone()));
                    return Ok(Some(self.with_request_project(canonical)));
                }
                if action_trimmed.eq_ignore_ascii_case("start") {
                    let scope_paths: Vec<&str> = args
                        .get("declared_file_scope")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                        .collect();
                    if let Some(project) = self
                        .infer_unambiguous_workspace_from_paths(scope_paths, true)
                        .map_err(invalid)?
                    {
                        return Ok(Some(self.with_request_project(project)));
                    }
                }
                return Ok(None);
            }
            if matches!(
                action_trimmed.to_ascii_lowercase().as_str(),
                "cancel" | "continue" | "finish" | "result" | "status"
            ) && args.get("project").filter(|v| !v.is_null()).is_none()
            {
                if let Some(dispatch_id) = args
                    .get("dispatch_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    if let Some(project) =
                        crate::mcp_tasks::owned_project_for_dispatch(self, dispatch_id)
                    {
                        return Ok(Some(self.with_request_project(project)));
                    }
                }
            }
            return Ok(None);
        }

        if !crate::session_identity::project_defaults_to_bound_project(tool_name, args) {
            return Ok(None);
        }

        if let Some(explicit_val) = args.get("project").filter(|v| !v.is_null()).cloned() {
            let Some(raw_project) = explicit_val.as_str() else {
                return Ok(None);
            };
            let trimmed = raw_project.trim();
            if trimmed.is_empty() {
                if crate::session_identity::unbound_explicit_project_read_allowed(tool_name, args) {
                    return Ok(None);
                }
                return Err(invalid("project name cannot be empty".into()));
            }
            let canonical = if std::path::Path::new(trimmed).is_absolute() {
                self.resolve_call_workspace_path(trimmed, true, false)
                    .map_err(invalid)?
            } else {
                match self.resolve_server_named_project_binding(trimmed) {
                    Ok((project, _)) => project,
                    Err(_)
                        if crate::session_identity::unbound_explicit_project_read_allowed(
                            tool_name, args,
                        ) =>
                    {
                        return Ok(None)
                    }
                    Err(err) => return Err(invalid(err)),
                }
            };
            args.insert("project".to_string(), serde_json::json!(canonical.clone()));
            return Ok(Some(self.with_request_project(canonical)));
        }

        if global_scope {
            return Ok(None);
        }

        let read_only =
            crate::session_identity::unbound_explicit_project_read_allowed(tool_name, args);
        let inferred = match tool_name {
            "tachi_task" | "tachi_verify" => {
                let paths: Vec<&str> = ["cwd", "worktree_path", "worktree"]
                    .into_iter()
                    .filter_map(|key| args.get(key).and_then(serde_json::Value::as_str))
                    .collect();
                self.infer_unambiguous_workspace_from_paths(paths, false)
            }
            "tachi_memory" | "tachi_save" | "tachi_search" => {
                // `files` / `references` are path arrays in tachi-params while
                // `file_context` is a single path string, so fold it in separately.
                let mut paths: Vec<&str> = ["files", "references"]
                    .into_iter()
                    .filter_map(|key| args.get(key).and_then(serde_json::Value::as_array))
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                    .collect();
                paths.extend(args.get("file_context").and_then(serde_json::Value::as_str));
                self.infer_unambiguous_workspace_from_paths(paths, true)
            }
            _ => Ok(None),
        };

        match inferred {
            Ok(Some(project)) => Ok(Some(self.with_request_project(project))),
            Ok(None) => Ok(None),
            Err(_) if read_only => Ok(None),
            Err(err) => Err(invalid(err)),
        }
    }

    pub(crate) fn clone_for_mcp_session(&self) -> Self {
        let mut clone = self.clone();
        clone.request_project = None;
        clone.request_project_from_arguments = false;
        clone.http_peer_addr = None;
        #[cfg(any(target_os = "linux", test))]
        {
            clone.http_peer_attribution = None;
        }
        let mut runtime = self.agent_runtime_read().clone();
        // #1255: each MCP session gets its own opaque rate-limit identity so
        // burst/RPM windows keyed by session_id do not bleed across clones
        // that still share the process-global RateLimiter.
        runtime.rate_limit_session_id = uuid::Uuid::new_v4().to_string();
        runtime.presence_session_id = uuid::Uuid::new_v4().to_string();
        runtime.http_workspace = None;
        runtime.presence_client_label = None;
        runtime.presence_report = None;
        runtime.presence_report_error = None;
        clone.agent_runtime = Arc::new(StdRwLock::new(runtime));
        clone
    }

    /// #1255: opaque rate-limit session id stamped on this server/clone.
    pub(crate) fn rate_limit_session_id(&self) -> String {
        self.agent_runtime_read().rate_limit_session_id.clone()
    }

    /// Audit C1: re-key this clone's rate-limit bucket to a stable key (a
    /// validated `X-Tachi-Rate-Limit-Session` header or a modern request's
    /// resolved identity). Only changes which burst/RPM window is used; it
    /// carries no identity or authority.
    pub(crate) fn set_rate_limit_session_id(&self, session_id: String) {
        self.agent_runtime_write().rate_limit_session_id = session_id;
    }

    pub(crate) fn set_tool_profile(&self, profile: Option<ToolProfile>) {
        self.agent_runtime_write().tool_profile = profile;
    }

    pub(crate) fn active_tool_profile(&self) -> Option<ToolProfile> {
        self.agent_runtime_read().tool_profile
    }

    pub(crate) fn set_daemon_proxy_token(&self, token: String) {
        self.agent_runtime_write().daemon_proxy_token = Some(token);
    }

    pub(crate) fn set_published_daemon_mcp_url(&self, url: String) {
        self.agent_runtime_write().published_daemon_mcp_url = Some(url);
    }

    pub(crate) fn published_daemon_mcp_url(&self) -> Option<String> {
        self.agent_runtime_read().published_daemon_mcp_url.clone()
    }

    pub(crate) fn set_published_worker_mcp_url(&self, url: String) {
        self.agent_runtime_write().published_worker_mcp_url = Some(url);
    }

    pub(crate) fn published_worker_mcp_url(&self) -> Option<String> {
        self.agent_runtime_read().published_worker_mcp_url.clone()
    }

    pub(crate) fn set_daemon_main_mcp_port(&self, port: u16) {
        self.agent_runtime_write().daemon_main_mcp_port = Some(port);
    }

    pub(crate) fn daemon_main_mcp_port(&self) -> Option<u16> {
        self.agent_runtime_read().daemon_main_mcp_port
    }

    #[cfg(not(any(target_os = "linux", test)))]
    pub(crate) fn with_http_peer_addr(&self, addr: std::net::SocketAddr) -> Self {
        let mut clone = self.clone();
        clone.http_peer_addr = Some(addr);
        clone
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn with_http_peer_context(
        &self,
        addr: std::net::SocketAddr,
        attribution: Option<crate::server_handler::LinuxPeerAttribution>,
    ) -> Self {
        let mut clone = self.clone();
        clone.http_peer_addr = Some(addr);
        clone.http_peer_attribution = attribution;
        clone
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn http_peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.http_peer_addr
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn http_peer_attribution(
        &self,
    ) -> Option<crate::server_handler::LinuxPeerAttribution> {
        self.http_peer_attribution
    }

    /// On Linux, synchronously attribute a loopback TCP client socket against
    /// active managed Staff workers via `/proc/net/tcp{,6}` and `/proc/<pid>/fd`.
    #[cfg(target_os = "linux")]
    pub(crate) fn classify_linux_loopback_peer(
        &self,
        peer_addr: std::net::SocketAddr,
    ) -> Option<crate::server_handler::LinuxPeerAttribution> {
        let worker_pids = self.active_managed_worker_pids_snapshot();
        if worker_pids.is_empty() {
            return None;
        }
        Some(
            crate::server_handler::classify_linux_loopback_peer_for_workers(
                peer_addr,
                &worker_pids,
            ),
        )
    }

    pub(crate) fn register_managed_worker_pid(&self, pid: u32) -> ManagedWorkerPidGuard {
        self.active_managed_worker_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pid);
        ManagedWorkerPidGuard {
            pids: Arc::clone(&self.active_managed_worker_pids),
            pid,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn active_managed_worker_pids_snapshot(&self) -> Vec<u32> {
        self.active_managed_worker_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// Project a public client descriptor from the caller's admitted session.
    /// Profile/identity headers are assertions, never privileged authorization.
    /// An unbound session stays unbound; daemon cwd is not caller context.
    pub(crate) fn http_mcp_entry(
        &self,
        profile: &str,
        client: &str,
        agent_identity: Option<&str>,
        dispatch_depth: u32,
    ) -> Result<serde_json::Value, String> {
        let url = self.published_daemon_mcp_url().ok_or_else(|| {
            "HTTP MCP injection requires a running Tachi daemon; start a supervised `tachi --daemon --port <fixed-port> serve` before dispatch/attachment".to_string()
        })?;
        self.http_mcp_entry_for_url(&url, profile, client, agent_identity, dispatch_depth)
    }

    /// Project a worker MCP descriptor pointing at the dedicated worker-only
    /// loopback listener when available (falling back to the main loopback URL
    /// only in headless unit tests that do not bind a second listener).
    pub(crate) fn worker_http_mcp_entry(
        &self,
        profile: &str,
        client: &str,
        agent_identity: Option<&str>,
        dispatch_depth: u32,
    ) -> Result<serde_json::Value, String> {
        let url = self
            .published_worker_mcp_url()
            .or_else(|| self.published_daemon_mcp_url())
            .ok_or_else(|| {
                "HTTP MCP injection requires a running Tachi daemon; start a supervised `tachi --daemon --port <fixed-port> serve` before dispatch/attachment".to_string()
            })?;
        self.http_mcp_entry_for_url(&url, profile, client, agent_identity, dispatch_depth)
    }

    fn http_mcp_entry_for_url(
        &self,
        url: &str,
        profile: &str,
        client: &str,
        agent_identity: Option<&str>,
        dispatch_depth: u32,
    ) -> Result<serde_json::Value, String> {
        use crate::session_identity::*;
        crate::server_handler::parse_http_tool_profile(profile)
            .map_err(|error| format!("{error}; use supported owner CLI commands for management; HTTP client metadata cannot grant owner authority"))?;
        let parsed = url::Url::parse(url).map_err(|_| "invalid published daemon MCP URL")?;
        if parsed.scheme() != "http"
            || !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            || parsed.port_or_known_default() == Some(0)
            || parsed.path() != "/mcp"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("published daemon MCP URL must be a loopback HTTP /mcp endpoint".into());
        }
        let mut headers = serde_json::Map::new();
        for (name, value) in [
            (HEADER_PROFILE, profile.to_string()),
            (HEADER_CLIENT, client.to_string()),
            (HEADER_DISPATCH_DEPTH, dispatch_depth.to_string()),
        ] {
            headers.insert(name.into(), value.into());
        }
        if let Some(project) = self.session_project() {
            headers.insert(HEADER_PROJECT.into(), project.into());
        }
        if let Some(identity) = agent_identity {
            let identity = agent_identity_from_env_value(Some(identity))
                .ok_or_else(|| "agent identity must not be empty".to_string())?;
            headers.insert(HEADER_AGENT_IDENTITY.into(), identity.into());
        }
        // A stable seat bucket also covers modern clients without a principal.
        // It carries no identity/authority and does not replace admission.
        use sha2::{Digest, Sha256};
        headers.insert(
            HEADER_RATE_LIMIT_SESSION.into(),
            format!("{:x}", Sha256::digest(client.as_bytes())).into(),
        );
        Ok(serde_json::json!({"type":"http", "url":url, "headers":headers}))
    }

    pub(crate) fn admits_internal_proxy_token(&self, claimed: Option<&str>) -> bool {
        let runtime = self.agent_runtime_read();
        let (Some(expected), Some(claimed)) = (runtime.daemon_proxy_token.as_deref(), claimed)
        else {
            return false;
        };
        if expected.len() != claimed.len() {
            return false;
        }
        expected
            .as_bytes()
            .iter()
            .zip(claimed.as_bytes())
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
    }

    pub(crate) fn set_session_identity(
        &self,
        client: Option<String>,
        project: Option<String>,
        profile: Option<ToolProfile>,
    ) {
        let mut runtime = self.agent_runtime_write();
        runtime.session_client = client;
        runtime.session_project = project;
        if let Some(profile) = profile {
            runtime.tool_profile = Some(profile);
        }
    }

    pub(crate) fn session_project(&self) -> Option<String> {
        self.request_project
            .clone()
            .or_else(|| self.agent_runtime_read().session_project.clone())
    }

    /// Whether this caller's next save lands in a project store when it names
    /// neither a project nor files: the session or its request metadata binds
    /// one, or the caller is the process that holds it. A target taken from
    /// this call's arguments ends with the call.
    pub(crate) fn implicit_project_save_is_bound(&self) -> bool {
        (self.session_project().is_some() && !self.request_project_from_arguments)
            || (self.has_project_db() && self.in_process_caller())
    }

    /// #1251: stamp this session's raw dispatch recursion-depth marker. Kept a
    /// separate setter from `set_session_identity` (rather than a 4th param)
    /// so the many existing `set_session_identity` call sites are untouched;
    /// only the two callers that actually know the depth — the daemon's
    /// `apply_http_session_identity` (from the wire header) and the CLI
    /// in-process server build (from the process's own env) — set it.
    pub(crate) fn set_session_dispatch_depth(&self, depth: Option<String>) {
        self.agent_runtime_write().session_dispatch_depth = depth;
    }

    /// See `AgentRuntime::in_process_caller`: set once by the transient CLI
    /// server build.
    pub(crate) fn set_in_process_caller(&self) {
        self.agent_runtime_write().in_process_caller = true;
    }

    pub(crate) fn in_process_caller(&self) -> bool {
        self.agent_runtime_read().in_process_caller
    }

    /// #1251: the raw dispatch recursion-depth marker for this session, fed to
    /// `session_identity::resolve_dispatch_depth` at the gate and when stamping
    /// a child's depth in `dispatch_ops::mcp_config`.
    pub(crate) fn session_dispatch_depth(&self) -> Option<String> {
        self.agent_runtime_read().session_dispatch_depth.clone()
    }

    pub(crate) fn session_client(&self) -> Option<String> {
        self.agent_runtime_read().session_client.clone()
    }

    /// Observe the caller and stamp the last MCP activity; called centrally from
    /// `ServerHandler::call_tool` on every tool invocation (including calls a
    /// stdio child forwards to this daemon).
    pub(crate) fn touch_activity(&self) {
        crate::staffing_ops::presence::observe_client(self);
        self.last_activity_ms.store(
            jiff::Timestamp::now().as_nanosecond().div_euclid(1_000_000) as i64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Shared handle to the last-activity clock, for the serve-loop idle reaper.
    pub(crate) fn activity_clock(&self) -> Arc<std::sync::atomic::AtomicI64> {
        Arc::clone(&self.last_activity_ms)
    }
}

#[cfg(test)]
mod http_projection_tests {
    use crate::session_identity::*;

    #[test]
    fn public_mcp_projection_keeps_scope_and_seat_without_private_authority() {
        let server = crate::tests::make_server();
        server.set_published_daemon_mcp_url("http://127.0.0.1:6919/mcp".into());
        server.set_daemon_proxy_token("private-proxy-capability".into());
        server.set_session_identity(
            Some("parent-seat".into()),
            Some("bound-project".into()),
            None,
        );
        server.set_work_claim_connection(
            Some("parent-principal".into()),
            "parent-connection".into(),
            "self_asserted".into(),
        );
        let entry = server
            .http_mcp_entry("delegate", "child-seat", None, 2)
            .unwrap();
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["headers"][HEADER_PROJECT], "bound-project");
        assert_eq!(entry["headers"][HEADER_CLIENT], "child-seat");
        assert_eq!(entry["headers"][HEADER_PROFILE], "delegate");
        assert_eq!(entry["headers"][HEADER_DISPATCH_DEPTH], "2");
        assert!(entry["headers"].get(HEADER_AGENT_IDENTITY).is_none());
        assert!(entry["headers"].get(HEADER_INTERNAL_PROXY_TOKEN).is_none());
        assert!(entry["headers"].get(HEADER_OWNER_TOOL).is_none());
        assert!(!entry.to_string().contains("parent-principal"));
        assert!(!entry.to_string().contains("private-proxy-capability"));
        assert!(valid_rate_limit_session_key(
            entry["headers"][HEADER_RATE_LIMIT_SESSION]
                .as_str()
                .unwrap()
        ));
        assert_ne!(
            entry["headers"][HEADER_RATE_LIMIT_SESSION],
            server
                .http_mcp_entry("delegate", "other-child", None, 2)
                .unwrap()["headers"][HEADER_RATE_LIMIT_SESSION]
        );
        let clone = server.clone_for_mcp_session();
        assert_eq!(
            clone.published_daemon_mcp_url(),
            server.published_daemon_mcp_url()
        );
    }

    #[test]
    fn public_mcp_projection_refuses_missing_endpoint_and_privileged_profiles() {
        let server = crate::tests::make_server();
        assert!(server
            .http_mcp_entry("delegate", "child", None, 1)
            .unwrap_err()
            .contains("running Tachi daemon"));
        server.set_published_daemon_mcp_url("http://127.0.0.1:6919/mcp".into());
        for profile in ["ops", "admin", "observe+operate", "invented"] {
            assert!(
                server.http_mcp_entry(profile, "child", None, 1).is_err(),
                "{profile}"
            );
        }
        let entry = server
            .http_mcp_entry("delegate", "child", Some("admitted-child"), 1)
            .unwrap();
        assert_eq!(entry["headers"][HEADER_AGENT_IDENTITY], "admitted-child");
        assert!(
            entry["headers"].get(HEADER_PROJECT).is_none(),
            "unbound caller must remain unbound"
        );
        assert!(server
            .http_mcp_entry("delegate", "child", Some("bad\nidentity"), 1)
            .is_err());
    }
}
