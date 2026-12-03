use super::*;

/// Routing observation for a daemon status: the raw pid/state identity plus
/// the liveness-resolved `running` / `serving_current_process` flags.
/// Extracted from `runtime_observability_json` so warning synthesis reads
/// the exact routing truth the runtime block reports — one source, no
/// parallel representation.
struct DaemonRouteObservation {
    pid: Option<i32>,
    state: &'static str,
    reason: Option<String>,
    global_db: Option<String>,
    process_running: Option<bool>,
    running: Option<bool>,
    serving_current_process: Option<bool>,
}

/// Resolve the daemon routing observation shared by runtime observability
/// and warning synthesis. `daemon: None` falls back to the raw pid file
/// ("unknown" state). An `Unavailable` probe keeps `running: None` — a
/// failed liveness probe cannot establish current-process authority.
fn observe_daemon_route(app_home: &Path, daemon: Option<&DaemonStatus>) -> DaemonRouteObservation {
    let current_pid = std::process::id();
    let (pid, state, reason, global_db, authoritative) = match daemon {
        Some(DaemonStatus::Running { pid, .. }) => (Some(*pid), "running", None, None, true),
        Some(DaemonStatus::Foreign {
            pid,
            reason,
            global_db,
            ..
        }) => (
            Some(*pid),
            "foreign",
            Some(reason.clone()),
            global_db.clone(),
            false,
        ),
        Some(DaemonStatus::StalePid { pid, .. }) => (Some(*pid), "stale", None, None, false),
        Some(DaemonStatus::Unavailable { pid, reason, .. }) => {
            (Some(*pid), "unavailable", Some(reason.clone()), None, false)
        }
        Some(DaemonStatus::None) => (None, "none", None, None, false),
        None => (
            read_pid_file(app_home.join("daemon.lock")),
            "unknown",
            None,
            None,
            false,
        ),
    };
    // Preserve an unavailable observation through the public routing
    // metadata. A failed liveness probe cannot establish current-process
    // authority.
    let process_running = if state == "unavailable" {
        None
    } else {
        pid.map(crate::daemon_lock::process_liveness)
            .unwrap_or(Some(false))
    };
    let running = process_running.map(|running| running && authoritative);
    let serving_current_process =
        running.map(|running| running && pid.is_some_and(|pid| pid as u32 == current_pid));
    DaemonRouteObservation {
        pid,
        state,
        reason,
        global_db,
        process_running,
        running,
        serving_current_process,
    }
}

/// Stdio-adapter warning predicate over an observed route: a live,
/// authoritative daemon exists but is not this process. An unavailable
/// probe (`running == None`) stays silent — equivalent to the previous
/// `runtime["daemon"]` JSON field read, now derived from the SAME single
/// liveness probe that renders the runtime block.
fn is_stdio_adapter_route(route: &DaemonRouteObservation) -> bool {
    route.running == Some(true) && route.serving_current_process != Some(true)
}

#[cfg(test)]
type StatusSnapshotTestHook = Box<dyn FnOnce() + Send + 'static>;

