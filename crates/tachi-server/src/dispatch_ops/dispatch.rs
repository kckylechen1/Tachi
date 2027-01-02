use super::acp_native::{build_native_acp_run_spec, is_native_acp_transport};
use super::acpx::is_acpx_transport;
use super::dispatch_v2::{append_trajectory_event, write_status_json};
use super::kanban_helpers::{close_kanban_row_on_early_exit, init_kanban_task};
use super::launcher::{
    build_claude_command, build_codex_command, build_grok_command, build_kimi_command,
    build_opencode_command,
};
use super::mcp_config::generate_mcp_config;
use super::prompt::{assemble_resolved_prompt_with_trace, resolve_assignment_skills};
use crate::agent_registry::{
    dispatch_agent_help_list, mcp_inject_supported, normalize_dispatch_agent_name,
    resolve_dispatch_agent,
};
use crate::dispatch_profile::{
    resolve_and_apply_dispatch_profile_for_server,
    resolve_and_apply_staff_assignment_profile_for_server, ResolvedDispatchProfile,
};
use crate::tool_params::TachiDispatchParams;
use crate::vault_ops::read_unlocked_vault_secret;
use crate::MemoryServer;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tachi_credential_profile::{
    cleanup_ephemeral_credential_materializations_for_run, credential_materialize_report_json,
    default_credentials_dir, find_credential_profile, plan_credential_materialization_with_run_dir,
    profile_secret_names, CredentialApplyOptions, CredentialMaterializeReport,
};
use tachi_params::StaffAssignmentRequest;

const DISPATCH_DEDUPE_STALE_LOCK_SECS: i64 = 300;

/// Single-sourced from `tachi_dispatch::transport_kind` (#894 S2d) so the
/// transport alias lists used by the authority compiler and by the launch path
/// cannot drift.
fn is_opencode_serve_transport(transport: &str) -> bool {
    tachi_dispatch::transport_kind(transport) == tachi_dispatch::TransportKind::HarnessServe
}

fn infer_harness_server_url(
    harness_server_url: &Option<String>,
    command: &[String],
    harness_transport: &str,
) -> Option<String> {
    harness_server_url.clone().or_else(|| {
        if !is_opencode_serve_transport(harness_transport) {
            return None;
        }
        command
            .windows(2)
            .find(|pair| pair.first().is_some_and(|arg| arg == "--attach"))
            .and_then(|pair| pair.get(1))
            .cloned()
    })
}

fn opencode_serve_preflight_error(status: &Value, server_url: Option<&str>) -> String {
    let location = server_url.unwrap_or("missing harness_server_url");
    let server_auth = status
        .pointer("/layers/server_auth")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let password_configured = status
        .get("server_password_configured")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let doc_error = status.get("doc_error").and_then(Value::as_str);
    let reason = if !password_configured
        && server_auth == "failed"
        && doc_error.is_some_and(|err| err.contains("HTTP 401"))
    {
        "daemon env lacks OPENCODE_SERVER_PASSWORD (probe got HTTP 401 on /doc)".to_string()
    } else if let Some(doc_error) = doc_error {
        doc_error.to_string()
    } else if let Some(readiness) = status.get("readiness").and_then(Value::as_str) {
        format!("readiness={readiness}")
    } else if status.is_null() {
        "harness_server_url is required for opencode_serve readiness checks".to_string()
    } else {
        "attach_ready=false".to_string()
    };

    format!(
        "opencode_serve attach not ready for {location}: {reason}. Set OPENCODE_SERVER_PASSWORD and restart the Tachi daemon, or pass OPENCODE_SERVER_PASSWORD via a credential profile for this dispatch."
    )
}

fn opencode_sop_label(agent_norm: &str, request: &StaffAssignmentRequest) -> Option<String> {
    if agent_norm != "opencode" {
        return None;
    }
    let route = crate::copilot_ops::build_task_brief_routing(&request.task);
    let selected = route
        .selected_sops
        .iter()
        .filter_map(|sop| sop.get("id").and_then(Value::as_str))
        .take(3)
        .collect::<Vec<_>>();
    if selected.is_empty() {
        Some(route.intent.to_string())
    } else {
        Some(format!("{}:{}", route.intent, selected.join(",")))
    }
}

pub(crate) struct DispatchResult {
    pub output: String,
    pub exit_code: Option<i32>,
    /// A concrete model only when the native ACP carrier explicitly reported
    /// it through its typed runtime config options. CLI subprocesses have no
    /// corresponding acknowledgement channel and leave this absent.
    pub observed_model: Option<String>,
    /// True only when a managed persistent session server completed its
    /// negotiated protocol turns cleanly and was subsequently terminated by
    /// the runner's own teardown signal (`SIGTERM`/`SIGKILL`) with confirmed
    /// group reap, keeping `exit_code` as truthful `None` rather than forging `0`.
    pub runner_terminated_session: bool,
}

/// Runner output carries only terminal liveness evidence. Numeric worker IDs
/// never cross this handoff because a PID may be reused after the runner reaps
/// its group leader.
pub(crate) struct DispatchRunOutcome {
    pub result: Result<DispatchResult, String>,
    pub liveness: crate::exec_env_postflight::RunnerLivenessEvidence,
    pub deferred_native_acp: Option<crate::dispatch_ops::acp_native::NativeAcpDeferredArtifacts>,
    pub credential_cleanup_error: Option<String>,
}

impl DispatchRunOutcome {
    pub(crate) fn success(
        result: DispatchResult,
        liveness: crate::exec_env_postflight::RunnerLivenessEvidence,
    ) -> Self {
        Self {
            result: Ok(result),
            liveness,
            deferred_native_acp: None,
            credential_cleanup_error: None,
        }
    }

    pub(crate) fn failure(
        error: impl Into<String>,
        liveness: crate::exec_env_postflight::RunnerLivenessEvidence,
    ) -> Self {
        Self {
            result: Err(error.into()),
            liveness,
            deferred_native_acp: None,
            credential_cleanup_error: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManagedControlOrigin {
    DirectHandle,
    StaffFacade,
}

type ManagedControlRegistration = (
    tokio::sync::mpsc::Receiver<crate::managed_run_control::ManagedCancelCommand>,
    crate::managed_run_control::ManagedRunGuard,
);

fn managed_custom_control_required(
    origin: ManagedControlOrigin,
    managed_custom_eligible: bool,
) -> bool {
    managed_custom_eligible && origin == ManagedControlOrigin::StaffFacade
}

/// The only dispatch production doorway that may create managed cancellation
/// control. Eligibility is prepared by the concrete backend; the Staff facade
/// is the only caller that owns the resulting child lifecycle.
fn register_managed_custom_control(
    server: &MemoryServer,
    dispatch_id: &str,
    origin: ManagedControlOrigin,
    managed_custom_eligible: bool,
) -> Result<Option<ManagedControlRegistration>, String> {
    if !managed_custom_control_required(origin, managed_custom_eligible) {
        return Ok(None);
    }
    server.managed_run_controls.register(dispatch_id).map(Some)
}

#[cfg(all(test, unix))]
mod kernel_fixture;
#[cfg(all(test, unix))]
pub(crate) use kernel_fixture::launch_staff_kernel_fixture;

mod artifacts;
mod authority;
mod backend;
mod backend_failure;
mod credential_apply;
mod credentials;
mod dedupe;
mod execution;
#[cfg(test)]
pub(crate) use self::managed_materialization_barrier::install_managed_credential_materialization_barrier;
#[cfg(test)]
pub(crate) use execution::background_dispatch_cleanup_complete;
#[cfg(test)]
pub(crate) use execution::install_background_dispatch_abort_capture;
#[cfg(test)]
pub(crate) use execution::install_managed_credential_cleanup_failure;
#[cfg(test)]
pub(crate) use execution::install_managed_timeout_override;
mod flow_setup;
mod harness_preflight;
mod recovery;
mod response_helpers;
mod staff_retention;
mod start;
mod workspace_setup;

#[cfg(test)]
mod managed_materialization_barrier {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Mutex, OnceLock};

    struct Barrier {
        entered: mpsc::SyncSender<PathBuf>,
        release: mpsc::Receiver<()>,
    }

    pub(crate) struct Guard(PathBuf);

    static BARRIERS: OnceLock<Mutex<HashMap<PathBuf, Barrier>>> = OnceLock::new();

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(barriers) = BARRIERS.get() {
                barriers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&self.0);
            }
        }
    }

    pub(crate) fn install_managed_credential_materialization_barrier(
        run_root: &Path,
    ) -> (Guard, mpsc::Receiver<PathBuf>, mpsc::SyncSender<()>) {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let key = run_root.to_path_buf();
        let previous = BARRIERS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                key.clone(),
                Barrier {
                    entered: entered_tx,
                    release: release_rx,
                },
            );
        assert!(
            previous.is_none(),
            "materialization barrier already installed for run root"
        );
        (Guard(key), entered_rx, release_tx)
    }

    pub(crate) fn pause_after_managed_credential_materialization(workspace_dir: &Path) {
        let Some(run_root) = workspace_dir.parent() else {
            return;
        };
        let barrier = BARRIERS.get().and_then(|barriers| {
            barriers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(run_root)
        });
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(workspace_dir.to_path_buf());
            let _ = barrier.release.recv();
        }
    }
}

