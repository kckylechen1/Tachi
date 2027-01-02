use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tokio::io::{BufReader, Lines};

#[cfg(any(unix, windows))]
pub(crate) mod approval;
mod codex_app_server;
mod connection;
mod permission;
mod protocol;
mod runner;
mod session;
mod spec;
mod supervised;
#[cfg(test)]
mod tests;

pub(super) use runner::run_managed_native_acp;
#[cfg(test)]
pub(super) use runner::run_native_acp_dispatch;
pub(super) use runner::{publish_native_acp_artifacts, run_native_acp_dispatch_with_liveness};
pub(crate) use runner::{run_remote_native_review, RemoteNativeReviewOutcome};
pub(super) use spec::{build_native_acp_run_spec, is_native_acp_transport};

const ACP_STREAM_FILE: &str = "acp.stream.ndjson";
const ACP_SESSION_SCHEMA: &str = "tachi.acp_session.v1";
const ACP_PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Clone)]
pub(super) struct NativeAcpRunSpec {
    pub managed: bool,
    pub sandbox_cwd: Option<PathBuf>,
    pub sandbox_options: tachi_dispatch::NativeSandboxOptions,
    #[cfg(any(unix, windows))]
    pub approval: Option<std::sync::Arc<approval::NativeAcpApprovalContext>>,
    pub mcp_servers: Vec<Value>,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub cwd_authority: Option<memcore::anchored_fs::AnchoredDirectory>,
    pub prompt: String,
    pub mode: NativeAcpRunMode,
    pub permission_label: String,
    pub session: Option<NativeAcpSession>,
    pub session_record_path: Option<PathBuf>,
    pub session_distill_path: Option<PathBuf>,
    pub metadata: Value,
    pub env: HashMap<String, String>,
    pub env_remove: HashSet<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum NativeAcpRunMode {
    OneShot,
    Session,
}

#[derive(Debug, Clone)]
pub(super) struct NativeAcpSession {
    pub name: String,
    pub source: &'static str,
}

#[derive(Debug, Clone)]
pub(in crate::dispatch_ops) struct NativeAcpPromptOutcome {
    output: String,
    session_id: String,
    agent_session_id: Option<String>,
    raw_messages: Vec<Value>,
    mapped_events: usize,
    prompt_result: Value,
    used_existing_session: bool,
    observed_model: Option<String>,
    staged_events: Vec<NativeAcpStagedEvent>,
}

#[derive(Debug, Clone)]
pub(in crate::dispatch_ops) struct NativeAcpStagedEvent {
    pub target: NativeAcpEventTarget,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::dispatch_ops) enum NativeAcpEventTarget {
    Progress,
    Trajectory,
    /// Server-authored permission metadata that is safe to publish only after
    /// Required postflight releases the carrier's atomic artifact set.
    PostflightReceipt,
}

#[derive(Debug, Clone)]
pub(in crate::dispatch_ops) struct NativeAcpDeferredArtifacts {
    pub spec: NativeAcpRunSpec,
    pub outcome: NativeAcpPromptOutcome,
    pub process_exit_code: Option<i32>,
}

type AdapterInput = Box<dyn tokio::io::AsyncWrite + Send + Sync + Unpin>;
type AdapterOutput = Box<dyn tokio::io::AsyncRead + Send + Sync + Unpin>;

struct NativeAcpConnection {
    #[cfg(any(unix, windows))]
    approval: Option<std::sync::Arc<approval::NativeAcpApprovalContext>>,
    #[cfg(any(unix, windows))]
    run_dir: PathBuf,
    workspace_cwd: PathBuf,
    stdin: Option<AdapterInput>,
    stdout_lines: Lines<BufReader<AdapterOutput>>,
    raw_messages: Vec<Value>,
    final_text_parts: Vec<String>,
    mapped_events: usize,
    staged_events: Vec<NativeAcpStagedEvent>,
    observed_model: Option<String>,
    available_models: Option<Vec<String>>,
    request_index: u64,
    turn_number: u64,
    session_id: Option<String>,
    agent_session_id: Option<String>,
    config_options: Value,
    events_path: Option<PathBuf>,
    permission_label: String,
    admitted_mcp_servers: Vec<String>,
    startup_diagnostics_open: bool,
    defer_worker_text: bool,
    dispatch_id: String,
    agent: String,
    trajectory_path: PathBuf,
}