#[cfg(test)]
fn status_snapshot_test_hooks(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, StatusSnapshotTestHook>> {
    static HOOKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, StatusSnapshotTestHook>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Test-only seam: run `hook` inside the blocking-pool snapshot collection
/// for exactly one `collect_status_core_blocking` call against this app home
/// (status surface or typed health digest) —
/// used to prove the async executor stays responsive while the snapshot is
/// gathered, and to exercise snapshot-failure degradation deterministically.
#[cfg(test)]
pub(crate) fn install_status_snapshot_test_hook(
    app_home: PathBuf,
    hook: impl FnOnce() + Send + 'static,
) {
    let mut hooks = status_snapshot_test_hooks()
        .lock()
        .expect("status snapshot test hook lock");
    assert!(
        hooks.insert(app_home, Box::new(hook)).is_none(),
        "status snapshot test hook already installed for app home"
    );
}

#[cfg(test)]
fn run_status_snapshot_test_hook(app_home: &Path) {
    let hook = status_snapshot_test_hooks()
        .lock()
        .expect("status snapshot test hook lock")
        .remove(app_home);
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn status_governance_test_hooks(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, StatusSnapshotTestHook>> {
    static HOOKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, StatusSnapshotTestHook>>,
    > = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Test-only seam for the GOVERNANCE phase of the shared status core (status
/// surface and health digest): runs once,
/// inside the blocking-pool closure, right before the governance store read
/// — used to prove the async executor stays responsive while governance
/// SQLite runs (a hook that blocks here deadlocks an executor-resident
/// governance read on a current-thread runtime).
#[cfg(test)]
pub(crate) fn install_status_governance_test_hook(
    app_home: PathBuf,
    hook: impl FnOnce() + Send + 'static,
) {
    let mut hooks = status_governance_test_hooks()
        .lock()
        .expect("status governance test hook lock");
    assert!(
        hooks.insert(app_home, Box::new(hook)).is_none(),
        "status governance test hook already installed for app home"
    );
}

#[cfg(test)]
fn run_status_governance_test_hook(app_home: &Path) {
    let hook = status_governance_test_hooks()
        .lock()
        .expect("status governance test hook lock")
        .remove(app_home);
    if let Some(hook) = hook {
        hook();
    }
}

/// Every blocking read the agent status surface and the typed health digest
/// share, produced by one blocking core ([`collect_status_core_blocking`]).
/// Holding the route observation here keeps the single-probe invariant: the
/// status surface renders its runtime block from the SAME observation the
/// stdio-adapter warning was derived from.
struct StatusCore {
    snapshot: StatusSnapshot,
    route: DaemonRouteObservation,
    daemon_state: serde_json::Value,
    recall_eval: serde_json::Value,
    component_governance: serde_json::Value,
    /// Uncapped; each surface applies [`AGENT_STATUS_WARNING_CAP`] itself.
    warnings: Vec<String>,
}

/// Blocking core shared by [`collect_agent_health_digest`] and
/// `handle_tachi_status_detail`: the SQLite/filesystem snapshot, the daemon
/// route liveness probe (pid file + `kill(0)`), the recall-eval status file,
/// the governance store read and git subprocesses, and the shared warning
/// assembly (manifest load + `read_dir(projects)`). Must only run on the
/// blocking pool, never the async executor.
fn collect_status_core_blocking(
    app_home: &Path,
    global_db_path: &Path,
    project_db_path: Option<&Path>,
    server: &crate::MemoryServer,
) -> StatusCore {
    #[cfg(test)]
    run_status_snapshot_test_hook(app_home);
    let snapshot = collect_snapshot(app_home, global_db_path, project_db_path, Some(&server.llm));
    #[cfg(test)]
    run_status_governance_test_hook(app_home);
    // One route observation feeds the whole response (daemon projection +
    // stdio-adapter warning) — no second liveness probe.
    let route = observe_daemon_route(app_home, Some(&snapshot.daemon));
    let daemon_state = daemon_state_json(&snapshot.daemon);
    let recall_eval = crate::status_ops::recall_eval::read_recall_eval_status(app_home);
    let component_governance = workspace_component_governance(server);
    let warnings = agent_status_warning_lines(
        app_home,
        &snapshot,
        &daemon_state,
        &recall_eval,
        &component_governance,
        &route,
    );
    StatusCore {
        snapshot,
        route,
        daemon_state,
        recall_eval,
        component_governance,
        warnings,
    }
}

/// The public `daemon` block of the status payload, shared by the status
/// surface and the typed health digest so `build_status_warnings` and the
/// response embed key off the identical projection.
fn daemon_state_json(daemon: &DaemonStatus) -> serde_json::Value {
    match daemon {
        DaemonStatus::Running { pid, .. } => json!({
            "running": true,
            "pid": pid,
        }),
        DaemonStatus::Foreign {
            pid,
            reason,
            version,
            port,
            global_db,
            ..
        } => json!({
            "running": false,
            "foreign": true,
            "pid": pid,
            "reason": reason,
            "version": version,
            "port": port,
            "global_db": global_db,
        }),
        DaemonStatus::StalePid { pid, .. } => json!({
            "running": false,
            "stale": true,
            "pid": pid,
        }),
        DaemonStatus::Unavailable { pid, reason, .. } => json!({
            "running": null,
            "unavailable": true,
            "pid": pid,
            "reason": reason,
        }),
        DaemonStatus::None => json!({
            "running": false,
        }),
    }
}

/// Component governance context for the active workspace (#799) — registry
/// only, never presented as memory-derived current truth. Shared by the
/// status response embed and the warning assembly below.
fn workspace_component_governance(server: &crate::MemoryServer) -> serde_json::Value {
    let named_project = crate::memory_search_ops::resolve_workspace_named_project();
    crate::component_governance_ops::component_governance_context(
        server,
        named_project.as_deref(),
        None,
    )
    .unwrap_or_else(|e| {
        json!({
            "status": "error",
            "matches": [],
            "note": format!("component governance unavailable: {e}"),
        })
    })
}

/// Warning assembly shared by the agent status surface and the typed health
/// digest: everything `handle_tachi_status_detail` reports as warnings, in
/// the same order, derived from the same snapshot. `recall_eval` and
/// `component_governance` are passed in because the status response also
/// embeds those values themselves. `route` is the SAME liveness observation
/// the caller's runtime block rendered — one probe per response, so the
/// stdio-adapter warning cannot drift from the reported daemon flags.
fn agent_status_warning_lines(
    app_home: &Path,
    snapshot: &StatusSnapshot,
    daemon_state: &serde_json::Value,
    recall_eval: &serde_json::Value,
    component_governance: &serde_json::Value,
    route: &DaemonRouteObservation,
) -> Vec<String> {
    let mut warnings = build_status_warnings(snapshot, daemon_state);
    push_unregistered_project_db_warning(&mut warnings, app_home);
    if let Some(warning) = crate::status_ops::recall_eval::recall_eval_warning(recall_eval) {
        warnings.push(warning);
    }
    let running_daemons = snapshot
        .daemon_inventory
        .iter()
        .filter(|daemon| daemon.process_running == Some(true))
        .count();
    if running_daemons > 1 {
        let scopes = snapshot
            .daemon_inventory
            .iter()
            .filter(|daemon| daemon.process_running == Some(true))
            .map(|daemon| {
                daemon
                    .global_db
                    .as_deref()
                    .unwrap_or(daemon.scope.as_str())
                    .to_string()
            })
            .collect::<Vec<_>>();
        warnings.push(format!(
            "{running_daemons} tachi daemon scopes are running concurrently: {}",
            scopes.join(", ")
        ));
    }
    // Stdio-adapter predicate from the caller's shared route observation —
    // `running == null` (the unavailable case) stays silent, matching the
    // previous runtime-JSON read of these two fields.
    if is_stdio_adapter_route(route) {
        warnings.push(
            "this MCP process is a stdio adapter while a daemon is running; supported reads and writes should forward to the daemon, otherwise restart stale MCP clients if runtime state looks inconsistent"
                .to_string(),
        );
    }

    for line in
        crate::component_governance_ops::component_governance_warning_lines(component_governance)
    {
        if !warnings.iter().any(|w| w == &line) {
            warnings.push(line);
        }
    }
    warnings
}

/// How many warning lines the compact agent surfaces carry.
const AGENT_STATUS_WARNING_CAP: usize = 8;

/// Health score and the consumer's warning set from a single status snapshot.
#[derive(Default)]
pub(crate) struct AgentHealthDigest {
    pub(crate) health_score: u8,
    pub(crate) warnings: Vec<String>,
}

/// Collect the typed health digest. ALL blocking reads the digest needs —
/// the SQLite/filesystem snapshot, the recall-eval status file, and the
/// governance store read (`with_global_store_read` SQLite) — run on Tokio's
/// blocking pool via [`collect_status_core_blocking`]; only a join failure
/// (a phase panic or runtime shutdown) produces `Err` — callers keep their
/// own degradation shape.
pub(crate) async fn collect_agent_health_digest(
    server: &crate::MemoryServer,
) -> Result<AgentHealthDigest, String> {
    // Resolve server-bound identity BEFORE the blocking closure (#1096
    // leaf-2a pattern) and take an Arc-backed clone of the server so the
    // closure is owned/'static — the clone shares the same stores, this is
    // not a second DB authority.
    let app_home = server.tachi_home_dir();
    let global_db_path = server.global_db_path_buf();
    let project_db_path = server.project_db_path_buf();
    let server_for_blocking = server.clone();
    tokio::task::spawn_blocking(move || {
        let core = collect_status_core_blocking(
            &app_home,
            &global_db_path,
            project_db_path.as_deref(),
            &server_for_blocking,
        );
        AgentHealthDigest {
            health_score: core.snapshot.health_score,
            warnings: core
                .warnings
                .into_iter()
                .take(AGENT_STATUS_WARNING_CAP)
                .collect(),
        }
    })
    .await
    .map_err(|error| format!("status snapshot collection failed: {error}"))
}

pub(crate) fn runtime_observability_json(
    server: &crate::MemoryServer,
    app_home: &Path,
    daemon: Option<&DaemonStatus>,
    verbose: bool,
) -> serde_json::Value {
    let collected_daemon;
    let daemon = match daemon {
        Some(daemon) => Some(daemon),
        None => {
            collected_daemon = collect_daemon_status(app_home, &server.global_db_path_buf());
            Some(&collected_daemon)
        }
    };
    // Probe daemon liveness exactly once per response; callers that also
    // synthesize warnings reuse this same route so the reported daemon
    // flags and the stdio-adapter warning can never disagree (single-probe
    // parity with the pre-digest code that read the runtime JSON fields).
    let route = observe_daemon_route(app_home, daemon);
    render_runtime_observability(server, &route, verbose)
}

/// Render the runtime observability block from an already-observed route.
/// Private: `runtime_observability_json` remains the only public entry, so
/// external callers keep their signature and probing behavior.
fn render_runtime_observability(
    server: &crate::MemoryServer,
    route: &DaemonRouteObservation,
    verbose: bool,
) -> serde_json::Value {
    let current_pid = std::process::id();
    let binary = std::env::current_exe()
        .ok()
        .map(|path| path.display().to_string());
    let daemon_pid = route.pid;
    let daemon_state = route.state;
    let daemon_reason = route.reason.clone();
    let daemon_global_db = route.global_db.clone();
    let daemon_process_running = route.process_running;
    let daemon_running = route.running;
    let serving_daemon = route.serving_current_process;
    let mode = match (serving_daemon, daemon_running) {
        (Some(true), _) => "daemon",
        (_, Some(true)) => "sidecar_or_stdio",
        (_, Some(false)) => "single_process",
        (_, None) => "unavailable",
    };
    let process_role = match (serving_daemon, daemon_running) {
        (Some(true), _) => "daemon_authority",
        (_, Some(true)) => "stdio_daemon_client",
        (_, Some(false)) => "embedded_stdio",
        (_, None) => "unavailable",
    };
    let authoritative_runtime = match daemon_running {
        Some(true) => "daemon",
        Some(false) => "current_process",
        None => "unavailable",
    };
    let stdio_adapter = serving_daemon.map(|serving| !serving);
    let forwarding_expected = daemon_running
        .zip(serving_daemon)
        .map(|(running, serving)| running && !serving);
    let forwarding_target = match forwarding_expected {
        Some(true) => "daemon",
        Some(false) => "current_process",
        None => "unavailable",
    };
    let write_forwarding = json!({
        "expected": forwarding_expected,
        "target": forwarding_target,
        "fallback": match forwarding_expected {
            Some(true) => "in_process_before_dispatch_only",
            Some(false) => "none",
            None => "unavailable",
        },
    });
    let read_forwarding = json!({
        "expected": forwarding_expected,
        "target": forwarding_target,
        "fallback": match forwarding_expected {
            Some(true) => "in_process_on_transport_error",
            Some(false) => "none",
            None => "unavailable",
        },
    });

    let vault = {
        let access = server
            .with_global_store_read(|store| {
                store.vault_access_state().map_err(|err| err.to_string())
            })
            .ok();
        let state = server.vault_read();
        let unlocked = access.is_some_and(|access| {
            !access.manually_locked && access.generation == state.access_generation
        }) && state.key.is_some()
            && !state.auto_lock_expired();
        let unlocked_for_seconds = state
            .unlock_time
            .filter(|_| unlocked)
            .map(|instant| instant.elapsed().as_secs());
        let lockout_remaining_seconds = state.failed_attempts.1.map(|until| {
            until
                .saturating_duration_since(std::time::Instant::now())
                .as_secs()
        });
        json!({
            // `auto_lock_expired()` is the single source of truth: when
            // auto-lock is disabled (secs == 0) it returns false, so the
            // runtime status reports `unlocked: true` as long as the key is
            // present — matching the enforcement path. The old bare
            // `elapsed <= auto_lock_after_secs` comparison reported
            // `unlocked: false` one second after unlock for a 0-configured
            // daemon while the key was still live.
            "unlocked": unlocked,
            "manually_locked": access.map(|access| access.manually_locked),
            "unlocked_for_seconds": unlocked_for_seconds,
            "auto_lock_after_seconds": state.auto_lock_after_secs,
            "failed_attempts": state.failed_attempts.0,
            "lockout_remaining_seconds": lockout_remaining_seconds,
        })
    };

    // Deploy verification (#728): always surface THIS process's stamped build
    // identity. Agents must compare the *serving* daemon's git_sha (pid file /
    // health) against the intended release, never a local `cargo build` artifact
    // that is not on the launchd/brew path.
    let build = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "git_sha": crate::build_info::GIT_SHA,
        "git_sha_short": crate::build_info::git_sha_short(),
        "build_time": crate::build_info::BUILD_TIME,
        "build_id": crate::build_info::build_version_string(),
    });

    let mut out = json!({
        "pid": current_pid,
        "binary": binary,
        "build": build,
        "mode": mode,
        "process_role": process_role,
        "authoritative_runtime": authoritative_runtime,
        "stdio_adapter": stdio_adapter,
        "write_forwarding": write_forwarding,
        "read_forwarding": read_forwarding,
        "serving_daemon": serving_daemon,
        "daemon": {
            "pid": daemon_pid,
            "running": daemon_running,
            "process_running": daemon_process_running,
            "authoritative": daemon_running,
            "state": daemon_state,
            "foreign": daemon_state == "foreign" && daemon_process_running == Some(true),
            "reason": daemon_reason,
            "global_db": daemon_global_db,
            "matches_current_process": serving_daemon,
        },
        "provider_secret_count": server.llm.provider_secret_count(),
        "vault": vault,
        "host_profile": crate::host_profile::runtime_json(),
    });
    // The full provider_health/provider_pools arrays are heavy (~20 entries
    // each) and duplicate what the status `api_keys` block already carries.
    // Only emit them in verbose surfaces (runtime_info); the default `tachi
    // status` runtime block stays a compact routing/identity signal.
    if verbose {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "provider_health".into(),
                serde_json::to_value(server.llm.provider_health_status())
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "provider_pools".into(),
                serde_json::to_value(server.llm.provider_pool_statuses())
                    .unwrap_or(serde_json::Value::Null),
            );
        }
    }
    out
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max <= 3 {
        s.chars().take(max).collect()
    } else {
        format!(
            "{}...",
            s.chars().take(max.saturating_sub(3)).collect::<String>()
        )
    }
}

fn slim_provider_health_value(value: serde_json::Value) -> serde_json::Value {
    let has_error = value
        .get("last_error")
        .is_some_and(|error| !error.is_null())
        || value
            .get("persist_last_error")
            .is_some_and(|error| !error.is_null());
    if has_error {
        return value;
    }

    json!({
        "status": "ok",
        "last_success_age_secs": value
            .get("last_success_age_secs")
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                value
                    .get("persist_last_success_age_secs")
                    .and_then(serde_json::Value::as_u64)
            })
            .unwrap_or(0),
        "source_of_truth": value
            .get("source_of_truth")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| json!("unknown")),
    })
}