#[cfg(test)]
static MANAGED_RESULT_PERSIST_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<(PathBuf, PathBuf)>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) struct ManagedResultPersistFailureGuard {
    key: (PathBuf, PathBuf),
}

#[cfg(test)]
impl Drop for ManagedResultPersistFailureGuard {
    fn drop(&mut self) {
        if let Some(failures) = MANAGED_RESULT_PERSIST_FAILURES.get() {
            failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.key);
        }
    }
}

#[cfg(test)]
pub(crate) fn install_managed_result_persist_failure(
    home: &Path,
    run_root: &Path,
) -> ManagedResultPersistFailureGuard {
    let key = (home.to_path_buf(), run_root.to_path_buf());
    assert!(MANAGED_RESULT_PERSIST_FAILURES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key.clone()));
    ManagedResultPersistFailureGuard { key }
}

#[cfg(test)]
fn managed_result_persist_failure_injected() -> bool {
    let Some(home) = std::env::var_os("TACHI_HOME") else {
        return false;
    };
    let Some(run_root) = std::env::var_os("TACHI_RUN_ROOT") else {
        return false;
    };
    let key = (PathBuf::from(home), PathBuf::from(run_root));
    let Some(failures) = MANAGED_RESULT_PERSIST_FAILURES.get() else {
        return false;
    };
    failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key)
}

pub(super) fn persist_dispatch_result_artifact(
    path: &Path,
    body: &[u8],
    managed_ephemeral_credential_cleanup: bool,
) -> Result<(), String> {
    #[cfg(not(test))]
    let _ = managed_ephemeral_credential_cleanup;
    #[cfg(test)]
    if managed_ephemeral_credential_cleanup && managed_result_persist_failure_injected() {
        return Err("injected managed result persistence failure".to_string());
    }
    crate::utils::write_owner_only_file_atomic(path, body)
        .map_err(|error| format!("persist dispatch result {}: {error}", path.display()))
}

#[cfg(test)]
mod tests;

use self::artifacts::{write_dispatch_artifacts, DispatchArtifactInputs, DispatchArtifacts};
#[cfg(test)]
use self::authority::{compile_dispatch_contract, mint_execution_grant};
use self::authority::{
    compile_dispatch_contract_from_mechanics, contract_receipt, mint_execution_grant_from_mechanics,
};
use self::backend::{
    finalize_dispatch_backend, prepare_dispatch_backend, DispatchBackendContext,
    PreparedDispatchBackend,
};
use self::backend_failure::*;
use self::credential_apply::{
    apply_materialized_credentials, enforce_exec_env_cargo_target, inject_legacy_vault_env,
    CredentialApplyInputs, CredentialApplyOutcome,
};
use self::credentials::*;
use self::dedupe::*;
use self::execution::{
    spawn_background_dispatch, BackgroundDispatchContext, DispatchExecution,
    ManagedEphemeralCredentialCleanupObligation, PendingAutoStaffExecEnv,
};
use self::flow_setup::{init_kanban_and_flow, FlowSetupInputs};
use self::harness_preflight::{run_harness_preflight, HarnessPreflightInputs};
use self::response_helpers::*;
use self::start::assert_nested_mcp_profile_mechanics;
use self::start::*;
use self::workspace_setup::prepare_workspace_and_mcp;

#[cfg(any(test, feature = "vault-test-api"))]
pub(crate) use self::credentials::apply_unlocked_vault_env;
pub(crate) use self::dedupe::dispatch_runs_root;
pub(crate) use self::dedupe::new_dispatch_id;
pub(crate) use self::dedupe::{load_dispatch_identity_receipt_checked, DispatchReceiptLoad};
pub(crate) use self::recovery::recover_orphaned_dispatch_runs;
pub(crate) use self::staff_retention::{
    release_retained_staff_worktrees, release_retained_staff_worktrees_for_server,
    RELEASE_REASON as STAFF_RELEASE_REASON,
};

// ─── Main dispatch handler ───────────────────────────────────────────────────

/// Compute the effective harness transport from `params` alone — pure,
/// side-effect-free string/vec inspection. Hoisted to run immediately after
/// `resolve_dispatch_start` (before any stage/preflight/spawn work) so the
/// entry-point sandbox validation below knows which transport a request will
/// actually reach.
fn effective_harness_transport(
    harness_transport: Option<&str>,
    command: &[String],
    agent_norm: &str,
) -> String {
    harness_transport.map(str::to_string).unwrap_or_else(|| {
        if agent_norm == "custom"
            && command.first().is_some_and(|cmd| cmd == "opencode")
            && command.iter().any(|arg| arg == "--attach")
        {
            "opencode_serve".to_string()
        } else {
            "cli".to_string()
        }
    })
}

/// Resolve the workspace that a required postflight gate must inspect from
/// the already-admitted environment binding. A missing default cwd is not a
/// reason to omit the gate: it means there is no real lease workspace to
/// inspect, so the dispatch must fail closed before a worker is spawned.
fn required_postflight_workspace(
    env_resolution: &crate::exec_env_ops::EnvResolution,
) -> Result<PathBuf, String> {
    match env_resolution {
        crate::exec_env_ops::EnvResolution::Managed { cwd, env_id } => {
            if env_id.trim().is_empty() {
                return Err(
                    "required postflight gate resolved an empty managed env_id; refusing to spawn"
                        .to_string(),
                );
            }
            let path = PathBuf::from(cwd);
            if path.as_os_str().is_empty() {
                return Err(
                    "required postflight gate resolved an empty lease workspace; refusing to spawn"
                        .to_string(),
                );
            }
            Ok(path)
        }
        crate::exec_env_ops::EnvResolution::Unmanaged { .. } => Err(
            "required postflight gate requires a managed env_id and lease workspace; an unmanaged cwd cannot be fenced; refusing to spawn"
                .to_string(),
        ),
        crate::exec_env_ops::EnvResolution::Default => Err(
            "required postflight gate requires a managed env_id and lease workspace; default env has no lease to fence; refusing to spawn"
                .to_string(),
        ),
    }
}

/// Carrier protocols must resolve their cwd from the descriptor-bound process
/// cwd, not reopen the mutable lease pathname after dispatch admission.
fn carrier_execution_grant(
    grant: &tachi_params::ExecutionGrant,
    descriptor_bound: bool,
) -> tachi_params::ExecutionGrant {
    let mut carrier_grant = grant.clone();
    if descriptor_bound {
        carrier_grant.allowed_cwd = Some(PathBuf::from("."));
    }
    carrier_grant
}

/// Mints the adapter-only subprocess contract after the server has
/// admitted the resolved assignment and execution grant. Bootstrap mechanics
/// may reach this owner, but the backend receives only the resulting spec.
fn mint_subprocess_launch_spec(
    assignment: &tachi_params::ResolvedStaffAssignment,
    grant: &tachi_params::ExecutionGrant,
    command: &[String],
    prompt: &str,
    harness_transport: &str,
    harness_server_url: &Option<String>,
) -> Result<tachi_params::LaunchSpec, String> {
    let builder = match assignment.selected_backend.as_str() {
        "custom" => tachi_dispatch::build_custom_launch,
        "dsh" => tachi_dispatch::build_dsh_launch,
        _ => {
            return Err(
                "backend does not support a server-minted subprocess LaunchSpec".to_string(),
            )
        }
    };
    let launch = builder(
        &tachi_dispatch::DispatchLaunchParams {
            cwd: grant
                .allowed_cwd
                .as_ref()
                .map(|cwd| cwd.to_string_lossy().into_owned()),
            model: assignment.selected_model.clone(),
            permission_profile: grant.permission_profile.clone(),
            allowed_tools: grant.allowed_tools.clone(),
            max_turns: grant.max_turns,
            sandbox: grant.sandbox.clone(),
            command: command.to_vec(),
        },
        prompt,
    )?;
    let mut spec = launch.into_launch_spec(
        assignment.selected_backend.clone(),
        prompt,
        grant.timeout_secs,
        HashMap::new(),
    );
    spec.harness_transport = Some(harness_transport.to_string());
    spec.harness_server_url = harness_server_url.clone();
    Ok(spec)
}

