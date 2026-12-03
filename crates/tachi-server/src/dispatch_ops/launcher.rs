use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use tachi_dispatch::{
    build_claude_launch, build_codex_launch, build_custom_launch, build_grok_launch,
    build_kimi_launch, DispatchLaunchParams, LaunchCommand,
};
use tachi_params::{ExecutionGrant, ResolvedStaffAssignment};
use tokio::process::Command;

fn launch_params(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
) -> DispatchLaunchParams {
    DispatchLaunchParams {
        cwd: grant
            .allowed_cwd
            .as_ref()
            .map(|cwd| cwd.to_string_lossy().to_string()),
        model: assignment.selected_model.clone(),
        permission_profile: grant.permission_profile.clone(),
        allowed_tools: grant.allowed_tools.clone(),
        max_turns: grant.max_turns,
        sandbox: grant.sandbox.clone(),
        command: command.to_vec(),
    }
}

fn command_from_launch(spec: LaunchCommand) -> Command {
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args);
    cmd.envs(spec.env_vars);
    if let Some(cwd) = spec.current_dir {
        cmd.current_dir(cwd);
    }
    bind_opencode_working_directory(&mut cmd);
    // The daemon's marker describes this process, not the worker. Its provider
    // keys stay inherited: the Vault child-env contract gives them precedence.
    memcore::child_env::withhold_process_marker(cmd.as_std_mut());
    cmd
}

pub(super) fn bind_opencode_working_directory(cmd: &mut Command) {
    if std::path::Path::new(cmd.as_std().get_program()).file_name()
        == Some(std::ffi::OsStr::new("opencode"))
    {
        // OpenCode v2 prefers inherited PWD over process.cwd().
        cmd.env_remove("PWD");
    }
}

pub(super) fn resolve_permission_profile(grant: &ExecutionGrant) -> Result<&str, String> {
    let resolved = tachi_dispatch::resolve_permission_profile(&DispatchLaunchParams {
        cwd: None,
        model: None,
        permission_profile: grant.permission_profile.clone(),
        allowed_tools: grant.allowed_tools.clone(),
        max_turns: grant.max_turns,
        sandbox: grant.sandbox.clone(),
        command: Vec::new(),
    })?;
    Ok(resolved.as_str())
}

pub(super) fn build_claude_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
    mcp_config_path: Option<&PathBuf>,
) -> Result<Command, String> {
    build_claude_launch(
        &launch_params(assignment, grant, command),
        prompt,
        mcp_config_path.map(PathBuf::as_path),
    )
    .map(command_from_launch)
}

pub(super) fn build_codex_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
) -> Result<Command, String> {
    build_codex_launch(&launch_params(assignment, grant, command), prompt).map(command_from_launch)
}

fn inherited_command_env(command: &std::process::Command, name: &str) -> Option<OsString> {
    match command.get_envs().find(|(key, _)| *key == OsStr::new(name)) {
        Some((_, value)) => value.map(OsStr::to_os_string),
        None => std::env::var_os(name),
    }
}

/// Finalize the server's inherited-env Codex command after every admitted env
/// writer. Keep explicit removals: containment wrappers also preserve them.
pub(super) fn finalize_codex_mcp_command(
    worker: &mut Command,
    grant: &ExecutionGrant,
    authority: Option<&memcore::anchored_fs::AnchoredDirectory>,
    config: &Path,
) -> Result<(), String> {
    let mut inventory = std::process::Command::new(worker.as_std().get_program());
    inventory.args(["mcp", "list", "--json"]);
    for (name, value) in worker.as_std().get_envs() {
        match value {
            Some(value) => {
                inventory.env(name, value);
            }
            None => {
                inventory.env_remove(name);
            }
        }
    }

    if let Some(authority) = authority {
        authority
            .anchor_command_cwd(&mut inventory)
            .map_err(|error| format!("pin Codex inventory cwd: {error}"))?;
    } else if let Some(cwd) = grant.allowed_cwd.as_deref() {
        let parent = std::env::current_dir()
            .map_err(|error| format!("resolve Codex launch cwd: {error}"))?;
        let launch_cwd = worker
            .as_std()
            .get_current_dir()
            .map(|path| parent.join(path))
            .unwrap_or_else(|| parent.clone());
        let config_cwd = launch_cwd.join(cwd);
        if !config_cwd.components().eq(launch_cwd.components()) {
            // mcp list uses its process cwd; exec uses -C. Relative executable
            // and home paths cannot safely be interpreted in both directories.
            if inherited_command_env(worker.as_std(), "PATH")
                .is_some_and(|path| std::env::split_paths(&path).any(|entry| !entry.is_absolute()))
            {
                return Err("Codex MCP inspection across an unmanaged cwd requires absolute PATH entries (no empty entries); use absolute paths or a managed workspace".into());
            }
            for name in ["HOME", "CODEX_HOME"] {
                if inherited_command_env(worker.as_std(), name)
                    .is_some_and(|value| !value.is_empty() && !Path::new(&value).is_absolute())
                {
                    return Err(format!("Codex MCP inspection across an unmanaged cwd requires an absolute {name}; use an absolute path or a managed workspace"));
                }
            }
        }
        inventory.current_dir(config_cwd);
    } else if let Some(cwd) = worker.as_std().get_current_dir() {
        inventory.current_dir(cwd);
    }

    tachi_dispatch::apply_codex_mcp_config_with_spawn(
        worker.as_std_mut(),
        &mut inventory,
        config,
        |command| super::credential_handoff::admit(|| command.spawn()),
    )
}

