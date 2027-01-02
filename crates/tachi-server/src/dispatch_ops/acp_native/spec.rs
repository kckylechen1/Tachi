use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::super::launcher::resolve_permission_profile;
use super::session::{native_acp_session_key, resolve_native_acp_session};
use super::{NativeAcpRunMode, NativeAcpRunSpec, ACP_STREAM_FILE};
use tachi_params::{ExecutionGrant, ResolvedStaffAssignment, StaffAssignmentRequest};

/// Single-sourced from `tachi_dispatch::transport_kind` (#894 S2d) — same
/// rationale as `is_acpx_transport`.
pub(in crate::dispatch_ops) fn is_native_acp_transport(transport: &str) -> bool {
    tachi_dispatch::transport_kind(transport) == tachi_dispatch::TransportKind::AcpNative
}

pub(in crate::dispatch_ops) fn build_native_acp_run_spec(
    home: &Path,
    request: &StaffAssignmentRequest,
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
) -> Result<NativeAcpRunSpec, String> {
    // Defense-in-depth (#894 S0 round 2): runs BEFORE command resolution/
    // trust/availability preflight below. The primary fix is hoisting this
    // same check to the dispatch entry point (`dispatch.rs::handle_tachi_dispatch`,
    // before prompt assembly and before any builder runs at all); this
    // builder-local copy stays as a second, independent gate in case a caller
    // reaches this function through a path that bypassed the entry check.
    let native = assignment
        .selected_profile
        .as_deref()
        .and_then(tachi_dispatch::native_session_profile);
    if let Some(native) = native {
        let expected_sandbox = if native.writable {
            "workspace-write"
        } else {
            "read-only"
        };
        let valid_model = if native.backend == "opencode" {
            let staff_config = tachi_dispatch::load_staff_config(home)?;
            assignment
                .selected_model
                .as_deref()
                .is_some_and(|model| staff_config.validate_opencode_model(model).is_ok())
        } else {
            assignment.selected_model.as_deref() == Some(native.model)
        };
        if assignment.selected_backend != native.backend
            || !valid_model
            || grant.sandbox.as_deref() != Some(expected_sandbox)
            || grant.max_turns != Some(native.max_turns)
            || grant.timeout_secs != native.lifetime_timeout_secs
            || grant.env_id.is_none()
            || grant.unmanaged_cwd_allowed
        {
            return Err("native Session grant does not match the fixed profile model, managed workspace, authority or turn limits".into());
        }
    } else {
        tachi_dispatch::reject_unsupported_sandbox("acp-native", grant.sandbox.as_deref())?;
    }

    let agent = assignment.selected_backend.as_str();
    let (command, args, command_source) = if native.is_some() {
        let mut invocation = tachi_dispatch::native_session_command(
            assignment.selected_profile.as_deref().unwrap(),
        )?;
        (invocation.remove(0), invocation, "native_profile")
    } else {
        resolve_native_acp_command(command, agent)?
    };
    if !crate::utils::is_trusted_command(&command) {
        return Err(format!(
            "native ACP command '{}' is not trusted. Use agent='custom' with a trusted command, or set TACHI_ACP_NATIVE_COMMAND to a trusted binary.",
            command
        ));
    }
    if !command_available(&command) {
        return Err(format!(
            "native ACP transport requested, but command '{}' was not found on PATH",
            command
        ));
    }

    let cwd = grant
        .allowed_cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let cwd = absolutize_cwd(&cwd);
    let session_identity_cwd = native_acp_session_identity_cwd(grant, &cwd)?;
    let mode = if native.is_some() {
        NativeAcpRunMode::Session
    } else {
        resolve_native_acp_run_mode()?
    };
    let permission_label = if let Some(native) = native {
        if native.writable {
            "server-workspace-write"
        } else {
            "server-read-only"
        }
    } else {
        native_acp_permission_label(resolve_permission_profile(grant)?)?
    };
    let session = if mode == NativeAcpRunMode::Session {
        Some(resolve_native_acp_session(request, assignment)?)
    } else {
        None
    };
    let session_key = native_acp_session_key(
        agent,
        &command,
        &args,
        &session_identity_cwd,
        session.as_ref(),
    );
    let (session_record_path, session_distill_path) = if mode == NativeAcpRunMode::Session {
        let record_id = crate::utils::stable_hash(
            &serde_json::to_string(&session_key)
                .map_err(|err| format!("serialize native ACP session key: {err}"))?,
        );
        let base = home.join("sessions").join("acp");
        (
            Some(base.join(format!("{record_id}.json"))),
            Some(base.join(format!("{record_id}.md"))),
        )
    } else {
        (None, None)
    };

    let session_name = session.as_ref().map(|session| session.name.clone());
    let session_source = session.as_ref().map(|session| session.source);
    let metadata = json!({
        "execution_backend": "acp_native",
        "profile_contract": native,
        "filesystem_confinement": native.map(|_| tachi_dispatch::native_sandbox_provider()),
        "agent": agent,
        "command": command,
        "args": args,
        "command_source": command_source,
        "mode": mode.as_str(),
        "session": session_name,
        "session_source": session_source,
        "session_key": session_key,
        "session_record": session_record_path.as_ref().map(|path| path.to_string_lossy().to_string()),
        "session_distill": session_distill_path.as_ref().map(|path| path.to_string_lossy().to_string()),
        "cwd": cwd.to_string_lossy(),
        "permissions": permission_label,
        "client_capabilities": {
            "fs": {
                "readTextFile": false,
                "writeTextFile": false
            },
            "terminal": false
        },
        "raw_stream_file": ACP_STREAM_FILE,
    });

    Ok(NativeAcpRunSpec {
        #[cfg(any(unix, windows))]
        approval: None,
        mcp_servers: Vec::new(),
        managed: false,
        sandbox_cwd: if cwd == Path::new(".") {
            None
        } else {
            Some(cwd.clone())
        },
        sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
        command,
        args,
        cwd,
        cwd_authority: None,
        prompt: prompt.to_string(),
        mode,
        permission_label: permission_label.to_string(),
        session,
        session_record_path,
        session_distill_path,
        metadata,
        env: HashMap::new(),
        env_remove: std::collections::HashSet::new(),
    })
}

