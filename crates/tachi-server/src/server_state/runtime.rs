use crate::enrichment::EnrichmentItem;
use crate::foundry_runtime_ops::{FoundryMaintenanceItem, FoundryWorkerStats};
use memory_server_runtime::AgentProfile;
use std::sync::Arc;
use tachi_hub::ToolProfile;
use tokio::sync::mpsc;

#[derive(Clone)]
pub(crate) struct AgentRuntime {
    pub(crate) agent_profile: Option<AgentProfile>,
    pub(crate) tool_profile: Option<ToolProfile>,
    pub(crate) session_client: Option<String>,
    pub(crate) http_workspace: Option<crate::session_identity::HttpWorkspaceInputs>,
    /// MCP clientInfo display label only; never session identity or admission.
    pub(crate) presence_client_label: Option<String>,
    /// Advisory session key, independent of admission and rate-limit buckets.
    pub(crate) presence_session_id: String,
    pub(crate) presence_report_error: Option<String>,
    pub(crate) presence_report: Option<crate::staffing_ops::presence::ReportedWork>,
    pub(crate) session_project: Option<String>,
    pub(crate) work_claim_connection: Option<WorkClaimConnection>,
    /// Fresh per-daemon capability for admitting explicit owner operations
    /// over the internal CLI HTTP hop. Session clones
    /// retain it, but caller-supplied MCP metadata can never set it.
    pub(crate) daemon_proxy_token: Option<String>,
    /// Public loopback MCP endpoint published only after the daemon listener
    /// binds. Unlike the private proxy capability, this may enter client files.
    pub(crate) published_daemon_mcp_url: Option<String>,
    /// Dedicated loopback MCP endpoint bound exclusively for dispatched worker
    /// subprocesses. Requests arriving on this listener are unconditionally
    /// confined to non-owner worker profiles and saturated dispatch depth.
    pub(crate) published_worker_mcp_url: Option<String>,
    /// Bound port of the daemon's main owner/leader HTTP listener, used to
    /// deny worker loopback connections to the main port on macOS.
    pub(crate) daemon_main_mcp_port: Option<u16>,
    /// #1251: the raw dispatch recursion-depth marker for THIS session, as it
    /// arrived over the wire (`HEADER_DISPATCH_DEPTH` in the daemon path, or
    /// the process's own `ENV_DISPATCH_DEPTH` in the CLI in-process path).
    /// Stored raw (not pre-parsed) so the single resolve/saturate decision
    /// lives at the gate in `session_identity::resolve_dispatch_depth`; `None`
    /// means "no marker seen" ≡ depth 0 (a leader session).
    pub(crate) session_dispatch_depth: Option<String>,
    /// #1255: opaque rate-limit identity for this MCP session. Shared
    /// `RateLimiter` state keys burst/RPM windows by this id; stamped fresh on
    /// each `clone_for_mcp_session` so sessions do not inherit each other's
    /// burst counters. Not a client-facing session token.
    pub(crate) rate_limit_session_id: String,
    /// Set on the transient CLI server: that process is the caller, so the
    /// unbound-write guard of the MCP path does not apply and the
    /// process-wide project DB is its own write target.
    pub(crate) in_process_caller: bool,
    // #1099: `handoff_memos` (in-memory duplicate of the persisted
    // `handoff:<id>` store rows, LRU-capped, populated only by the retired
    // `handoff_leave`/`handoff_check` handlers) removed — it was the
    // "second memo lifecycle" the #1099 acceptance criteria call out;
    // nothing wrote or read it once those handlers went away.
}