pub(super) fn build_grok_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
    mcp_config_path: Option<&PathBuf>,
) -> Result<Command, String> {
    build_grok_launch(
        &launch_params(assignment, grant, command),
        prompt,
        mcp_config_path.map(PathBuf::as_path),
    )
    .map(command_from_launch)
}

pub(super) fn build_kimi_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
) -> Result<Command, String> {
    build_kimi_launch(&launch_params(assignment, grant, command), prompt).map(command_from_launch)
}

pub(super) fn build_custom_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
) -> Result<Command, String> {
    build_custom_launch(&launch_params(assignment, grant, command), prompt).map(command_from_launch)
}

/// `agent='opencode'` shares its launch mechanics with `agent='custom'` (both
/// resolve to `build_custom_launch`), but that launcher has no notion of which
/// alias the caller actually used, so its errors are written in `custom`
/// vocabulary. That's fine when the caller said `custom`; it's an abstraction
/// leak when the caller said `opencode` (#1174) — `opencode` is a host adapter,
/// not a launchable backend on its own, and the caller needs pointing at the
/// profiles that resolve to it, not at an internal backend name they never
/// typed. Check the one precondition that trips this in practice (missing
/// `command`) before delegating, so the error stays in the caller's own words.
pub(super) fn build_opencode_command(
    assignment: &ResolvedStaffAssignment,
    grant: &ExecutionGrant,
    command: &[String],
    prompt: &str,
) -> Result<Command, String> {
    if command.is_empty() {
        return Err(opencode_missing_command_error());
    }
    build_custom_command(assignment, grant, command, prompt)
}