impl NativeAcpRunMode {
    fn as_str(self) -> &'static str {
        match self {
            NativeAcpRunMode::OneShot => "oneshot",
            NativeAcpRunMode::Session => "session",
        }
    }
}

fn resolve_native_acp_command(
    command: &[String],
    agent: &str,
) -> Result<(String, Vec<String>, &'static str), String> {
    if agent == "custom" && !command.is_empty() {
        let adapter_command = command[0].trim().to_string();
        let args = command[1..].to_vec();
        if adapter_command.is_empty() {
            return Err("agent='custom' native ACP command cannot be empty".to_string());
        }
        return Ok((adapter_command, args, "dispatch.command"));
    }

    let command = std::env::var("TACHI_ACP_NATIVE_COMMAND")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "harness_transport='acp-native' requires TACHI_ACP_NATIVE_COMMAND, or agent='custom' with a command array naming an ACP stdio adapter"
                .to_string()
        })?;
    Ok((command, env_args("TACHI_ACP_NATIVE_ARGS"), "env"))
}

fn resolve_native_acp_run_mode() -> Result<NativeAcpRunMode, String> {
    let raw = std::env::var("TACHI_ACP_NATIVE_RUN_MODE")
        .ok()
        .or_else(|| std::env::var("TACHI_ACP_RUN_MODE").ok())
        .unwrap_or_else(|| "session".to_string());
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "session" | "persistent" | "named" => Ok(NativeAcpRunMode::Session),
        "exec" | "oneshot" | "one-shot" | "one_shot" => Ok(NativeAcpRunMode::OneShot),
        other => Err(format!(
            "unsupported native ACP run mode '{other}'. Use TACHI_ACP_NATIVE_RUN_MODE=session or oneshot."
        )),
    }
}