fn validate_subprocess_launch_spec_timeout(
    spec: &tachi_params::LaunchSpec,
    canonical_timeout_secs: u64,
) -> Result<(), String> {
    if spec.timeout_secs != canonical_timeout_secs {
        return Err(
            "server-minted subprocess LaunchSpec timeout diverged from the canonical execution grant"
                .to_string(),
        );
    }
    Ok(())
}

/// Everything the post-guard spawn/response-building code (steps 8-9) needs,
/// carried out of the guarded `async` block in one bundle.
struct ReadyDispatch {
    credential_handoff: Option<super::credential_handoff::CredentialHandoff>,
    execution: DispatchExecution,
    managed_custom_eligible: bool,
    execution_backend_name: Option<&'static str>,
    execution_backend_metadata: Option<Value>,
    acpx_enabled: bool,
    native_acp_enabled: bool,
    credentials: CredentialApplyOutcome,
    plan_duration_ms: Option<u64>,
    plan_generated_at: Option<String>,
    flow_dispatch_slot: Option<dedupe::DispatchDedupeReservation>,
    /// Refs/digests of the authority surfaces minted inside the post-init
    /// block, carried out for the durable managed-run identity record.
    managed_authority_refs: Option<crate::managed_run_epoch::ManagedAuthorityRefs>,
}

pub(crate) async fn handle_tachi_dispatch(
    server: &MemoryServer,
    mut params: TachiDispatchParams,
) -> Result<String, String> {
    crate::task_lifecycle::ownership::producer_preflight(server, params.flow_id.as_deref())?;
    enforce_dispatch_depth(server)?;
    let (_, execution_level) = crate::host_profile::authorize_dispatch(params.execution_level)?;
    let start =
        resolve_dispatch_start(server, &mut params, jiff::Timestamp::now(), execution_level)?;
    launch_canonical_dispatch(server, start, ManagedControlOrigin::DirectHandle).await
}

fn enforce_dispatch_depth(server: &MemoryServer) -> Result<(), String> {
    if server
        .work_claim_connection()
        .and_then(|(identity, _, _)| identity)
        .is_some_and(|identity| identity.starts_with("staff:"))
    {
        return Err("managed Staff workers cannot self-dispatch".into());
    }

    #[cfg(target_os = "linux")]
    if let Some(peer_addr) = server.http_peer_addr() {
        let attribution = server
            .http_peer_attribution()
            .or_else(|| server.classify_linux_loopback_peer(peer_addr));
        if matches!(
            attribution,
            Some(
                crate::server_handler::LinuxPeerAttribution::WorkerTree
                    | crate::server_handler::LinuxPeerAttribution::Unattributable
            )
        ) {
            return Err(
                "managed Staff workers cannot self-dispatch via the daemon main listener".into(),
            );
        }
    }

    // #1251: fail-closed recursive-dispatch depth gate — BEFORE any run
    // directory, workspace, prompt, credential, or child process. The depth is
    // read from the SESSION identity (populated from the per-call
    // HEADER_DISPATCH_DEPTH rail in the daemon-proxy topology, or from this
    // process's own ENV_DISPATCH_DEPTH in the CLI in-process path), NEVER from
    // the daemon's process env — which is always the leader's depth 0 and would
    // make this gate security theater. Absent marker = depth 0 (leader); a
    // malformed value saturates to the limit and fails closed here.
    //
    // v1 residual (owner-accepted, see `session_identity::enforce_dispatch_depth`
    // for the full writeup): this is a CALLER-ASSERTED gate. It stops
    // ACCIDENTAL unbounded recursion through the normal MCP-dispatch path; a
    // DELIBERATE worker can still bypass it (raw `tachi task` CLI outside the
    // env-stamped path, or a forged `X-Tachi-Dispatch-Depth` header) because
    // nothing here binds the depth claim to an authenticated capability —
    // same trust class as the existing `TACHI_AGENT_SEAT` self-report. A
    // server-side capability-token binding is tracked as a follow-up, not
    // this gate.
    let dispatch_depth = crate::session_identity::resolve_dispatch_depth(
        server.session_dispatch_depth().as_deref(),
        crate::session_identity::MAX_DISPATCH_DEPTH,
    );
    crate::session_identity::enforce_dispatch_depth(
        dispatch_depth,
        crate::session_identity::MAX_DISPATCH_DEPTH,
    )?;

    Ok(())
}

#[cfg(test)]
mod linux_peer_guard_tests {
    use crate::server_handler::{
        collect_descendant_pids, evaluate_peer_attribution, format_proc_net_local_addr,
        parse_proc_net_tcp_inodes, parse_proc_stat_ppid, LinuxPeerAttribution,
    };

    #[test]
    fn proc_net_tcp_parser_extracts_matching_loopback_inode() {
        let addr: std::net::SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let (is_v6, expected) = format_proc_net_local_addr(addr);
        assert!(!is_v6);
        let table = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {expected} 0100007F:1B07 01 00000000:00000000 00:00000000 00000000  1000        0 987654 1 0\n\
               1: 0100007F:1B07 {expected} 01 00000000:00000000 00:00000000 00000000  1000        0 111111 1 0\n"
        );
        assert_eq!(parse_proc_net_tcp_inodes(&table, &expected), vec![987654]);
    }

    #[test]
    fn proc_stat_and_descendant_bfs_handle_parentheses_in_comm() {
        assert_eq!(
            parse_proc_stat_ppid("42 (weird (proc) name) S 10 10 10 0 -1"),
            Some(10)
        );
        let edges = [(101, 100), (102, 101), (200, 1)];
        let tree = collect_descendant_pids(&[100], &edges);
        assert!(tree.contains(&100));
        assert!(tree.contains(&101));
        assert!(tree.contains(&102));
        assert!(!tree.contains(&200));

        // Fail-closed attribution: closed/unattributable sockets and worker
        // descendants are never classified as ConfirmedNonWorker.
        assert_eq!(
            evaluate_peer_attribution(&[], &[100], &edges),
            LinuxPeerAttribution::Unattributable
        );
        assert_eq!(
            evaluate_peer_attribution(&[102], &[100], &edges),
            LinuxPeerAttribution::WorkerTree
        );
        assert_eq!(
            evaluate_peer_attribution(&[200, 101], &[100], &edges),
            LinuxPeerAttribution::WorkerTree
        );
        assert_eq!(
            evaluate_peer_attribution(&[200], &[100], &edges),
            LinuxPeerAttribution::ConfirmedNonWorker
        );
    }

    #[test]
    fn managed_worker_pid_guard_registers_and_removes_on_drop_and_peer_addr_is_call_scoped() {
        let (server, _home) = crate::tests::make_server_with_temp_home();
        assert!(server.active_managed_worker_pids_snapshot().is_empty());
        {
            let _guard = server.register_managed_worker_pid(4242);
            assert_eq!(server.active_managed_worker_pids_snapshot(), vec![4242]);
        }
        assert!(server.active_managed_worker_pids_snapshot().is_empty());

        let addr: std::net::SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let scoped = server.with_http_peer_context(addr, Some(LinuxPeerAttribution::WorkerTree));
        assert_eq!(scoped.http_peer_addr(), Some(addr));
        assert_eq!(
            scoped.http_peer_attribution(),
            Some(LinuxPeerAttribution::WorkerTree)
        );
        assert_eq!(server.http_peer_addr(), None);
        assert_eq!(server.http_peer_attribution(), None);
    }
}

fn validate_native_scope(start: &DispatchStart) -> Result<(), String> {
    if start
        .resolved_assignment
        .selected_profile
        .as_deref()
        .and_then(tachi_dispatch::native_session_profile)
        .is_some_and(|profile| profile.writable)
        && start
            .request
            .declared_file_scope
            .as_ref()
            .is_some_and(|scope| !scope.is_empty())
    {
        return Err("supervised native write profiles enforce a whole managed worktree; declared-file postflight requires a terminal process and is not admitted for persistent supervision".into());
    }

    Ok(())
}

