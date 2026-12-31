use super::{
    atty_stdout, count_matching_entries, open_cli_store, print_pretty_json, setup_wizard,
    SetupItem, SetupReport, SETUP_API_KEYS,
};
use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};

fn find_path_binary(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn inspect_antigravity_mcp_binding(home: &Path) -> Option<(bool, String, Option<String>)> {
    use super::antigravity_mcp::{active_config_path, classify, read, McpBindingState};

    let active_path = active_config_path(home)?;
    let gap = |label: &str, next_step: String| {
        Some((
            true,
            format!(
                "antigravity-mcp-binding: {label} ({})",
                active_path.display()
            ),
            Some(next_step),
        ))
    };

    let raw = match read(&active_path) {
        Ok(raw) => raw,
        Err(_) => {
            return gap(
                "unreadable",
                format!(
                    "Inspect unreadable Antigravity MCP config at {}",
                    active_path.display()
                ),
            );
        }
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            return gap(
                "invalid JSON",
                format!(
                    "Repair malformed JSON in Antigravity MCP config at {}",
                    active_path.display()
                ),
            );
        }
    };
    match classify(&parsed).state {
        // Nothing to bind: an absent or switched-off entry is not a gap.
        McpBindingState::MissingEntry | McpBindingState::Disabled => None,
        McpBindingState::WorkspaceBound => Some((
            false,
            format!(
                "antigravity-mcp-binding: workspace-bound ({})",
                active_path.display()
            ),
            None,
        )),
        McpBindingState::IdentityOnly => Some((
            false,
            format!(
                "antigravity-mcp-binding: dynamic per-call admission only (missing x-tachi-workspace-root in {}; sessions start unbound until calls pass project=<repo path>)",
                active_path.display()
            ),
            None,
        )),
        McpBindingState::UnexpandedPlaceholder => gap(
            "unexpanded x-tachi-workspace-root placeholder",
            format!(
                "Replace the unexpanded X-Tachi-Workspace-Root placeholder in {} with a literal absolute workspace path (or configure `--agent-identity antigravity` via `tachi mcp install --agent antigravity --config-scope user --agent-identity antigravity --apply`)",
                active_path.display()
            ),
        ),
        McpBindingState::Unbound => gap(
            "missing x-tachi-workspace-root and x-tachi-agent-identity",
            format!(
                "Bind Antigravity MCP in {}: run `tachi mcp install --agent antigravity --config-scope user --workspace-root <repo> --apply` (single repo) or `tachi mcp install --agent antigravity --config-scope user --agent-identity antigravity --apply` (multi-repo per-call admission)",
                active_path.display()
            ),
        ),
    }
}

fn inspect_reiclaw_surface(app_home: &Path) -> Option<(bool, String, Option<String>)> {
    use std::fs::symlink_metadata;
    use std::io::ErrorKind;

    let dir = app_home.join("inference");
    let enrolled = crate::history::load_activity_config(app_home)
        .ok()
        .is_some_and(|config| config.client_tokens.contains_key("reiclaw"));
    let activity_token = if enrolled { "enrolled" } else { "absent" };
    match symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == ErrorKind::NotFound && !enrolled => return None,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        _ => {
            return Some((
                true,
                format!("reiclaw: invalid inference directory, activity_token={activity_token}"),
                Some(format!(
                    "Check that {} is a private directory (0700)",
                    dir.display()
                )),
            ));
        }
    }
    let paused = !matches!(
        symlink_metadata(dir.join("paused")),
        Err(err) if err.kind() == ErrorKind::NotFound
    );
    #[cfg(unix)]
    let socket = {
        use super::broker_inference::{probe_unix_socket_nonblocking, UnixSocketProbe};
        use std::os::unix::fs::FileTypeExt;
        let path = dir.join("v1.sock");
        match symlink_metadata(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => "missing",
            Err(_) => "unreadable",
            Ok(meta) if !meta.file_type().is_socket() => "non-socket",
            Ok(_) => match probe_unix_socket_nonblocking(&path) {
                UnixSocketProbe::Listening | UnixSocketProbe::Busy => "listening",
                UnixSocketProbe::Refused => "stale",
                UnixSocketProbe::Other(_) => "unreachable",
            },
        }
    };
    #[cfg(not(unix))]
    let socket = "unsupported";
    let next_step = match socket {
        "listening" => None,
        "missing" | "stale" => Some(
            "If ReiClaw inference is intended, start or restart Tachi with `--daemon --inference-broker`".to_owned(),
        ),
        "unsupported" => Some("Run the ReiClaw inference broker on a Unix host".to_owned()),
        _ => Some(format!(
            "Inspect {} and its ownership before restarting the ReiClaw broker",
            dir.join("v1.sock").display()
        )),
    };
    Some((
        next_step.is_some(),
        format!("reiclaw: v1.sock={socket}, paused={paused}, activity_token={activity_token}"),
        next_step,
    ))
}