fn native_acp_permission_label(profile: &str) -> Result<&'static str, String> {
    match profile {
        "default" => Ok("approve-reads"),
        "allowlist" => Err(
            "permission_profile 'allowlist' is not supported by native ACP yet; use default read-approved posture."
                .to_string(),
        ),
        "full" => Err(
            "permission_profile 'full' is not supported by native ACP; Tachi does not map ACP to approve-all yet."
                .to_string(),
        ),
        other => Err(format!(
            "unsupported permission_profile '{other}' for native ACP backend"
        )),
    }
}

fn env_args(name: &str) -> Vec<String> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .split_whitespace()
                .filter(|arg| !arg.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn command_available(command: &str) -> bool {
    let path = Path::new(command);
    if path.components().count() > 1 {
        return path.exists();
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(command).is_file())
}

fn absolutize_cwd(cwd: &Path) -> PathBuf {
    if cwd == Path::new(".") {
        // Managed postflight dispatches deliberately use descriptor-relative
        // cwd. Resolving this in the daemon would reopen the wrong authority;
        // the adapter is fchdir-bound before it receives the ACP request.
        return PathBuf::from(".");
    }
    if cwd.is_absolute() {
        return cwd.to_path_buf();
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(cwd)
}

fn native_acp_session_identity_cwd(
    grant: &ExecutionGrant,
    wire_cwd: &Path,
) -> Result<PathBuf, String> {
    if wire_cwd != Path::new(".") {
        return Ok(wire_cwd.to_path_buf());
    }
    let env_id = grant
        .env_id
        .as_deref()
        .map(str::trim)
        .filter(|env_id| !env_id.is_empty())
        .ok_or_else(|| {
            "descriptor-relative native ACP cwd requires an admitted env_id for session isolation"
                .to_string()
        })?;
    Ok(PathBuf::from(format!(".tachi-exec-env/{env_id}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_relative_cwd_is_not_resolved_in_the_daemon() {
        assert_eq!(absolutize_cwd(Path::new(".")), PathBuf::from("."));
    }

    #[test]
    fn descriptor_relative_sessions_are_partitioned_by_admitted_env() {
        let (_, _, mut first, _) = test_owners(None);
        first.allowed_cwd = Some(PathBuf::from("."));
        first.env_id = Some("env-first".to_string());
        let mut second = first.clone();
        second.env_id = Some("env-second".to_string());

        let first_identity = native_acp_session_identity_cwd(&first, Path::new(".")).unwrap();
        let second_identity = native_acp_session_identity_cwd(&second, Path::new(".")).unwrap();
        assert_ne!(first_identity, second_identity);
        assert_eq!(first_identity, PathBuf::from(".tachi-exec-env/env-first"));
    }
    fn test_owners(
        sandbox: Option<&str>,
    ) -> (
        tachi_params::StaffAssignmentRequest,
        tachi_params::ResolvedStaffAssignment,
        tachi_params::ExecutionGrant,
        Vec<String>,
    ) {
        let request = serde_json::from_value(serde_json::json!({
            "task": "noop",
            "staffing_reason": "explicit_user_request",
        }))
        .expect("explicit native ACP request");
        let assignment = tachi_params::ResolvedStaffAssignment {
            assignment_id: "test-assignment".to_string(),
            staffing_reason: tachi_params::TachiDispatchReason::ExplicitUserRequest,
            selected_worker: "custom".to_string(),
            selected_profile: None,
            selected_backend: "custom".to_string(),
            selected_model: None,
            execution_level: None,
            recommendation_ref: None,
            host_adapter: None,
            evidence_required: Vec::new(),
            fallback_chain: Vec::new(),
            route_explanation: Vec::new(),
            identity_receipt: serde_json::Value::Null,
        };
        let grant = tachi_params::ExecutionGrant {
            grant_id: "test-grant".to_string(),
            env_id: None,
            unmanaged_cwd_allowed: false,
            allowed_cwd: Some("/tmp/project".into()),
            credential_profiles: Vec::new(),
            mcp_access: None,
            allowed_tools: Vec::new(),
            permission_profile: None,
            sandbox: sandbox.map(str::to_string),
            max_turns: None,
            timeout_secs: 5,
        };
        (request, assignment, grant, vec!["python3".to_string()])
    }

    fn build_spec(
        request: &tachi_params::StaffAssignmentRequest,
        assignment: &tachi_params::ResolvedStaffAssignment,
        grant: &tachi_params::ExecutionGrant,
        command: &[String],
        prompt: &str,
    ) -> Result<NativeAcpRunSpec, String> {
        build_native_acp_run_spec(
            Path::new("/tmp/tachi-home-test"),
            request,
            assignment,
            grant,
            command,
            prompt,
        )
    }

    #[test]
    fn native_acp_fails_closed_on_sandbox_request() {
        // Native ACP has no `--sandbox`-equivalent knob; a caller-supplied
        // sandbox request must fail closed with a receipt naming the backend
        // and requested level, never be silently dropped (#894 S0).
        let (request, assignment, grant, command) = test_owners(Some("workspace-write"));

        let err = build_spec(&request, &assignment, &grant, &command, "hello")
            .expect_err("native ACP has no sandbox concept and must fail closed");
        assert!(
            err.contains("acp-native") && err.contains("workspace-write"),
            "receipt must name backend + requested level: {err}"
        );
        assert!(err.contains("fail-closed"), "{err}");
    }

    #[test]
    fn native_acp_builds_spec_without_sandbox() {
        let (request, assignment, grant, command) = test_owners(None);
        let spec = build_spec(&request, &assignment, &grant, &command, "hello")
            .expect("no sandbox requested should build cleanly");
        assert_eq!(spec.command, "python3");
    }

    #[test]
    fn opencode_native_spec_accepts_allowlisted_model_override_while_codex_stays_fixed() {
        let _guard = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _adapters = crate::test_support::NativeAdapterFixture::new();
        let home = tempfile::tempdir().expect("temp home");
        let (request, mut assignment, mut grant, _) = test_owners(Some("read-only"));
        grant.env_id = Some("env-opencode".to_string());
        grant.max_turns = Some(4);
        grant.timeout_secs = 1200;

        assignment.selected_backend = "opencode".to_string();
        assignment.selected_worker = "opencode".to_string();
        assignment.selected_profile = Some("opencode_review".to_string());
        assignment.selected_model = Some("deepseek/deepseek-v4-pro".to_string());

        let rejected =
            build_native_acp_run_spec(home.path(), &request, &assignment, &grant, &[], "review")
                .expect_err("default openai-only allowlist must reject deepseek");
        assert!(rejected.contains("fixed profile model"), "{rejected}");

        let staff_json = home.path().join("staff.json");
        std::fs::write(
            &staff_json,
            r#"{"opencode":{"providers":["openai","deepseek"]}}"#,
        )
        .expect("write staff.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staff_json, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600 staff.json");
        }

        let spec =
            build_native_acp_run_spec(home.path(), &request, &assignment, &grant, &[], "review")
                .expect("opencode_review should accept allowlisted provider/model override");
        assert_eq!(spec.command, "opencode");

        assignment.selected_backend = "codex".to_string();
        assignment.selected_worker = "codex".to_string();
        assignment.selected_profile = Some("codex_sol_review".to_string());
        assignment.selected_model = Some("gpt-6-astra".to_string());

        let err =
            build_native_acp_run_spec(home.path(), &request, &assignment, &grant, &[], "review")
                .expect_err("codex profile must still reject non-profile model");
        assert!(err.contains("fixed profile model"), "{err}");
    }
}