impl std::fmt::Debug for AgentRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRuntime")
            .field("agent_profile", &self.agent_profile)
            .field("tool_profile", &self.tool_profile)
            .field("session_client", &self.session_client)
            .field("presence_client_label", &self.presence_client_label)
            .field("presence_session_id", &self.presence_session_id)
            .field("presence_report_error", &self.presence_report_error)
            .field("presence_report", &self.presence_report)
            .field("session_project", &self.session_project)
            .field("work_claim_connection", &self.work_claim_connection)
            .field(
                "daemon_proxy_token",
                &self
                    .daemon_proxy_token
                    .as_ref()
                    .map(|_| crate::utils::Redacted),
            )
            .field("published_daemon_mcp_url", &self.published_daemon_mcp_url)
            .field("published_worker_mcp_url", &self.published_worker_mcp_url)
            .field("daemon_main_mcp_port", &self.daemon_main_mcp_port)
            .field("session_dispatch_depth", &self.session_dispatch_depth)
            .field("rate_limit_session_id", &self.rate_limit_session_id)
            .finish()
    }
}

impl AgentRuntime {
    pub(crate) fn presence_client(&self) -> Option<&str> {
        self.session_client
            .as_deref()
            .or(self.presence_client_label.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkClaimConnection {
    pub(crate) agent_identity_id: Option<String>,
    pub(crate) connection_id: String,
    pub(crate) admission: String,
    pub(crate) verified: Option<VerifiedAdmissionContext>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedAdmissionContext {
    pub(crate) admission_id: String,
    pub(crate) agent_identity_id: String,
    pub(crate) connection_id: String,
    pub(crate) issuer_id: String,
    pub(crate) verification_method: String,
    pub(crate) verification_version: String,
    pub(crate) trust_domain: String,
    pub(crate) verification_scope: String,
}

/// Bounded channel capacity for enrichment batcher
pub(super) const ENRICH_CHANNEL_CAPACITY: usize = 512;
/// Bounded channel capacity for foundry maintenance worker
pub(super) const FOUNDRY_CHANNEL_CAPACITY: usize = 256;

#[derive(Clone)]
pub(crate) struct EnrichmentRuntime {
    pub(crate) enrich_tx: mpsc::Sender<EnrichmentItem>,
    /// Process-lifetime identity used to deduplicate dispatch of durable
    /// admitted-ingest intents while making a restart eligible to re-dispatch.
    pub(crate) durable_dispatch_runtime_id: Arc<str>,
    #[cfg(test)]
    pub(crate) retained_enrich_rx: Arc<std::sync::Mutex<Option<mpsc::Receiver<EnrichmentItem>>>>,
}

#[derive(Clone)]
pub(crate) struct FoundryRuntime {
    pub(crate) foundry_tx: mpsc::Sender<FoundryMaintenanceItem>,
    pub(crate) foundry_stats: Arc<FoundryWorkerStats>,
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    // Session runtime is printed with `{:?}` on tracing paths; the proxy
    // capability inside it admits owner operations on the local daemon.
    #[test]
    fn agent_runtime_debug_never_shows_the_proxy_token() {
        let runtime = AgentRuntime {
            agent_profile: None,
            tool_profile: None,
            session_client: Some("claude-code".to_string()),
            http_workspace: None,
            presence_client_label: None,
            presence_session_id: "session-1".to_string(),
            presence_report_error: None,
            presence_report: None,
            session_project: Some("tachi".to_string()),
            work_claim_connection: None,
            daemon_proxy_token: Some("owner-proxy-capability".to_string()),
            published_daemon_mcp_url: Some("http://127.0.0.1:6919/mcp".to_string()),
            published_worker_mcp_url: Some("http://127.0.0.1:6920/mcp".to_string()),
            daemon_main_mcp_port: Some(6919),
            session_dispatch_depth: None,
            rate_limit_session_id: "rate-1".to_string(),
            in_process_caller: false,
        };
        let rendered = format!("{runtime:?}");
        assert!(!rendered.contains("owner-proxy-capability"), "{rendered}");
        assert!(
            rendered.contains("daemon_proxy_token: Some([REDACTED])"),
            "{rendered}"
        );
        assert!(rendered.contains("claude-code"), "{rendered}");
    }
}