async fn launch_canonical_dispatch(
    server: &MemoryServer,
    start: DispatchStart,
    managed_control_origin: ManagedControlOrigin,
) -> Result<String, String> {
    let (host_profile, _) =
        crate::host_profile::authorize_dispatch(start.resolved_assignment.execution_level)?;
    validate_native_scope(&start)?;

    let DispatchStart {
        dispatch_id,
        #[cfg(any(unix, windows))]
        submission,
        request,
        requested_skills,
        context_query,
        tool_profile,
        command,
        harness_transport: requested_harness_transport,
        harness_server_url: requested_harness_server_url,
        raw_cwd,
        raw_credential_profiles,
        agent_norm,
        resolved_profile,
        resolved_assignment,
        resolved_recommendation: _,
        profile_payload,
        workspace_dir,
        inject_card,
        verbose,
        mut mechanics,
        auto_staff_exec_env,
    } = start;

    // 0a. Resolve the execution-environment binding through the fail-safe gate
    // (#894 S1) before ANY workspace/preflight/spawn work. env_id → cwd from the
    // managed lease; a bare cwd is rejected unless explicitly opted-in as
    // unmanaged. The resolved cwd replaces params.cwd for all downstream use
    // (status ledger, completion predicate, launcher), and the resolution is
    // stamped into status.json so the ledger records managed/unmanaged/default.
    let env_resolution = server.resolve_dispatch_env_binding(
        mechanics.env_id.as_deref(),
        raw_cwd.as_deref(),
        mechanics.unmanaged_cwd,
    )?;
    let managed_worktree_authority = server.open_dispatch_worktree_authority(&env_resolution)?;
    let status_cwd = env_resolution
        .cwd()
        .map(|cwd| cwd.to_string())
        .or_else(|| raw_cwd.clone());
    if let Some(resolved_cwd) = env_resolution.cwd() {
        mechanics.cwd = Some(resolved_cwd.to_string());
    }
    let env_stamp = env_resolution.stamp();

    // 0b. Compile the effective-authority contract before ANY stage/preflight/
    // spawn work (#894 S2d). This is the single choke-point every dispatch
    // caller (`tachi_staff(start)`, task lifecycle callers, poke probes)
    // funnels through, so it runs before step 1 (workspace creation), before
    // prompt assembly, credential materialization, and any builder's preflight
    // (acpx's `node --version` probe, etc.).
    //
    // It subsumes the #894 S0 `validate_dispatch_sandbox_at_entry` gate: an
    // unhonorable sandbox request still fails closed with the same receipt, but
    // now an *omitted* sandbox is resolved from the effective profile instead
    // of falling through to codex's `workspace-write` default, a read-only
    // level nothing can enforce is refused here, and write-intent skills are
    // dropped from a read-only mount. The per-builder `reject_unsupported_sandbox`
    // / `validate_codex_sandbox` calls stay as defense-in-depth for any future
    // caller that reaches a builder without passing through this entry point.
    //
    // Historical receipts remain exact-version evidence. The authority wrapper
    // separately probes the installed Codex CLI interface before admission.
    let harness_transport = effective_harness_transport(
        requested_harness_transport.as_deref(),
        &command,
        &agent_norm,
    );
    // Resolve default skills and their stage instruction once. Authority may
    // narrow this list; its mounted output is the sole downstream skill list.
    let (requested_skills, stage_instruction) =
        resolve_assignment_skills(&request, &requested_skills);
    mechanics.skills = requested_skills;
    let backend_version = tachi_dispatch::probe_provider_version(
        &agent_norm,
        tachi_dispatch::transport_kind(&harness_transport),
    );
    let effective_contract = compile_dispatch_contract_from_mechanics(
        &mut mechanics,
        &agent_norm,
        &harness_transport,
        &resolved_profile,
        tachi_dispatch::PROVIDER_QUALIFICATIONS,
        backend_version.as_deref(),
    )?;
    let authority_receipt = contract_receipt(&effective_contract);
    assert_nested_mcp_profile_mechanics(&mechanics, &resolved_profile)?;
    let execution_grant = mint_execution_grant_from_mechanics(
        &mut mechanics,
        format!("{dispatch_id}:authority"),
        &env_resolution,
    )?;
    // #1001: zero-ceremony presence claim — auto-register/heartbeat only after
    // authority compilation and grant minting have admitted this dispatch. A
    // refusal must leave no active claim for an execution that cannot start.
    // Storage errors remain a no-op and never fail an admitted dispatch.
    crate::claims_ops::auto_register_or_heartbeat_claim(
        server,
        &crate::claims_ops::ClaimHookInput {
            issue_ref: request.issue_ref.clone(),
            flow_id: request.flow_id.clone(),
            dispatch_id: Some(dispatch_id.clone()),
            branch: None,
            declared_file_scope: mechanics.declared_file_scope.clone(),
        },
    );
    let mcp_access = execution_grant.mcp_access.as_ref();
    let inject_tachi = mcp_access
        .and_then(|access| access.inject_tachi_mcp)
        .unwrap_or(false);
    let timeout_secs_for_status = execution_grant.timeout_secs;
    let timeout = Duration::from_secs(timeout_secs_for_status);

    // #1319-E1 defense-in-depth staffing-reason gate. `staffing_reason` is
    // non-optional in the typed ingress contract, so every well-typed caller carries
    // a typed reason. This is a RELEASE-ACTIVE check (not debug_assert, which
    // vanishes in release builds) so the kernel-side backstop claim holds in
    // production: a caller that somehow reached here with an out-of-variant
    // reason (e.g. an `unsafe`/transmute path, or a future struct change that
    // widens the field) fails closed with ZERO run-directory / status.json /
    // trajectory artifacts created. It runs BEFORE step 1 (workspace creation)
    // and BEFORE the receipt-first `write_status_json` seed below. The
    // facade-level gate (`staff_start` + serde rejecting a missing required
    // field) is the primary check; this is the kernel-side backstop, same
    // layering as the #894 authority gate above. (TachiDispatchReason is a
    // closed enum so a well-typed value is always one of these four — this
    // check can only trip a memory-safety violation or an ABI-break, both of
    // which must fail closed rather than stamp a bogus receipt.)
    if !matches!(
        resolved_assignment.staffing_reason,
        tachi_params::TachiDispatchReason::ExplicitUserRequest
            | tachi_params::TachiDispatchReason::DurableCrossSession
            | tachi_params::TachiDispatchReason::CrossDeviceRemote
            | tachi_params::TachiDispatchReason::NativeSubagentUnavailable
    ) {
        return Err(
            "handle_tachi_dispatch: staffing_reason failed the kernel admission check; \
             zero run-directory / status.json / trajectory artifacts were created"
                .to_string(),
        );
    }

    // 1. Create isolated workspace directory + MCP config
    //
    // `agent_seat` is the lane identity written to `TACHI_AGENT_SEAT`, distinct
    // from the shared capability selector. Use the
    // already lane-unique dispatch id so claims and runtime receipts cannot
    // collide merely because two workers share a profile.
    //
    // Collision-window caveat:
    // `new_dispatch_id` mints an 8-hex-char (32-bit) uuid suffix alongside a
    // same-second timestamp and the agent name, so two same-agent dispatches
    // landing in the same second could in theory mint the same `dispatch_id`
    // and therefore the same seat. `dispatch_id` already keys run
    // directories system-wide, so a collision here would break far more
    // than identity-bound delivery — this is a pre-existing property of
    // `new_dispatch_id`, not introduced by this fix, and widening its
    // entropy is a dispatch-system-wide change tracked as a follow-up, not
    // done in this PR.
    #[cfg(any(unix, windows))]
    if let Some(reservation) = &submission {
        reservation.verify_launch(
            server,
            &workspace_dir,
            &dispatch_id,
            request.project.as_deref(),
        )?;
    }
    let agent_seat = Some(dispatch_id.as_str());
    let mcp_config_path = prepare_workspace_and_mcp(
        server,
        &workspace_dir,
        &dispatch_id,
        inject_tachi,
        tool_profile.as_deref(),
        agent_seat,
        request.project.as_deref(),
    )
    .await?;

    #[cfg(any(unix, windows))]
    if let Some(reservation) = submission {
        reservation.verify_launch(
            server,
            &workspace_dir,
            &dispatch_id,
            request.project.as_deref(),
        )?;
    } else {
        crate::mcp_tasks::prepare_run_binding(
            server,
            &workspace_dir,
            &dispatch_id,
            request.project.as_deref(),
        )?;
    }

    // ─── #971 RECEIPT-FIRST ────────────────────────────────────────────────
    #[cfg(any(unix, windows))]
    let _status_hint =
        crate::server_state::task_notifications::NotifyOnDrop::new(server, Some(&dispatch_id));
    // Seed the receipt before prompt assembly or backend preparation so
    // pollers can observe the admitted assignment immediately.
    let harness_server_url =
        infer_harness_server_url(&requested_harness_server_url, &command, &harness_transport);
    let v2 = false;

    write_status_json(
        &workspace_dir,
        &dispatch_id,
        v2,
        None,
        None,
        if v2 { "pending" } else { "n/a" },
        None,
        None,
        None,
        None,
        Some(json!({
            "agent": resolved_assignment.selected_backend.clone(),
            "task": request.task.clone(),
            "state": "TASK_STATE_WORKING",
            "updated_at": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            "run_dir": workspace_dir.to_string_lossy(),
            "result_written": false,
            "harness_transport": harness_transport.clone(),
            "harness_server_url": harness_server_url.clone(),
            "host_adapter": resolved_assignment.host_adapter.clone(),
            "host_profile": host_profile.name(),
            "execution_level": serde_json::to_value(resolved_assignment.execution_level)
                .unwrap_or(Value::Null),
            "feedback_rules": Value::Null,
            "timeout_secs": timeout_secs_for_status,
            // #894 S2d: the authority receipt — compiled workspace authority,
            // who enforces it (a certified provider, nobody, or an operator
            // bypass), and which skills were excluded for asking for more than
            // the contract grants.
            "authority": authority_receipt.clone(),
            // #1319-E1: stamp the typed staffing reason into the canonical
            // receipt so external staffing is auditable — the reason admission
            // happened on (not just that it was non-None).
            "staffing_reason": serde_json::to_value(resolved_assignment.staffing_reason)
                .unwrap_or(Value::Null),
            "identity_receipt": resolved_assignment.identity_receipt.clone(),
            // #878-A: persist the working directory + completion predicate so
            // the complete gate (handler.rs) and the watchdog (execution.rs) can
            // machine-verify self-reported / exit-0 success against a contract.
            "cwd": status_cwd.clone(),
            "completion_predicate":
                serde_json::to_value(&request.completion_predicate).unwrap_or(Value::Null),
            // #774 round 3: stamp the dispatch's named project (if any) into
            // the receipt itself. Daemon-restart orphan recovery
            // (`recover_orphaned_dispatch_runs`) only has this on-disk
            // status.json to read from — it has no live dispatch input
            // — so unless `project` rides along in the receipt, a crash
            // mid-flight silently drops a named-project dispatch's terminal
            // outcome row into the default store instead of the named one,
            // splitting the same first-writer-wins invariant round 2 fixed
            // for the backend/preflight/watchdog/early-exit paths.
            "project": request.project.clone(),
        })),
    );

    // Trajectory file does not exist yet (it is created by
    // `write_dispatch_artifacts` below) — `append_trajectory_event` creates
    // it on first write, and `write_dispatch_artifacts` was adapted to
    // APPEND its `dispatch_started` event instead of truncating, so this
    // "dispatch_received" line is preserved as the first trajectory event.
    let trajectory_path_early = workspace_dir.join("trajectory.jsonl");
    append_trajectory_event(
        &trajectory_path_early,
        json!({
            "event": "dispatch_received",
            "dispatch_id": dispatch_id,
            "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        }),
    );

    // 2. Assemble prompt & write audit files to workspace
    let effective_skills_for_files = effective_contract.mounted_skills.clone();
    let prompt_assembly = assemble_resolved_prompt_with_trace(
        server,
        &request,
        &resolved_assignment,
        &execution_grant,
        &resolved_profile,
        &effective_skills_for_files,
        stage_instruction.as_deref(),
        context_query.as_deref(),
        inject_card,
    )
    .await;
    let base_prompt = prompt_assembly.prompt.clone();

    let DispatchArtifacts {
        plan_path,
        prompt_md_path,
        context_md_path,
        trajectory_path,
        feedback_rules_trace,
    } = write_dispatch_artifacts(DispatchArtifactInputs {
        workspace_dir: &workspace_dir,
        dispatch_id: &dispatch_id,
        request: &request,
        assignment: &resolved_assignment,
        grant: &execution_grant,
        profile: &resolved_profile,
        base_prompt: &base_prompt,
        prompt_assembly: &prompt_assembly,
        effective_skills_for_files: &effective_skills_for_files,
        v2,
    })
    .await?;

    // Enrich status.json now that feedback_rules are known. Same call shape
    // as the original single seed — now the SECOND
    // write, not the first (receipt-first seed above is the first).
    write_status_json(
        &workspace_dir,
        &dispatch_id,
        v2,
        None,
        None,
        if v2 { "pending" } else { "n/a" },
        None,
        None,
        None,
        None,
        Some(json!({
            "agent": resolved_assignment.selected_backend.clone(),
            "task": request.task.clone(),
            "state": "TASK_STATE_WORKING",
            "updated_at": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            "run_dir": workspace_dir.to_string_lossy(),
            "result_written": false,
            "harness_transport": harness_transport.clone(),
            "harness_server_url": harness_server_url.clone(),
            "host_adapter": resolved_assignment.host_adapter.clone(),
            "host_profile": host_profile.name(),
            "execution_level": serde_json::to_value(resolved_assignment.execution_level)
                .unwrap_or(Value::Null),
            "feedback_rules": feedback_rules_trace.clone(),
            "timeout_secs": timeout_secs_for_status,
            // #894 S2d: same authority receipt as the receipt-first seed above
            // (this write's `extra` is a fresh object, not a merge).
            "authority": authority_receipt.clone(),
            // #1319-E1: stamp the typed staffing reason into the canonical
            // receipt so external staffing is auditable — the reason admission
            // happened on (not just that it was non-None).
            "staffing_reason": serde_json::to_value(resolved_assignment.staffing_reason)
                .unwrap_or(Value::Null),
            "identity_receipt": resolved_assignment.identity_receipt.clone(),
            // #878-A: persist the working directory + completion predicate so
            // the complete gate (handler.rs) and the watchdog (execution.rs) can
            // machine-verify self-reported / exit-0 success against a contract.
            "cwd": status_cwd.clone(),
            // #894 S1: record how the working directory was bound so the ledger
            // distinguishes managed (leased) envs from opted-in unmanaged cwds
            // and the daemon default.
            "env": env_stamp,
            "env_id": execution_grant.env_id.clone(),
            "completion_predicate":
                serde_json::to_value(&request.completion_predicate).unwrap_or(Value::Null),
            // #774 round 3: same rationale as the receipt-first seed above —
            // re-stamped here since this write's `extra` is a fresh object,
            // not a merge with the seed's.
            "project": request.project.clone(),
        })),
    );

    // 3. ─── #971 BOARD-FIRST ────────────────────────────────────────────
    // Publish the board row before backend preparation and worker launch.
    // The plan.md artifact records the host-supplied task and execution context.
    init_kanban_and_flow(FlowSetupInputs {
        server,
        dispatch_id: &dispatch_id,
        request: &request,
        assignment: &resolved_assignment,
        grant: &execution_grant,
        resolved_profile: &resolved_profile,
        plan_path: &plan_path,
        workspace_dir: &workspace_dir,
        prompt_md_path: &prompt_md_path,
        context_md_path: &context_md_path,
        trajectory_path: &trajectory_path,
        v2,
    })
    .await?;

    // Every fallible preparation step after board publication shares one
    // early-exit closer, so failed launches cannot leave an orphaned row.
    let post_init: Result<Box<ReadyDispatch>, String> = async {
        let prompt = base_prompt.clone();
        let plan_duration_ms = None;
        let plan_generated_at: Option<String> = None;
        let carrier_execution_grant =
            carrier_execution_grant(&execution_grant, managed_worktree_authority.is_some());
        let subprocess_launch_spec = ["custom", "dsh"]
            .contains(&resolved_assignment.selected_backend.as_str())
            .then(|| {
                mint_subprocess_launch_spec(
                    &resolved_assignment,
                    &carrier_execution_grant,
                    &command,
                    &prompt,
                    &harness_transport,
                    &harness_server_url,
                )
            })
            .transpose()?;
        if let Some(spec) = subprocess_launch_spec.as_ref() {
            validate_subprocess_launch_spec_timeout(spec, timeout_secs_for_status)?;
        }
        let managed_authority_refs = subprocess_launch_spec.as_ref().map(|spec| {
            crate::managed_run_epoch::ManagedAuthorityRefs {
                execution_grant_ref: carrier_execution_grant.grant_id.clone(),
                exec_env_ref: carrier_execution_grant.env_id.clone(),
                launch_spec_digest: serde_json::to_vec(spec)
                    .ok()
                    .map(|bytes| crate::managed_run_epoch::sha256_ref(&bytes)),
            }
        });

        let managed_authority_refs = managed_authority_refs.or_else(|| {
            resolved_assignment
                .selected_profile
                .as_deref()
                .and_then(tachi_dispatch::native_session_profile)
                .map(|_| crate::managed_run_epoch::ManagedAuthorityRefs {
                    execution_grant_ref: execution_grant.grant_id.clone(),
                    exec_env_ref: execution_grant.env_id.clone(),
                    launch_spec_digest: None,
                })
        });
        let backend_grant = if resolved_assignment
            .selected_profile
            .as_deref()
            .and_then(tachi_dispatch::native_session_profile)
            .is_some()
        {
            &execution_grant
        } else {
            &carrier_execution_grant
        };

        // 5. Build execution backend
        let PreparedDispatchBackend {
            mut execution,
            pending_codex_mcp,
            managed_custom_eligible,
            execution_backend_name,
            execution_backend_metadata,
            acpx_enabled,
            native_acp_enabled,
        } = prepare_dispatch_backend(DispatchBackendContext {
            server,
            trajectory_path: &trajectory_path,
            workspace_dir: &workspace_dir,
            dispatch_id: &dispatch_id,
            request: &request,
            assignment: &resolved_assignment,
            grant: backend_grant,
            command: &command,
            prompt: &prompt,
            custom_launch_spec: subprocess_launch_spec.as_ref(),
            mcp_config_path: mcp_config_path.as_ref(),
            v2,
            plan_generated_at: plan_generated_at.as_deref(),
            plan_duration_ms,
            harness_transport: &harness_transport,
            harness_server_url: &harness_server_url,
            timeout_secs_for_status,
        })?;

        // Managed native descriptors carry the exact granted physical cwd;
        // child fchdir and confinement still bind the admitted directory FD.
        if let DispatchExecution::NativeAcp(spec) = &mut execution {
            if spec.managed {
                spec.sandbox_cwd = execution_grant.allowed_cwd.clone();
            }
        }

        // 6. Inject legacy vault env + materialize credentials
        let generation = server.with_global_store_read_identity_checked(|store| {
            store
                .vault_access_state()
                .map(|state| state.generation)
                .map_err(|e| e.to_string())
        });
        let legacy_credentials = inject_legacy_vault_env(
            server,
            execution_grant.allowed_cwd.as_deref(),
            &mut execution,
            &trajectory_path,
            &dispatch_id,
            &resolved_assignment,
        );

        let credentials = apply_materialized_credentials(
            CredentialApplyInputs {
                server,
                request: &request,
                grant: &execution_grant,
                raw_credential_profiles: &raw_credential_profiles,
                assignment: &resolved_assignment,
                workspace_dir: &workspace_dir,
                trajectory_path: &trajectory_path,
                dispatch_id: &dispatch_id,
                v2,
                plan_generated_at: plan_generated_at.as_deref(),
                plan_duration_ms,
                harness_transport: &harness_transport,
                harness_server_url: &harness_server_url,
                execution_backend_name,
                execution_backend_metadata: &execution_backend_metadata,
                acpx_enabled,
                native_acp_enabled,
                timeout_secs_for_status,
            },
            &mut execution,
        )?;

        let credential_handoff = if legacy_credentials || !credentials.reports_json.is_empty() {
            Some(super::credential_handoff::CredentialHandoff {
                server: server.clone(),
                generation: generation?,
            })
        } else {
            None
        };

        enforce_exec_env_cargo_target(server, &execution_grant, &mut execution)?;

        // Inventory must observe the admitted cwd and all per-run env writers.
        // Keep this synchronous so acquired credentials gain no cancellation gap.
        if let Err(error) = crate::executor_offload::block_off_core(|| {
            super::credential_handoff::HANDOFF.sync_scope(credential_handoff.clone(), || {
                finalize_dispatch_backend(
                    &mut execution,
                    pending_codex_mcp.as_deref(),
                    &carrier_execution_grant,
                    managed_worktree_authority.as_ref(),
                )
            })
        }) {
            let error = crate::executor_offload::block_off_core(|| {
                backend_failure::record_execution_backend_finalize_failure(
                    server,
                    ExecutionBackendPrepareFailure {
                        trajectory_path: &trajectory_path,
                        workspace_dir: &workspace_dir,
                        dispatch_id: &dispatch_id,
                        request: &request,
                        assignment: &resolved_assignment,
                        backend: &resolved_assignment.selected_backend,
                        error: &error,
                        v2,
                        plan_generated_at: plan_generated_at.as_deref(),
                        plan_duration_ms,
                        harness_transport: &harness_transport,
                        harness_server_url: &harness_server_url,
                        timeout_secs_for_status,
                    },
                    mcp_config_path.as_deref(),
                )
            });
            return Err(error);
        }

        // 7. Harness preflight (opencode_serve only)
        super::credential_handoff::HANDOFF.sync_scope(credential_handoff.clone(), || {
            run_harness_preflight(HarnessPreflightInputs {
                server,
                harness_transport: &harness_transport,
                harness_server_url: &harness_server_url,
                credential_env: &credentials.env,
                dispatch_id: &dispatch_id,
                assignment: &resolved_assignment,
                task: &request.task,
                trajectory_path: &trajectory_path,
                workspace_dir: &workspace_dir,
                v2,
                plan_generated_at: plan_generated_at.as_deref(),
                plan_duration_ms,
                host_adapter: &resolved_assignment.host_adapter,
                execution_backend_name,
                execution_backend_metadata: &execution_backend_metadata,
                acpx_enabled,
                native_acp_enabled,
                timeout_secs_for_status,
                project: request.project.as_deref(),
            })
        })?;

        let flow_dispatch_slot =
            reserve_dispatch_slot(request.flow_id.as_deref(), &request.task, &dispatch_id)?;

        Ok(Box::new(ReadyDispatch {
            credential_handoff,
            execution,
            managed_custom_eligible,
            execution_backend_name,
            execution_backend_metadata,
            acpx_enabled,
            native_acp_enabled,
            credentials,
            plan_duration_ms,
            plan_generated_at,
            flow_dispatch_slot,
            managed_authority_refs,
        }))
    }
    .await;

    let ReadyDispatch {
        credential_handoff,
        execution,
        managed_custom_eligible,
        execution_backend_name,
        execution_backend_metadata,
        acpx_enabled,
        native_acp_enabled,
        credentials,
        plan_duration_ms,
        plan_generated_at,
        flow_dispatch_slot,
        managed_authority_refs,
    } = match post_init {
        Ok(ready) => *ready,
        Err(mut error) => {
            drop(McpCleanup(
                mcp_config_path.as_deref().map(Path::to_path_buf),
            ));
            crate::executor_offload::block_off_core(|| {
                append_dispatch_credential_cleanup_error(
                    server,
                    &workspace_dir,
                    &dispatch_id,
                    &mut error,
                );
            });
            close_kanban_row_on_early_exit(
                server,
                &dispatch_id,
                "post-init dispatch stage",
                request.project.as_deref(),
            )
            .await;
            return Err(error);
        }
    };

    #[cfg(test)]
    managed_materialization_barrier::pause_after_managed_credential_materialization(&workspace_dir);

    // Register managed-custom control before task scheduling.
    let managed_ephemeral_credential_cleanup =
        managed_custom_control_required(managed_control_origin, managed_custom_eligible)
            .then_some(ManagedEphemeralCredentialCleanupObligation::Required);
    let managed_registration = match register_managed_custom_control(
        server,
        &dispatch_id,
        managed_control_origin,
        managed_custom_eligible,
    ) {
        Ok(registration) => registration,
        Err(error) => {
            let _ = server.with_global_store(|store| {
                cleanup_ephemeral_credential_materializations_for_run(
                    store,
                    &workspace_dir,
                    Some(&dispatch_id),
                    false,
                )
            });
            release_flow_dispatch_slot(flow_dispatch_slot);
            close_kanban_row_on_early_exit(
                server,
                &dispatch_id,
                "managed-custom control registration",
                request.project.as_deref(),
            )
            .await;
            return Err(error);
        }
    };
    let (execution, managed_run_guard) = if let Some((receiver, guard)) = managed_registration {
        // Durable identity refs for the run about to be launched. Refs and
        // one-way digests only; the LaunchSpec/identity-receipt payloads
        // themselves are never persisted into the receipt spine.
        let identity_input = crate::managed_run_epoch::ManagedRunIdentityInput {
            controller_epoch_id: server.controller_epoch.clone(),
            assignment_ref: resolved_assignment.assignment_id.clone(),
            assignment_identity_digest: serde_json::to_vec(&resolved_assignment.identity_receipt)
                .ok()
                .map(|bytes| crate::managed_run_epoch::sha256_ref(&bytes)),
            execution_grant_ref: managed_authority_refs
                .as_ref()
                .map(|refs| refs.execution_grant_ref.clone())
                .unwrap_or_default(),
            exec_env_ref: managed_authority_refs
                .as_ref()
                .and_then(|refs| refs.exec_env_ref.clone()),
            launch_spec_digest: managed_authority_refs
                .as_ref()
                .and_then(|refs| refs.launch_spec_digest.clone()),
            backend_name: execution_backend_name
                .unwrap_or("unknown_backend")
                .to_string(),
            backend_metadata_digest: execution_backend_metadata
                .as_ref()
                .and_then(|metadata| serde_json::to_vec(metadata).ok())
                .map(|bytes| crate::managed_run_epoch::sha256_ref(&bytes)),
        };
        let prepared = (|| -> Result<DispatchExecution, String> {
            crate::managed_run_control::mark_managed_custom_start(
                &workspace_dir,
                &dispatch_id,
                &identity_input,
            )?;
            let execution = match execution {
                DispatchExecution::Subprocess(command) => {
                    DispatchExecution::ManagedCustom(command, receiver)
                }
                DispatchExecution::NativeAcp(spec) if spec.managed => {
                    #[cfg(unix)]
                    {
                        let anchor = crate::managed_run_control::AnchoredRunStatus::open_ordinary(
                            &workspace_dir,
                        )?;
                        server
                            .managed_run_controls
                            .retain_accepted_status_anchor(&dispatch_id, anchor)
                            .map_err(str::to_owned)?;
                    }
                    let turns = server
                        .managed_run_controls
                        .install_session_control(&dispatch_id)?;
                    let (mailbox_actor, mailbox_project) =
                        crate::managed_run_control::native_session::admit_worker(
                            server,
                            &dispatch_id,
                        )?;
                    DispatchExecution::ManagedNative(
                        spec,
                        Box::new(
                            crate::managed_run_control::native_session::NativeSessionControl {
                                server: server.clone(),
                                cancellation: Some(receiver),
                                turns,
                                mailbox_actor,
                                mailbox_project,
                            },
                        ),
                    )
                }
                _ => unreachable!("managed eligibility requires an owned execution"),
            };
            Ok(execution)
        })();
        let execution = match prepared {
            Ok(execution) => execution,
            Err(error) => {
                let result = format!("managed custom classification failed: {error}");
                let result_persist_error = persist_dispatch_result_artifact(
                    &workspace_dir.join("result.md"),
                    result.as_bytes(),
                    true,
                )
                .err();
                let _ = write_status_json(
                    &workspace_dir,
                    &dispatch_id,
                    v2,
                    plan_generated_at.as_deref(),
                    None,
                    if v2 { "approved" } else { "n/a" },
                    None,
                    plan_duration_ms,
                    None,
                    plan_duration_ms,
                    Some(json!({
                        "agent": resolved_assignment.selected_worker,
                        "state": "TASK_STATE_FAILED",
                        "updated_at": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                        "result_written": result_persist_error.is_none(),
                        "result_persist_error": result_persist_error,
                        "classification_error": error,
                    })),
                );
                let _ = server.with_global_store(|store| {
                    cleanup_ephemeral_credential_materializations_for_run(
                        store,
                        &workspace_dir,
                        Some(&dispatch_id),
                        false,
                    )
                });
                release_flow_dispatch_slot(flow_dispatch_slot);
                close_kanban_row_on_early_exit(
                    server,
                    &dispatch_id,
                    "managed-custom control classification",
                    request.project.as_deref(),
                )
                .await;
                crate::complete_ops::dispatch_outcome::record_terminal_failure_outcome(
                    server,
                    &dispatch_id,
                    "managed_custom_classification",
                    Some(resolved_assignment.selected_worker.as_str()),
                    request.project.as_deref(),
                );
                drop(guard);
                return Err(error);
            }
        };
        (execution, Some(guard))
    } else {
        (execution, None)
    };

    // 7b. Compile and initialize the ExecEnv postflight gate (#894 S2e, #1322).
    // Pre-spawn preimage is retained in parent-owned memory and never exposed
    // through a same-UID worker-writable filesystem path.
    // A required preimage failure fails closed immediately BEFORE spawning the worker.
    let native_session_read_only = matches!(&execution, DispatchExecution::ManagedNative(spec, _) if spec.metadata["profile_contract"]["writable"] == false);
    let native_staff_sandbox = native_session_read_only
        || authority::uses_native_staff_sandbox(
            &effective_contract,
            auto_staff_exec_env.is_some(),
            mechanics.declared_file_scope.as_deref(),
        );
    let postflight_applicability = crate::exec_env_postflight::compile_postflight_applicability(
        effective_contract.workspace_authority,
        mechanics.declared_file_scope.as_deref(),
    );
    let (postflight_gate, postflight_dispatch_lease) = match postflight_applicability {
        crate::exec_env_postflight::PostflightApplicability::Required(contract) => {
            let lease_path = match required_postflight_workspace(&env_resolution) {
                Ok(path) => path,
                Err(error) => {
                    let _ = server.with_global_store(|store| {
                        cleanup_ephemeral_credential_materializations_for_run(
                            store,
                            &workspace_dir,
                            Some(&dispatch_id),
                            false,
                        )
                    });
                    release_flow_dispatch_slot(flow_dispatch_slot);
                    if let Some(guard) = managed_run_guard {
                        drop(guard);
                    }
                    close_kanban_row_on_early_exit(
                        server,
                        &dispatch_id,
                        "required postflight workspace resolution",
                        request.project.as_deref(),
                    )
                    .await;
                    return Err(format!(
                        "handle_tachi_dispatch: {error}; zero worker process was spawned"
                    ));
                }
            };
            let env_id_str = execution_grant.env_id.as_deref().unwrap_or("");
            let mut dispatch_lease = match crate::exec_env_ops::ExecEnvDispatchLeaseGuard::acquire(
                server, env_id_str,
            ) {
                Ok(lease) => lease,
                Err(error) => {
                    let _ = server.with_global_store(|store| {
                        cleanup_ephemeral_credential_materializations_for_run(
                            store,
                            &workspace_dir,
                            Some(&dispatch_id),
                            false,
                        )
                    });
                    release_flow_dispatch_slot(flow_dispatch_slot);
                    if let Some(guard) = managed_run_guard {
                        drop(guard);
                    }
                    close_kanban_row_on_early_exit(
                        server,
                        &dispatch_id,
                        "postflight lease admission",
                        request.project.as_deref(),
                    )
                    .await;
                    return Err(format!(
                            "handle_tachi_dispatch: postflight lease admission failed: {error}; zero worker process was spawned"
                        ));
                }
            };
            if native_staff_sandbox {
                (None, Some(dispatch_lease))
            } else {
                let mut gate = crate::exec_env_postflight::PostflightGate::new(
                    env_id_str, lease_path, contract,
                )
                .with_build_artifacts_unhashed();
                if let Some(authority) = managed_worktree_authority.as_ref() {
                    gate = gate.with_worktree_authority(authority.clone());
                }
                // Audit E4: the pre-image walk + BLAKE2s content hash + clock
                // barrier takes seconds on a large lease. It runs with the executor
                // core handed off, but WITHOUT a new `.await`: the flow slot and
                // credential materializations held here are not RAII, so this
                // success path must not gain a cancellation point.
                if let Err(error) =
                    crate::executor_offload::block_off_core(|| gate.capture_preimage())
                {
                    let release_error = dispatch_lease.release_without_spawn().err();
                    let _ = server.with_global_store(|store| {
                        cleanup_ephemeral_credential_materializations_for_run(
                            store,
                            &workspace_dir,
                            Some(&dispatch_id),
                            false,
                        )
                    });
                    release_flow_dispatch_slot(flow_dispatch_slot);
                    if let Some(guard) = managed_run_guard {
                        drop(guard);
                    }
                    close_kanban_row_on_early_exit(
                        server,
                        &dispatch_id,
                        "postflight preimage capture",
                        request.project.as_deref(),
                    )
                    .await;
                    return Err(format!(
                    "handle_tachi_dispatch: postflight preimage capture failed: {error}; zero worker process was spawned{}",
                    release_error
                        .map(|release| format!("; lease release failed closed: {release}"))
                        .unwrap_or_default()
                ));
                }
                (Some(gate), Some(dispatch_lease))
            }
        }
        crate::exec_env_postflight::PostflightApplicability::NotApplicable => (None, None),
    };

    // 8. Spawn background task with Watchdog
    let workspace_dir_for_response = workspace_dir.clone();
    spawn_background_dispatch(BackgroundDispatchContext {
        credential_handoff,
        server: server.clone(),
        dispatch_id: dispatch_id.clone(),
        agent: resolved_assignment.selected_worker.clone(),
        presence_assignment: crate::staffing_ops::presence::Assignment {
            agent_identity_id: matches!(&execution, DispatchExecution::ManagedNative(_, _))
                .then(|| format!("staff:{dispatch_id}")),
            summary: request.task.clone(),
            issue_ref: request.issue_ref.clone(),
            flow_id: request.flow_id.clone(),
        },
        env_id: execution_grant.env_id.clone(),
        project: request.project.clone(),
        stage: request.stage.clone(),
        trajectory_path: trajectory_path.clone(),
        workspace_dir: workspace_dir.clone(),
        v2,
        plan_generated_at: plan_generated_at.clone(),
        plan_duration_ms,
        timeout_secs: timeout_secs_for_status,
        timeout,
        feedback_rules_trace: feedback_rules_trace.clone(),
        harness_transport: harness_transport.clone(),
        harness_server_url: harness_server_url.clone(),
        host_adapter: resolved_assignment.host_adapter.clone(),
        opencode_sop_label: opencode_sop_label(&resolved_assignment.selected_worker, &request),
        execution_backend_metadata: execution_backend_metadata.clone(),
        execution,
        // MOVE, not clone: the foreground frame must not retain this
        // descriptor past handoff. The context is the sole owner, and the
        // background terminal path drops it before certified cleanup probes
        // for live OS-view holders — a clone here would keep the foreground
        // pinning the worktree open until handle_tachi_dispatch returns, so
        // a fast worker's terminal cleanup would race (and lose to) that pin.
        cwd_authority: managed_worktree_authority,
        flow_dispatch_slot,
        mcp_config_path,
        managed_run_guard,
        managed_ephemeral_credential_cleanup,
        native_staff_sandbox,
        postflight_gate,
        postflight_dispatch_lease,
        auto_staff_exec_env: auto_staff_exec_env
            .and_then(|env| env.handoff(effective_contract.workspace_authority)),
    });

    // 9. Immediately return — main agent is unblocked!
    build_dispatch_response(DispatchResponseInputs {
        dispatch_id: &dispatch_id,
        assignment: &resolved_assignment,
        profile_payload: &profile_payload,
        resolved_profile: &resolved_profile,
        authority: &authority_receipt,
        credential_reports_json: &credentials.reports_json,
        feedback_rules_trace: &feedback_rules_trace,
        harness_transport: &harness_transport,
        harness_server_url: &harness_server_url,
        execution_backend_name,
        execution_backend_metadata: &execution_backend_metadata,
        acpx_enabled,
        native_acp_enabled,
        v2,
        plan_duration_ms,
        request: &request,
        verbose,
        plan_path: &plan_path,
        prompt_md_path: &prompt_md_path,
        context_md_path: &context_md_path,
        trajectory_path: &trajectory_path,
        workspace_dir: &workspace_dir_for_response,
    })
}

pub(crate) struct StaffLaunchOutcome {
    pub(crate) raw: String,
    pub(crate) assignment: Option<tachi_params::ResolvedStaffAssignment>,
    pub(crate) recommendation: Option<memcore::RouteRecommendationRow>,
}

impl StaffLaunchOutcome {
    fn recovered(raw: String) -> Self {
        Self {
            raw,
            assignment: None,
            recommendation: None,
        }
    }
}

/// Typed Staff ingress. Submission association is retained in the canonical
/// run before provisioning or spawn; replay never re-enters either operation.
pub(crate) async fn launch_staff_assignment(
    server: &MemoryServer,
    mut request: tachi_params::StaffAssignmentRequest,
) -> Result<StaffLaunchOutcome, String> {
    start::bind_staff_project(server, &mut request)?;
    enforce_dispatch_depth(server)?;
    let (_, execution_level) = crate::host_profile::authorize_dispatch(request.execution_level)?;
    #[cfg(any(unix, windows))]
    let submission = crate::mcp_tasks::submission::SubmissionRequest::from_start(server, &request)?;
    #[cfg(any(unix, windows))]
    if let Some(submission) = &submission {
        if let Some(raw) = submission.existing()? {
            return Ok(StaffLaunchOutcome::recovered(raw));
        }
    }
    #[cfg(not(any(unix, windows)))]
    if request.submission_id.is_some() {
        return Err("durable Staff submission recovery is unavailable on this platform".into());
    }
    crate::task_lifecycle::ownership::producer_preflight(server, request.flow_id.as_deref())?;
    let mut start =
        resolve_staff_dispatch_start(server, request, jiff::Timestamp::now(), execution_level)?;
    validate_native_scope(&start)?;
    #[cfg(any(unix, windows))]
    if let Some(submission) = &submission {
        match submission.reserve()? {
            crate::mcp_tasks::submission::ReservationOutcome::Existing(raw) => {
                return Ok(StaffLaunchOutcome::recovered(raw));
            }
            crate::mcp_tasks::submission::ReservationOutcome::Reserved(reservation) => {
                start.dispatch_id = reservation.dispatch_id().to_string();
                start.workspace_dir = dispatch_runs_root().join(&start.dispatch_id);
                start.resolved_assignment.assignment_id = start.dispatch_id.clone();
                start.submission = Some(reservation);
            }
        }
    }
    provision_staff_exec_env(server, &mut start)?;
    let assignment = start.resolved_assignment.clone();
    let recommendation = start.resolved_recommendation.clone();
    let raw = launch_canonical_dispatch(server, start, ManagedControlOrigin::StaffFacade).await?;
    #[cfg(any(unix, windows))]
    let raw = match submission {
        Some(submission) => submission.decorate_acceptance(&raw)?,
        None => raw,
    };
    Ok(StaffLaunchOutcome {
        raw,
        assignment: Some(assignment),
        recommendation,
    })
}

/// Every Staff worker receives a managed workspace from its resolved project.
/// Profile selection never falls back to the daemon's working directory.
fn provision_staff_exec_env(
    server: &MemoryServer,
    start: &mut DispatchStart,
) -> Result<(), String> {
    let project = start.request.project.as_deref().ok_or_else(|| {
        "Staff start requires a project binding before workspace provisioning".to_string()
    })?;
    let repo_root = resolve_staff_project_repo_root(server, project)?;
    let provisioned = server.with_global_store(|store| {
        crate::exec_env_ops::provision_managed_env(
            store,
            &crate::exec_env_ops::ProvisionEnvOptions {
                repo_root,
                path: None,
                branch: None,
                base: Some("HEAD".to_string()),
                task: Some(start.request.task.clone()),
                role: start.resolved_profile.role.clone(),
                dispatch_id: Some(start.dispatch_id.clone()),
                name: Some(format!("{}-postflight", start.dispatch_id)),
                env_class: memcore::EnvClass::EditOnly,
                private_target_approval: None,
                private_target_dir: None,
                dry_run: false,
            },
        )
    })?;
    if !provisioned.report.errors.is_empty() {
        cleanup_failed_staff_provision(server, &provisioned);
        return Err(format!(
            "Staff managed postflight env provisioning failed: {}",
            provisioned.report.errors.join("; ")
        ));
    }
    let env_id = match provisioned.env_id {
        Some(env_id) => env_id,
        None => {
            cleanup_failed_staff_provision(server, &provisioned);
            return Err(format!(
                "Staff worktree {} was opened without a managed lease; refusing to dispatch",
                provisioned.report.path
            ));
        }
    };
    let path = PathBuf::from(&provisioned.report.path);
    start.mechanics.env_id = Some(env_id.clone());
    start.auto_staff_exec_env = Some(PendingAutoStaffExecEnv::new(server.clone(), env_id, path));
    Ok(())
}

fn resolve_staff_project_repo_root(
    server: &MemoryServer,
    project: &str,
) -> Result<PathBuf, String> {
    let db = server.resolve_server_named_project_db_identity(project)?;
    crate::path_utils::plan_c_project_root_from_local_db_in_home(&db, &server.tachi_home_dir())
        .filter(|root| root.is_dir())
        .ok_or_else(|| {
            format!("Staff project '{project}' has no resolvable repository root; refusing to launch a worker")
        })
}

fn cleanup_failed_staff_provision(
    server: &MemoryServer,
    provisioned: &crate::exec_env_ops::ProvisionedEnv,
) {
    if !provisioned.report.opened {
        return;
    }
    let path = PathBuf::from(&provisioned.report.path);
    if let Some(env_id) = provisioned.env_id.clone() {
        drop(PendingAutoStaffExecEnv::new(server.clone(), env_id, path));
        return;
    }
    if let Err(error) =
        tachi_clean::wt_clean::run_wt_remove(tachi_clean::wt_clean::WtRemoveOptions {
            path,
            force: true,
            output: tachi_clean::wt_clean::OutputFormat::Json,
        })
    {
        tracing::warn!(
            path = %provisioned.report.path,
            error = %error,
            "failed to remove Staff worktree whose lease provisioning failed"
        );
    }
}

#[cfg(all(test, unix))]
pub(crate) use execution::status_fence_acp_fixture;