fn status_provider_health_json(server: &crate::MemoryServer) -> serde_json::Value {
    let value = serde_json::to_value(server.llm.provider_health_status())
        .unwrap_or(serde_json::Value::Null);
    slim_provider_health_value(value)
}

/// Render a status response `Value` per the raw `tachi_status` tool's
/// `format` semantics (tachi#1201 k3): defaults to markdown, "json" opts
/// into the full JSON payload unchanged.
fn render_status_response(
    value: &serde_json::Value,
    format: Option<&str>,
) -> Result<String, String> {
    if crate::agent_markdown::wants_explicit_json(format) {
        serde_json::to_string(value).map_err(|e| e.to_string())
    } else {
        Ok(crate::agent_markdown::format_status_markdown(value))
    }
}

/// MCP tool handler: returns a concise health summary for agents.
///
/// `format`: omitted/anything other than "json" renders a compact markdown
/// digest (tachi#1201 k3 default); "json" returns the full JSON payload,
/// byte-identical to the pre-k3 unconditional shape.
pub(crate) async fn handle_tachi_status_agent(
    server: &crate::MemoryServer,
    format: Option<&str>,
) -> Result<String, String> {
    handle_tachi_status_detail(server, false, format).await
}

/// Full diagnostic payload retained only for exercising the status builder in tests.
/// Same `format` semantics as [`handle_tachi_status_agent`].
#[cfg(test)]
pub(crate) async fn handle_tachi_status_full(
    server: &crate::MemoryServer,
    format: Option<&str>,
) -> Result<String, String> {
    handle_tachi_status_detail(server, true, format).await
}