fn agent_config_paths(home: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("amp", home.join(".config/amp/settings.json")),
        (
            "amp-macos",
            home.join("Library/Application Support/Amp/settings.json"),
        ),
        ("claude-code", home.join(".claude").join(".mcp.json")),
        (
            "claude-desktop",
            home.join("Library/Application Support/Claude/claude_desktop_config.json"),
        ),
        ("cursor", home.join(".cursor").join("mcp.json")),
        ("gemini", home.join(".gemini").join("mcp.json")),
        (
            "gemini-settings",
            home.join(".gemini").join("settings.json"),
        ),
        (
            "gemini-config",
            home.join(".gemini").join("config").join("mcp_config.json"),
        ),
        (
            "antigravity",
            home.join(".gemini")
                .join("antigravity")
                .join("mcp_config.json"),
        ),
        (
            "antigravity-ide",
            home.join(".gemini")
                .join("antigravity-ide")
                .join("mcp_config.json"),
        ),
        ("codex", home.join(".codex").join("config.toml")),
        ("opencode", home.join(".config/opencode/opencode.json")),
        ("openclaw", home.join(".openclaw").join("openclaw.json")),
    ]
}

fn build_cli_binary_item() -> SetupItem {
    let current_exe = std::env::current_exe().ok();
    let path_tachi = find_path_binary("tachi");

    let current_display = current_exe
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let path_display = path_tachi
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "not found on PATH".to_string());

    let same_binary = current_exe
        .as_ref()
        .zip(path_tachi.as_ref())
        .map(|(current, path)| canonical_or_original(current) == canonical_or_original(path))
        .unwrap_or(false);

    let mut details = vec![
        format!("running binary: {current_display}"),
        format!("PATH tachi: {path_display}"),
    ];

    let (status, state_detail) = match (&current_exe, &path_tachi, same_binary) {
        (_, Some(_), true) => ("ready", "PATH tachi resolves to this binary".to_string()),
        (Some(current), Some(path), false) => (
            "needs_attention",
            format!(
                "PATH tachi differs from this binary; refresh {} or invoke {} directly",
                path.display(),
                current.display()
            ),
        ),
        (Some(current), None, _) => (
            "needs_attention",
            format!(
                "no tachi binary found on PATH; install or symlink {}",
                current.display()
            ),
        ),
        (None, Some(_), _) => (
            "needs_attention",
            "could not resolve the running binary for PATH comparison".to_string(),
        ),
        (None, None, _) => (
            "needs_attention",
            "could not resolve the running binary and no tachi binary was found on PATH"
                .to_string(),
        ),
    };
    details.push(state_detail);

    SetupItem {
        id: "cli_binary".to_string(),
        label: "CLI Binary".to_string(),
        status: status.to_string(),
        details,
    }
}