fn opencode_missing_command_error() -> String {
    let profiles: Vec<&str> = tachi_dispatch::DISPATCH_PROFILES
        .iter()
        .filter(|profile| tachi_dispatch::profile_uses_opencode_adapter(profile))
        .map(|profile| profile.name)
        .collect();
    format!(
        "agent='opencode' cannot be dispatched directly: opencode is a host adapter, not a launchable backend. Use profile dispatch instead (available: {}).",
        profiles.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_params::TachiDispatchParams;

    #[test]
    fn launch_environment_reaches_the_actual_subprocess_command() {
        let mut launch = build_codex_launch(&DispatchLaunchParams::default(), "task")
            .expect("Codex command without MCP inspection");
        launch
            .env_vars
            .insert("TACHI_CODEX_MCP_TEST_0_0".into(), "private-header".into());
        let command = command_from_launch(launch);
        assert!(command.as_std().get_envs().any(|(key, value)| {
            key == "TACHI_CODEX_MCP_TEST_0_0"
                && value == Some(std::ffi::OsStr::new("private-header"))
        }));
        assert!(!command
            .as_std()
            .get_args()
            .any(|value| value == "private-header"));
    }

    fn owners(
        backend: &str,
        model: Option<&str>,
        cwd: Option<&str>,
        permission_profile: Option<&str>,
        allowed_tools: &[&str],
        sandbox: Option<&str>,
        max_turns: Option<u32>,
    ) -> (
        tachi_params::ResolvedStaffAssignment,
        tachi_params::ExecutionGrant,
    ) {
        let backend = backend.to_string();
        (
            tachi_params::ResolvedStaffAssignment {
                assignment_id: "test-assignment".to_string(),
                staffing_reason: tachi_params::TachiDispatchReason::ExplicitUserRequest,
                selected_worker: backend.clone(),
                selected_profile: None,
                selected_backend: backend,
                selected_model: model.map(str::to_string),
                execution_level: None,
                recommendation_ref: None,
                host_adapter: None,
                evidence_required: Vec::new(),
                fallback_chain: Vec::new(),
                route_explanation: Vec::new(),
                identity_receipt: serde_json::Value::Null,
            },
            tachi_params::ExecutionGrant {
                grant_id: "test-grant".to_string(),
                env_id: None,
                unmanaged_cwd_allowed: false,
                allowed_cwd: cwd.map(Into::into),
                credential_profiles: Vec::new(),
                mcp_access: None,
                allowed_tools: allowed_tools
                    .iter()
                    .map(|tool| (*tool).to_string())
                    .collect(),
                permission_profile: permission_profile.map(str::to_string),
                sandbox: sandbox.map(str::to_string),
                max_turns,
                timeout_secs: 5,
            },
        )
    }

    fn dispatch_params(agent: &str) -> TachiDispatchParams {
        TachiDispatchParams {
            staffing_reason: tachi_params::TachiDispatchReason::ExplicitUserRequest,
            agent: Some(agent.to_string()),
            profile: None,
            task: "noop".to_string(),
            execution_level: None,
            cwd: None,
            env_id: None,
            unmanaged_cwd: None,
            skills: Vec::new(),
            context_query: None,
            model: None,
            timeout_secs: 5,
            permission_profile: None,
            allowed_tools: Vec::new(),
            completion_predicate: None,
            max_turns: None,
            sandbox: None,
            inject_tachi_mcp: None,
            command: Vec::new(),
            harness_transport: None,
            harness_server_url: None,
            project: None,
            stage: None,
            credential_profiles: Vec::new(),
            issue_ref: None,
            pr_ref: None,
            flow_id: None,
            tool_profile: None,
            mcp_access: None,
            allowed_mcp_servers: Vec::new(),
            verbose: None,
            inject_card: None,
            declared_file_scope: None,
        }
    }

    fn command_args(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect()
    }

    fn removed_names(command: &Command) -> Vec<String> {
        let mut names: Vec<String> = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    // A worker that inherited the marker would act as the daemon and stop
    // forwarding its own writes. The provider keys the daemon was started
    // with stay inherited, as the Vault child-env contract requires.
    #[test]
    fn workers_inherit_ambient_credentials_but_never_the_daemon_marker() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ambient_key = crate::test_support::EnvRestore::set(
            "TACHI_LAUNCH_TEST_WORKER_API_KEY",
            "ambient-copy",
        );
        let (assignment, grant) = owners("codex", None, None, None, &[], None, None);
        let command = build_codex_command(&assignment, &grant, &[], "task").expect("codex command");

        let removed = removed_names(&command);
        assert_eq!(removed, vec!["TACHI_DAEMON".to_string()]);
    }

    #[test]
    fn a_credential_set_for_the_worker_is_not_withheld() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ambient_key = crate::test_support::EnvRestore::set(
            "TACHI_LAUNCH_TEST_WORKER_API_KEY",
            "ambient-copy",
        );
        let mut launch =
            build_codex_launch(&DispatchLaunchParams::default(), "task").expect("codex command");
        launch.env_vars.insert(
            "TACHI_LAUNCH_TEST_WORKER_API_KEY".into(),
            "vault-copy".into(),
        );
        let command = command_from_launch(launch);
        assert!(command.as_std().get_envs().any(|(key, value)| {
            key == "TACHI_LAUNCH_TEST_WORKER_API_KEY"
                && value == Some(std::ffi::OsStr::new("vault-copy"))
        }));
    }

    #[test]
    fn claude_adapter_preserves_allowlist_and_mcp_config_order() {
        let mut params = dispatch_params("claude");
        params.permission_profile = Some("allowlist".to_string());
        params.allowed_tools = vec!["Read".to_string(), "Bash(git status*)".to_string()];
        params.max_turns = Some(3);
        params.model = Some("sonnet".to_string());
        params.cwd = Some("/work/repo".to_string());
        let mcp_path = PathBuf::from("/tmp/tachi-mcp.json");

        let (assignment, grant) = owners(
            "claude",
            Some("sonnet"),
            Some("/work/repo"),
            Some("allowlist"),
            &["Read", "Bash(git status*)"],
            None,
            Some(3),
        );
        let cmd = build_claude_command(
            &assignment,
            &grant,
            &params.command,
            "inspect",
            Some(&mcp_path),
        )
        .expect("claude command");
        let args = command_args(&cmd);

        assert!(args
            .windows(2)
            .any(|pair| pair == ["--allowedTools", "Read"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--allowedTools", "Bash(git status*)"]));
        assert!(args.windows(2).any(|pair| pair == ["--max-turns", "3"]));
        assert!(args.windows(2).any(|pair| pair == ["--model", "sonnet"]));
        let prompt_pos = args.iter().position(|arg| arg == "inspect").unwrap();
        let mcp_pos = args.iter().position(|arg| arg == "--mcp-config").unwrap();
        assert!(
            prompt_pos < mcp_pos,
            "prompt must precede --mcp-config: {args:?}"
        );
        assert_eq!(
            cmd.as_std().get_current_dir(),
            Some(std::path::Path::new("/work/repo"))
        );
    }

    #[test]
    fn codex_adapter_preserves_sandbox_turns_model_and_cwd_arg() {
        let mut params = dispatch_params("codex");
        params.cwd = Some("/work/repo".to_string());
        params.sandbox = Some("read-only".to_string());
        params.max_turns = Some(4);
        params.model = Some("gpt-5-codex".to_string());

        let (assignment, grant) = owners(
            "codex",
            Some("gpt-5-codex"),
            Some("/work/repo"),
            None,
            &[],
            Some("read-only"),
            Some(4),
        );
        let cmd = build_codex_command(&assignment, &grant, &params.command, "fix it")
            .expect("codex command");
        let args = command_args(&cmd);

        assert!(args
            .windows(2)
            .any(|pair| pair == ["--sandbox", "read-only"]));
        assert!(args.windows(2).any(|pair| pair == ["-c", "max_turns=4"]));
        assert!(args.windows(2).any(|pair| pair == ["-m", "gpt-5-codex"]));
        assert!(args.windows(2).any(|pair| pair == ["-C", "/work/repo"]));
    }

    #[test]
    fn custom_adapter_uses_dispatch_trust_policy() {
        let mut params = dispatch_params("custom");
        params.command = vec![
            "python3".to_string(),
            "-m".to_string(),
            "worker".to_string(),
        ];

        let (assignment, grant) = owners("custom", None, None, None, &[], None, None);
        let cmd = build_custom_command(&assignment, &grant, &params.command, "run task")
            .expect("custom command");
        assert_eq!(command_args(&cmd), vec!["-m", "worker", "run task"]);

        params.command = vec!["/tmp/python3".to_string()];
        let (assignment, grant) = owners("custom", None, None, None, &[], None, None);
        assert!(
            build_custom_command(&assignment, &grant, &params.command, "run task").is_err(),
            "trusted basenames should not bless untrusted paths"
        );
    }

    /// #1174: `agent='opencode'` with no `command` must not leak the internal
    /// `custom` backend name it happens to share launch mechanics with — the
    /// error must speak the caller's own vocabulary and point at profile
    /// dispatch, with the profile list sourced live from the registry (not
    /// hardcoded), so it can't drift from what `DISPATCH_PROFILES` actually has.
    #[test]
    fn opencode_agent_missing_command_keeps_user_vocabulary_and_points_at_profiles() {
        let params = dispatch_params("opencode");
        let (assignment, grant) = owners("opencode", None, None, None, &[], None, None);
        let err = build_opencode_command(&assignment, &grant, &params.command, "run task")
            .expect_err("agent='opencode' with no command must fail");

        assert!(
            err.contains("agent='opencode'"),
            "error must keep the caller's own vocabulary, got: {err}"
        );
        assert!(
            !err.contains("custom"),
            "error must not leak the internal 'custom' backend name, got: {err}"
        );
        assert!(
            err.to_ascii_lowercase().contains("profile"),
            "error must point the caller at profile dispatch, got: {err}"
        );

        let expected_profiles: Vec<&str> = tachi_dispatch::DISPATCH_PROFILES
            .iter()
            .filter(|profile| tachi_dispatch::profile_uses_opencode_adapter(profile))
            .map(|profile| profile.name)
            .collect();
        assert!(
            !expected_profiles.is_empty(),
            "registry must have at least one opencode-adapter profile for this test to be meaningful"
        );
        for name in expected_profiles {
            assert!(
                err.contains(name),
                "error must list opencode-adapter profile '{name}' (dynamic from registry), got: {err}"
            );
        }
    }

    /// A non-empty `command` still delegates to the normal custom/opencode
    /// launch path untouched.
    #[test]
    fn opencode_agent_with_command_delegates_to_custom_launch() {
        let mut params = dispatch_params("opencode");
        params.command = vec!["opencode".to_string(), "run".to_string()];

        let (assignment, grant) = owners("opencode", None, None, None, &[], None, None);
        let cmd = build_opencode_command(&assignment, &grant, &params.command, "run task")
            .expect("opencode command");
        assert_eq!(command_args(&cmd), vec!["run", "run task"]);
    }

    #[test]
    fn retained_opencode_cli_launcher_does_not_relax_permissions() {
        let model = "operator-fixture-model";
        let command = vec![
            "opencode".into(),
            "--standalone".into(),
            "run".into(),
            "--model".into(),
            model.into(),
        ];
        let (assignment, mut grant) = owners(
            "opencode",
            Some(model),
            Some("/work/synthetic"),
            None,
            &[],
            None,
            None,
        );
        let prompt = "A task with spaces\nand a second line";
        let cmd = build_opencode_command(&assignment, &grant, &command, prompt)
            .expect("launch retained operator command");
        assert_eq!(cmd.as_std().get_program(), "opencode");
        assert_eq!(
            command_args(&cmd),
            vec!["--standalone", "run", "--model", model, prompt,]
        );
        assert_eq!(
            cmd.as_std().get_current_dir(),
            Some(std::path::Path::new("/work/synthetic"))
        );

        assert!(cmd
            .as_std()
            .get_envs()
            .any(|(key, value)| key == "PWD" && value.is_none()));

        grant.sandbox = Some("read-only".to_string());
        assert!(build_opencode_command(&assignment, &grant, &command, prompt).is_err());
        grant.sandbox = None;
        grant.permission_profile = Some("full".to_string());
        assert!(build_opencode_command(&assignment, &grant, &command, prompt).is_err());
    }

    #[test]
    fn p3_cross_backend_launchers_use_frozen_typed_owners_not_poisoned_legacy_params() {
        let (claude_assignment, claude_grant) = owners(
            "claude",
            Some("typed-claude"),
            Some("/typed/claude"),
            Some("allowlist"),
            &["Read"],
            None,
            None,
        );
        let claude_args = command_args(
            &build_claude_command(&claude_assignment, &claude_grant, &[], "task", None)
                .expect("typed claude launch"),
        );
        assert!(claude_args
            .windows(2)
            .any(|pair| pair == ["--model", "typed-claude"]));
        assert!(claude_args
            .windows(2)
            .any(|pair| pair == ["--allowedTools", "Read"]));

        let (codex_assignment, codex_grant) = owners(
            "codex",
            Some("typed-codex"),
            Some("/typed/codex"),
            None,
            &[],
            Some("read-only"),
            Some(3),
        );
        let codex_args = command_args(
            &build_codex_command(&codex_assignment, &codex_grant, &[], "task")
                .expect("typed codex launch"),
        );
        assert!(codex_args
            .windows(2)
            .any(|pair| pair == ["-m", "typed-codex"]));
        assert!(codex_args
            .windows(2)
            .any(|pair| pair == ["-C", "/typed/codex"]));
        assert!(codex_args
            .windows(2)
            .any(|pair| pair == ["--sandbox", "read-only"]));
        assert!(codex_args
            .windows(2)
            .any(|pair| pair == ["-c", "max_turns=3"]));

        let private_command = vec![
            "python3".to_string(),
            "-m".to_string(),
            "typed_worker".to_string(),
        ];
        let (custom_assignment, custom_grant) = owners("custom", None, None, None, &[], None, None);
        let custom_args = command_args(
            &build_custom_command(&custom_assignment, &custom_grant, &private_command, "task")
                .expect("private adapter command remains authoritative"),
        );
        assert_eq!(custom_args, vec!["-m", "typed_worker", "task"]);
    }
}