async fn handle_tachi_status_detail(
    server: &crate::MemoryServer,
    full: bool,
    format: Option<&str>,
) -> Result<String, String> {
    // All blocking reads (snapshot, route probe, recall-eval file, governance
    // SQLite + git, warning assembly, agent-readiness file reads) run in ONE
    // blocking-pool closure — the same core the typed health digest uses —
    // so the async executor is never held by them (audit F1). Server-bound
    // identity is resolved before the closure; the server clone is Arc-backed
    // and shares the same stores.
    let app_home = server.tachi_home_dir();
    let global_db_path = server.global_db_path_buf();
    let project_db_path = server.project_db_path_buf();
    let server_for_blocking = server.clone();
    let (core, readiness) = tokio::task::spawn_blocking(move || {
        let core = collect_status_core_blocking(
            &app_home,
            &global_db_path,
            project_db_path.as_deref(),
            &server_for_blocking,
        );
        let readiness =
            full.then(|| status_health::agent_readiness_json(&app_home, &core.snapshot));
        (core, readiness)
    })
    .await
    .map_err(|error| format!("status snapshot collection failed: {error}"))?;
    let StatusCore {
        snapshot,
        route,
        daemon_state,
        recall_eval,
        component_governance,
        warnings,
    } = core;

    let total_dbs = snapshot.dbs.len();
    let total_pending: usize = snapshot.dbs.iter().map(|d| d.pending).sum();
    let total_active: usize = snapshot.dbs.iter().map(|d| d.active_jobs).sum();
    let total_terminal: usize = snapshot.dbs.iter().map(|d| d.terminal_jobs).sum();
    let total_failed: usize = snapshot.dbs.iter().map(|d| d.failed).sum();
    let total_stuck: usize = snapshot.dbs.iter().map(|d| d.stuck_in_progress).sum();
    let total_outcome_events: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.continuity.session_outcomes.outcome_events)
        .sum();
    let total_eligible_outcomes: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.continuity.session_outcomes.eligible_outcomes)
        .sum();
    let total_ai_corrected: usize = snapshot
        .dbs
        .iter()
        .map(|d| d.continuity.session_outcomes.ai_corrected)
        .sum();
    let aggregate_challenge_rate = (total_eligible_outcomes > 0)
        .then(|| total_ai_corrected as f64 / total_eligible_outcomes as f64);
    let continuity_summary = json!({
        "session_outcomes": {
            "outcome_events": total_outcome_events,
            "eligible_outcomes": total_eligible_outcomes,
            "ai_corrected": total_ai_corrected,
            "challenge_rate": aggregate_challenge_rate,
            "note": "read-only signal; not a verdict or routing gate",
        }
    });
    let worker_queues: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .map(|d| {
            json!({
                "label": d.label,
                "path": d.path,
                "queue_state": if d.active_jobs == 0 && d.failed == 0 && d.stuck_in_progress == 0 {
                    "idle"
                } else if d.stuck_in_progress > 0 {
                    "stuck"
                } else if d.failed > 0 {
                    "failed"
                } else {
                    "active"
                },
                "active_jobs": d.active_jobs,
                "pending_jobs": d.pending,
                "running_jobs": d.running,
                "failed_jobs": d.failed,
                "stuck_jobs": d.stuck_in_progress,
                "terminal_jobs": d.terminal_jobs,
                "completed_jobs": d.completed,
                "skipped_jobs": d.skipped,
                "gc_eligible_jobs": d.gc_eligible,
                "latest_active_job": &d.latest_active_job,
                "latest_terminal_job": &d.latest_terminal_job,
                "backfill": {
                    "needed": d.vector_missing > 0 || vector_dimension_mismatch(d),
                    "pending_enrichment": d.pending_enrichment,
                    "missing_vectors": d.vector_missing,
                    "coverage": d.vector_coverage,
                    "dimension": d.vector_dimension,
                    "expected_dimension": EXPECTED_EMBEDDING_DIM,
                    "command": if d.vector_missing > 0 || vector_dimension_mismatch(d) {
                        Some(status_health::format_backfill_command(d))
                    } else {
                        None
                    },
                },
                "vector_sweep": &d.vector_sweep,
                "vector_sweep_error": &d.vector_sweep_error,
                "namespace": &d.namespace,
                "continuity": &d.continuity,
            })
        })
        .collect();
    let low_coverage: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter(|d| low_vector_coverage(d))
        .map(|d| {
            json!({
                "label": d.label,
                "coverage": format!("{:.1}%", d.vector_coverage * 100.0),
                "missing": d.vector_missing,
                "pending_enrichment": d.pending_enrichment,
                "total": d.memory_total,
                "dimension": d.vector_dimension,
                "backfill_command": status_health::format_backfill_command(d),
            })
        })
        .collect();
    let vector_dimension_mismatches: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter(|d| vector_dimension_mismatch(d))
        .map(|d| {
            json!({
                "label": d.label,
                "path": d.path,
                "dimension": d.vector_dimension,
                "expected_dimension": EXPECTED_EMBEDDING_DIM,
                "remediation": "Vector rows exist but use an unexpected dimension; rebuild vectors with the current embedding model instead of treating this as missing-vector backfill.",
            })
        })
        .collect();
    let vector_orphan_dbs: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter(|d| d.vector_orphans > 0)
        .map(|d| {
            json!({
                "label": d.label,
                "path": d.path,
                "orphans": d.vector_orphans,
                "remediation": "Run `tachi repair --rule R7 --apply` to remove vector rows whose memory no longer exists.",
            })
        })
        .collect();
    let enrichment_failure_dbs: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter(|d| d.enrichment_failed_recent > 0)
        .map(|d| {
            json!({
                "label": d.label,
                "path": d.path,
                "enrichment_failed": d.enrichment_failed_recent,
                "failures": d.enrichment_failures,
                "remediation": "Inspect failed enrichment metadata and provider probes; vector backfill will not retry summary/metadata enrichment failures. After fixing provider/schema issues, run `tachi repair --rule R10 --apply --db <label>` to clear stale failed markers.",
            })
        })
        .collect();
    let namespace_issues: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter(|d| {
            d.namespace.recall_cache_rows > 0
                || d.namespace.wiki_non_source_rows > 0
                || d.namespace.graph_orphan_edges > 0
                || (d.memory_total > 0 && d.namespace.derived_items == 0)
        })
        .map(|d| {
            json!({
                "label": d.label,
                "path": d.path,
                "recall_cache_rows": d.namespace.recall_cache_rows,
                "wiki_rows": d.namespace.wiki_rows,
                "wiki_non_source_rows": d.namespace.wiki_non_source_rows,
                "wiki_non_category_rows": d.namespace.wiki_non_category_rows,
                "kanban_rows": d.namespace.kanban_rows,
                "handoff_rows": d.namespace.handoff_rows,
                "eval_rows": d.namespace.eval_rows,
                "project_scope_rows": d.namespace.project_scope_rows,
                "non_project_scope_rows": d.namespace.non_project_scope_rows,
                "derived_items": d.namespace.derived_items,
                "graph_edges": d.namespace.graph_edges,
                "graph_orphan_edges": d.namespace.graph_orphan_edges,
                "graph_relation_types": &d.namespace.graph_relation_types,
                "remediation": "Search excludes recall-cache rows by default. Use `tachi repair --rule R8 --dry-run` to inspect cache/junk candidates, and use these counts to plan namespace/schema follow-up without dumping memory contents.",
            })
        })
        .collect();
    let auth_failures: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter_map(|d| {
            d.latest_failed_job.as_ref().and_then(|job| {
                let reason = job.reason.as_deref()?;
                job.inferred_invalid_provider.is_some().then(|| {
                    json!({
                        "db": d.label,
                        "kind": job.kind,
                        "lane": job.lane,
                        "updated_at": job.updated_at,
                        "reason": reason,
                        "inferred_invalid_provider": job.inferred_invalid_provider,
                    })
                })
            })
        })
        .collect();
    let failed_jobs: Vec<serde_json::Value> = snapshot
        .dbs
        .iter()
        .filter_map(|d| {
            d.latest_failed_job.as_ref().map(|job| {
                json!({
                    "db": d.label,
                    "path": d.path,
                    "id": job.id,
                    "kind": job.kind,
                    "lane": job.lane,
                    "updated_at": job.updated_at,
                    "reason": job.reason,
                    "inferred_invalid_provider": job.inferred_invalid_provider,
                })
            })
        })
        .collect();
    // Full diagnostic keeps the heavy provider arrays in `runtime`; the compact
    // agent surface gets a slim routing/identity block (api_keys already carries
    // the provider detail there, so the arrays don't need repeating).
    // The core's single route observation feeds BOTH the runtime block and the
    // warning list — the stdio-adapter warning and the reported daemon flags
    // share a single liveness probe (pre-patch parity: the warning used to
    // read the same runtime JSON it was embedded in). `warnings` is the same
    // snapshot-derived list the typed health digest reports, and
    // `component_governance` is the active-workspace registry context (#799).
    let runtime = render_runtime_observability(server, &route, full);

    if full {
        let value = json!({
            "daemon": daemon_state,
            "daemon_inventory": snapshot.daemon_inventory,
            "runtime": runtime,
            "version": env!("CARGO_PKG_VERSION"),
            "health_score": snapshot.health_score,
            "health_deductions": snapshot.health_deductions,
            "databases": {
                "total": total_dbs,
                "active_jobs": total_active,
                "pending_jobs": total_pending,
                "terminal_jobs": total_terminal,
                "failed_jobs": total_failed,
                "stuck_jobs": total_stuck,
                "worker_queues": worker_queues,
                "low_vector_coverage": low_coverage,
                "vector_dimension_mismatches": vector_dimension_mismatches,
                "vector_orphans": vector_orphan_dbs,
                "enrichment_failures": enrichment_failure_dbs,
                "namespace_issues": namespace_issues,
                "continuity": continuity_summary,
                "plan_c_split_brain": snapshot.plan_c_split_brain,
                "plan_c_alias_integrity": snapshot.plan_c_alias_integrity,
                "provider_auth_failures": auth_failures,
                "latest_failed_jobs": failed_jobs,
            },
            "component_governance": component_governance,
            "warnings": warnings,
            "recall_eval": recall_eval,
            "daily_pipeline": snapshot.last_daily_report,
            "distill": snapshot.distill_marker,
            "api_keys": snapshot.api_keys,
            "provider_health": status_provider_health_json(server),
            "provider_pools": server.llm.provider_pool_statuses(),
            "provider_probe_cache": snapshot.provider_probe_cache,
            "models": status_health::model_lanes_json_for_running_client(&server.llm.runtime_config()),
            "agent_readiness": readiness,
        });
        render_status_response(&value, format)
    } else {
        let api_key_drift = snapshot
            .api_keys
            .iter()
            .filter(|key| key.status == "drift")
            .count();
        let api_key_missing = snapshot
            .api_keys
            .iter()
            .filter(|key| key.missing_required())
            .count();
        let distill = snapshot.distill_marker.as_ref().map(|marker| {
            json!({
                "is_stale": marker.is_stale,
                "age": marker.age,
            })
        });
        // Compact surface: the agent default doesn't need the full ~20-entry
        // provider_pools array (it lives in `handle_tachi_status_full` and
        // `runtime_info`). A {total, rate_limited} summary keeps it a glance.
        let pool_statuses = server.llm.provider_pool_statuses();
        let provider_pools_summary = json!({
            "total": pool_statuses.len(),
            "rate_limited": pool_statuses
                .iter()
                .filter(|p| !p.rate_limited_keys.is_empty())
                .count(),
        });
        let mut response = json!({
            "detail": "agent",
            "daemon": daemon_state,
            "daemon_inventory": snapshot.daemon_inventory,
            "runtime": runtime,
            "version": env!("CARGO_PKG_VERSION"),
            "health_score": snapshot.health_score,
            "health_deductions": snapshot.health_deductions,
            "warnings": warnings
                .into_iter()
                .take(AGENT_STATUS_WARNING_CAP)
                .collect::<Vec<_>>(),
            "recall_eval": recall_eval,
            "jobs": {
                "active": total_active,
                "failed": total_failed,
                "pending": total_pending,
                "stuck": total_stuck,
                "terminal_history": total_terminal,
            },
            "distill": distill,
            "vector_coverage_issues": low_coverage.len(),
            "vector_orphans": vector_orphan_dbs.len(),
            "enrichment_failures": enrichment_failure_dbs.len(),
            "namespace_issues": namespace_issues.len(),
            "plan_c_split_brain": snapshot.plan_c_split_brain.len(),
            "plan_c_alias_integrity": snapshot.plan_c_alias_integrity.len(),
            "provider_auth_failures": auth_failures.len(),
            "api_keys": {
                "drift": api_key_drift,
                "missing_required": api_key_missing,
                "unverified_required": snapshot.api_keys.iter().filter(|key| !key.unverified_required_for.is_empty()).count(),
                "provider_health": status_provider_health_json(server),
                "provider_pools": provider_pools_summary,
            },
            "provider_probe_cache": snapshot.provider_probe_cache,
            "doctor_hint": status_health::doctor_hint(&server.tachi_home_dir()),
            "component_governance": component_governance,
        });
        if total_outcome_events > 0 {
            response
                .as_object_mut()
                .expect("status response object")
                .insert("continuity".to_string(), continuity_summary);
        }
        render_status_response(&response, format)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slim_provider_health_value_keeps_full_shape_when_error_exists() {
        let value = json!({
            "source_of_truth": "vault_db",
            "reload_ttl_secs": 300,
            "last_attempt_at": "2026-07-03T00:00:00Z",
            "last_success_at": null,
            "last_success_age_secs": null,
            "last_error": "forced auth failure",
            "persist_last_attempt_at": null,
            "persist_last_success_at": null,
            "persist_last_success_age_secs": null,
            "persist_last_error": null
        });

        let slimmed = slim_provider_health_value(value);

        assert_eq!(slimmed["last_error"], json!("forced auth failure"));
        assert_eq!(slimmed["reload_ttl_secs"], json!(300));
        assert!(slimmed.get("status").is_none());
    }

    #[test]
    fn slim_provider_health_value_uses_persisted_fallback_when_primary_is_null() {
        let value = json!({
            "source_of_truth": null,
            "last_success_age_secs": null,
            "last_error": null,
            "persist_last_success_age_secs": 42,
            "persist_last_error": null
        });

        let slimmed = slim_provider_health_value(value);

        assert_eq!(slimmed["status"], json!("ok"));
        assert_eq!(slimmed["last_success_age_secs"], json!(42));
        assert_eq!(slimmed["source_of_truth"], json!("unknown"));
    }
}