pub(crate) fn build_setup_report(
    home: &Path,
    app_home: &Path,
    operator_config_home: &Path,
    global_db_path: &PathBuf,
    project_db_path: Option<&PathBuf>,
    git_root: Option<&PathBuf>,
    env_vars: &HashMap<String, String>,
) -> Result<SetupReport, Box<dyn Error>> {
    // The daemon's configuration is read from, and written to, the operator's
    // home, which is not the app home when that was found in a checkout.
    let config_env_path = operator_config_home.join("config.env");

    let api_key_details = SETUP_API_KEYS
        .iter()
        .map(|entry| {
            let status = if env_vars
                .get(entry.key)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
            {
                "configured"
            } else if entry.deprecated {
                "deprecated-unset"
            } else {
                "missing"
            };
            format!("{}: {} ({})", entry.key, status, entry.label)
        })
        .collect::<Vec<_>>();
    let configured_api_keys = api_key_details
        .iter()
        .filter(|detail| detail.contains(": configured "))
        .count();

    let skill_roots = vec![
        ("tachi", app_home.join("skills"), "SKILL.md"),
        ("claude", home.join(".claude").join("skills"), "SKILL.md"),
        ("codex", home.join(".codex").join("skills"), "SKILL.md"),
        ("gemini", home.join(".gemini").join("skills"), "SKILL.md"),
        ("cursor", home.join(".cursor").join("rules"), ".mdc"),
        (
            "openclaw",
            home.join(".openclaw").join("plugins"),
            "tachi-projection.json",
        ),
    ];
    let mut discovered_skill_entries = 0usize;
    let skill_details = skill_roots
        .into_iter()
        .map(|(label, root, marker)| {
            let count = if marker.starts_with('.') {
                count_matching_entries(&root, &|path| {
                    path.is_file()
                        && path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| format!(".{ext}") == marker)
                            .unwrap_or(false)
                })
            } else {
                count_matching_entries(&root, &|path| {
                    (path.is_dir() && path.join(marker).exists())
                        || path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .map(|name| name == marker)
                            .unwrap_or(false)
                })
            };
            discovered_skill_entries += count;
            format!("{label}: {count} entries at {}", root.display())
        })
        .collect::<Vec<_>>();

    let agent_configs = agent_config_paths(home);
    let detected_agents = agent_configs
        .iter()
        .filter(|(_, path)| path.exists())
        .count();
    let mut agent_details = agent_configs
        .iter()
        .map(|(label, path)| {
            format!(
                "{label}: {} ({})",
                if path.exists() { "detected" } else { "missing" },
                path.display()
            )
        })
        .collect::<Vec<_>>();
    let mut agents_need_attention = false;
    let mut agent_next_steps = Vec::new();
    for (needs_attention, detail, next_step) in [
        inspect_antigravity_mcp_binding(home),
        inspect_reiclaw_surface(app_home),
    ]
    .into_iter()
    .flatten()
    {
        agents_need_attention |= needs_attention;
        agent_next_steps.extend(next_step);
        agent_details.push(detail);
    }

    let pipeline_enabled = env_vars
        .get("ENABLE_PIPELINE")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let pipeline_details = vec![format!(
        "ENABLE_PIPELINE={} (config: {})",
        if pipeline_enabled { "true" } else { "false" },
        config_env_path.display()
    )];

    let (vault_status, mut vault_details) = if global_db_path.exists() {
        let store = open_cli_store(global_db_path)?;
        let initialized = store.vault_get_config()?.is_some();
        let entry_count = if initialized {
            Some(store.vault_count_entries()?)
        } else {
            None
        };
        (
            if initialized { "configured" } else { "missing" }.to_string(),
            vec![
                format!("global db: {}", global_db_path.display()),
                format!(
                    "vault: {}",
                    if initialized {
                        format!("initialized ({} secrets)", entry_count.unwrap_or(0))
                    } else {
                        "not initialized".to_string()
                    }
                ),
            ],
        )
    } else {
        (
            "missing".to_string(),
            vec![
                format!("global db: {} (not created yet)", global_db_path.display()),
                "vault: not initialized".to_string(),
            ],
        )
    };
    if let Some(project_db_path) = project_db_path {
        vault_details.push(format!("project db: {}", project_db_path.display()));
    }
    let vault_initialized = vault_status == "configured";

    let items = vec![
        build_cli_binary_item(),
        SetupItem {
            id: "api_keys".to_string(),
            label: "1/5 API Keys".to_string(),
            status: if configured_api_keys >= 2 {
                "ready".to_string()
            } else {
                "needs_attention".to_string()
            },
            details: api_key_details,
        },
        SetupItem {
            id: "skills".to_string(),
            label: "2/5 Skills".to_string(),
            status: if discovered_skill_entries > 0 {
                "ready".to_string()
            } else {
                "needs_attention".to_string()
            },
            details: skill_details,
        },
        SetupItem {
            id: "agents".to_string(),
            label: "3/5 Agents".to_string(),
            status: if detected_agents > 0 && !agents_need_attention {
                "ready".to_string()
            } else {
                "needs_attention".to_string()
            },
            details: agent_details,
        },
        SetupItem {
            id: "pipeline".to_string(),
            label: "4/5 Pipeline".to_string(),
            status: if pipeline_enabled {
                "ready".to_string()
            } else {
                "needs_attention".to_string()
            },
            details: pipeline_details,
        },
        SetupItem {
            id: "vault".to_string(),
            label: "5/5 Vault".to_string(),
            status: vault_status,
            details: vault_details,
        },
    ];

    let mut next_steps = Vec::new();
    if !vault_initialized {
        // Vault not set up yet: steer the user to create it and import keys (this
        // also fires when keys are already present-but-plaintext, so they get
        // migrated into the encrypted vault rather than left in config.env).
        next_steps.push(format!(
            "Initialize the encrypted vault and import your API keys: run `tachi vault setup-keys` \
             (creates the vault), then reference them in {} as `KEY=vault:KEY` aliases instead of \
             plaintext values",
            config_env_path.display()
        ));
    } else if configured_api_keys < 2 {
        next_steps.push(format!(
            "Add missing API keys to the encrypted vault (`tachi vault setup-keys`), then reference \
             them in {} as `KEY=vault:KEY` aliases instead of plaintext values",
            config_env_path.display()
        ));
    }
    if items
        .iter()
        .find(|item| item.id == "cli_binary")
        .map(|item| item.status != "ready")
        .unwrap_or(true)
    {
        next_steps.push(
            "Refresh the `tachi` binary on PATH, or invoke the reported running binary directly"
                .to_string(),
        );
    }
    if discovered_skill_entries == 0 {
        next_steps.push(
            "Scan or project skills into ~/.tachi/skills or a supported agent directory"
                .to_string(),
        );
    }
    if detected_agents == 0 {
        next_steps.push(
            "Configure at least one MCP client (Claude, Cursor, Gemini, Codex, OpenClaw, or Amp)"
                .to_string(),
        );
    }
    next_steps.extend(agent_next_steps);
    if !pipeline_enabled {
        next_steps.push(format!(
            "Enable the extraction pipeline with ENABLE_PIPELINE=true in {}",
            config_env_path.display()
        ));
    }
    if items
        .iter()
        .find(|item| item.id == "vault")
        .map(|item| item.status != "configured")
        .unwrap_or(true)
    {
        next_steps.push(
            "Initialize the encrypted vault and funnel provider keys into it with \
             `tachi vault setup-keys` (or `tachi vault init` + `tachi vault set NAME`), then use \
             `KEY=vault:KEY` aliases in config.env instead of plaintext keys"
                .to_string(),
        );
    }

    Ok(SetupReport {
        app_home: app_home.display().to_string(),
        config_env_path: config_env_path.display().to_string(),
        global_db_path: global_db_path.display().to_string(),
        project_db_path: project_db_path.map(|path| path.display().to_string()),
        git_root: git_root.map(|path| path.display().to_string()),
        items,
        next_steps,
    })
}

pub(super) fn render_setup_report(report: &SetupReport) -> String {
    let mut lines = vec![
        "tachi setup".to_string(),
        format!("app home: {}", report.app_home),
        format!("config env: {}", report.config_env_path),
        format!("global db: {}", report.global_db_path),
    ];
    if let Some(project_db) = report.project_db_path.as_ref() {
        lines.push(format!("project db: {project_db}"));
    }
    if let Some(git_root) = report.git_root.as_ref() {
        lines.push(format!("git root: {git_root}"));
    }
    lines.push(String::new());

    for item in &report.items {
        let emoji = match item.status.as_str() {
            "ready" | "configured" => "✅",
            _ => "⚠️",
        };
        lines.push(format!("{emoji} {}", item.label));
        for detail in &item.details {
            lines.push(format!("  - {detail}"));
        }
        lines.push(String::new());
    }

    if !report.next_steps.is_empty() {
        lines.push("Next steps:".to_string());
        for step in &report.next_steps {
            lines.push(format!("  - {step}"));
        }
    }

    lines.join("\n")
}

/// Top-level dispatcher for `tachi setup`.
///
/// Routing:
///   * `--json`               → emit machine-readable report (never interactive)
///   * `--non-interactive`    → render the human report and exit
///   * `--interactive`        → always run the 5-step wizard, even without a TTY
///   * default                → wizard when stdout is a TTY, otherwise report
pub(super) async fn run_setup_command(
    json_output: bool,
    interactive: bool,
    non_interactive: bool,
    home: &Path,
    app_home: &Path,
    operator_config_home: Option<&Path>,
    global_db_path: &PathBuf,
    project_db_path: Option<&PathBuf>,
    git_root: Option<&PathBuf>,
) -> Result<(), Box<dyn Error>> {
    // The daemon's configuration is written to the operator's home. Without
    // one there is nowhere to put it.
    let Some(operator_config_home) = operator_config_home else {
        return Err(
            "no home for the daemon's configuration was found, and none was named. Set TACHI_HOME to an absolute path."
                .into(),
        );
    };
    let env_vars = std::env::vars().collect::<HashMap<_, _>>();
    let report = build_setup_report(
        home,
        app_home,
        operator_config_home,
        global_db_path,
        project_db_path,
        git_root,
        &env_vars,
    )?;

    if json_output {
        return print_pretty_json(&serde_json::to_value(&report)?);
    }

    let want_interactive = interactive || (!non_interactive && atty_stdout());

    if !want_interactive {
        println!("{}", render_setup_report(&report));
        return Ok(());
    }

    // Print the report first so the user sees the current state before
    // making decisions inside the wizard.
    println!("{}\n", render_setup_report(&report));

    let config_env_path = operator_config_home.join("config.env");
    let outcome = setup_wizard::run_interactive_wizard(
        home,
        app_home,
        &config_env_path,
        &report,
        &env_vars,
        global_db_path,
    )
    .await?;

    println!();
    for line in outcome.summary_lines(&config_env_path, global_db_path) {
        println!("{line}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::inspect_reiclaw_surface;

    #[test]
    fn reiclaw_unconfigured_is_silent() {
        let home = tempfile::tempdir().unwrap();
        assert!(inspect_reiclaw_surface(home.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reiclaw_listening_and_orphaned_socket_diagnostics() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let dir = home.path().join("inference");
        std::fs::create_dir(&dir).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(dir.join("v1.sock")).unwrap();
        let (attention, detail, step) = inspect_reiclaw_surface(home.path()).unwrap();
        assert!(!attention && step.is_none());
        assert!(detail.contains("v1.sock=listening"));
        assert!(detail.contains("activity_token=absent"));
        drop(listener);
        std::fs::write(dir.join("paused"), []).unwrap();
        let (attention, detail, step) = inspect_reiclaw_surface(home.path()).unwrap();
        assert!(attention && step.is_some());
        assert!(detail.contains("v1.sock=stale"));
        assert!(detail.contains("paused=true"));
    }
}
