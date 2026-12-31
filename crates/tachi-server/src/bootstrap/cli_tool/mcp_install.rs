//! Native `tachi mcp install` subcommand for configuring supported MCP hosts
//! against the resident Streamable HTTP daemon without Python or a repo checkout.

use jiff::Timestamp;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use tachi_bootstrap::cli::{McpInstallAgent, McpInstallArgs, McpInstallScope, McpInstallTransport};
use url::Url;

const SERVER_KEY: &str = "tachi";

const RETIRED_JSON_KEYS: &[&str] = &[
    "command",
    "args",
    "env",
    "cwd",
    "type",
    "url",
    "httpUrl",
    "serverUrl",
    "headers",
    "headersHelper",
];

const RETIRED_CODEX_KEYS: &[&str] = &[
    "command",
    "args",
    "env",
    "cwd",
    "url",
    "http_headers",
    "bearer_token_env_var",
    "env_http_headers",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ConcreteAgent {
    Antigravity,
    ClaudeCode,
    Codex,
    Cursor,
    GeminiCli,
    Zcode,
}

impl ConcreteAgent {
    const ALL: [Self; 6] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::Codex,
        Self::Cursor,
        Self::GeminiCli,
        Self::Zcode,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::GeminiCli => "gemini-cli",
            Self::Zcode => "zcode",
        }
    }

    fn legacy_keys(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity | Self::GeminiCli => &["memory"],
            Self::ClaudeCode => &["sigil-memory"],
            Self::Codex | Self::Cursor | Self::Zcode => &[],
        }
    }

    fn project_rel_path(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some(".agents/mcp_config.json"),
            Self::ClaudeCode => Some(".mcp.json"),
            Self::Cursor => Some(".cursor/mcp.json"),
            Self::GeminiCli => Some(".gemini/settings.json"),
            Self::Codex | Self::Zcode => None,
        }
    }

    fn user_rel_path(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some(".gemini/config/mcp_config.json"),
            Self::ClaudeCode => Some(".claude.json"),
            Self::Codex => Some(".codex/config.toml"),
            Self::Cursor => Some(".cursor/mcp.json"),
            Self::GeminiCli => Some(".gemini/settings.json"),
            Self::Zcode => None,
        }
    }

    fn inspect_only_user_rel_paths(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &[".gemini/antigravity/mcp_config.json"],
            _ => &[],
        }
    }
}

pub(crate) fn run_mcp_install_command(args: &McpInstallArgs) -> Result<(), Box<dyn Error>> {
    let home = dirs::home_dir().ok_or("cannot determine user home directory")?;
    let cwd = std::env::current_dir()?;
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_mcp_install_with_env(args, &home, &cwd, &mut stdout, &mut stderr)
}

struct InstallContext<'a> {
    args: &'a McpInstallArgs,
    home: &'a Path,
    cwd: &'a Path,
    select_all: bool,
    remove_servers: &'a [String],
}

fn run_mcp_install_with_env(
    args: &McpInstallArgs,
    home: &Path,
    cwd: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    validate_args(args)?;

    let select_all = args.agent.contains(&McpInstallAgent::All);
    let selected_agents = select_agents(&args.agent);
    let remove_servers = dedupe_strings(&args.remove_server);
    let ctx = InstallContext {
        args,
        home,
        cwd,
        select_all,
        remove_servers: &remove_servers,
    };
    let explicit_workspace = resolve_explicit_workspace(args, home)?;
    let project_workspace = if args.config_scope == McpInstallScope::Project {
        match &explicit_workspace {
            Some(ws) => Some(ws.clone()),
            None => Some(discover_workspace_root(cwd, home)),
        }
    } else {
        explicit_workspace.clone()
    };

    let mut scanned = 0usize;
    let mut changed = 0usize;
    let mut missing = 0usize;
    let mut failures = 0usize;

    for agent in selected_agents {
        scanned += 1;
        match agent {
            ConcreteAgent::Zcode => {
                handle_zcode(args, explicit_workspace.as_deref(), out)?;
            }
            ConcreteAgent::Codex => {
                match handle_codex(
                    args,
                    home,
                    explicit_workspace.as_deref(),
                    &remove_servers,
                    out,
                ) {
                    Ok(InstallOutcome::Changed) => changed += 1,
                    Ok(InstallOutcome::Unchanged) => {}
                    Err(e) => {
                        failures += 1;
                        writeln!(out, "[fail] {}: {e}", agent.name())?;
                    }
                }
            }
            ConcreteAgent::Antigravity
            | ConcreteAgent::ClaudeCode
            | ConcreteAgent::Cursor
            | ConcreteAgent::GeminiCli => {
                match handle_json_agent(agent, &ctx, project_workspace.as_deref(), out, err) {
                    Ok(JsonOutcome::Changed) => changed += 1,
                    Ok(JsonOutcome::Unchanged) => {}
                    Ok(JsonOutcome::Missing) => missing += 1,
                    Err(e) => {
                        failures += 1;
                        writeln!(out, "[fail] {}: {e}", agent.name())?;
                    }
                }
            }
        }
    }

    let mode = if args.apply { "APPLY" } else { "DRY-RUN" };
    writeln!(out, "\n--- Summary ---")?;
    writeln!(out, "Mode: {mode}")?;
    writeln!(out, "Agents scanned: {scanned}")?;
    writeln!(out, "Configs missing: {missing}")?;
    writeln!(out, "Configs changed: {changed}")?;
    writeln!(out, "Failures: {failures}")?;

    if !args.apply && changed > 0 {
        writeln!(out, "\nRun with --apply to write these changes.")?;
    }

    if failures > 0 {
        return Err(format!("{failures} host configuration(s) failed").into());
    }
    Ok(())
}

fn validate_args(args: &McpInstallArgs) -> Result<(), Box<dyn Error>> {
    if args.transport != McpInstallTransport::Http {
        return Err(
            "Tachi MCP stdio has been retired; use --transport http with a resident daemon --url (default: http://127.0.0.1:6919/mcp)"
                .into(),
        );
    }
    if args.command.is_some()
        || !args.retired_args.is_empty()
        || args.memory_db_path.is_some()
        || args.enable_pipeline.is_some()
    {
        return Err(
            "Process launch and daemon environment options are retired; HTTP clients use the resident daemon configuration"
                .into(),
        );
    }
    validate_http_url(&args.url)?;

    if let Some(project) = &args.project {
        if project.trim().is_empty() || project.contains('\r') || project.contains('\n') {
            return Err("--project must be a nonempty project identity without line breaks".into());
        }
    }
    if let Some(identity) = &args.agent_identity {
        let cleaned = identity.trim();
        if cleaned.is_empty()
            || cleaned
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return Err(
                "--agent-identity must be a nonempty identity without control characters".into(),
            );
        }
    }
    Ok(())
}

pub(crate) fn validate_http_url(raw: &str) -> Result<&str, String> {
    if raw.is_empty() {
        return Err(
            "HTTP requires --url with a fixed resident daemon endpoint. Start `tachi --daemon --port 6919 serve`, then use --url http://127.0.0.1:6919/mcp"
                .to_string(),
        );
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(
            "--url must be a loopback HTTP /mcp endpoint with an explicit nonzero fixed port"
                .to_string(),
        );
    }
    let parsed = Url::parse(raw).map_err(|_| {
        "--url must be a loopback HTTP /mcp endpoint with an explicit nonzero fixed port"
            .to_string()
    })?;

    // Check explicit `:port` in the raw authority so omitted ports (which Url parses as None)
    // are rejected while an explicit `:80` (which Url normalizes to None) is still parsed properly.
    let explicit_port = extract_explicit_port(raw);
    let valid_host = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"));
    let valid = parsed.scheme() == "http"
        && valid_host
        && explicit_port.is_some_and(|p| p > 0)
        && parsed.path() == "/mcp"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none();

    if !valid {
        return Err(
            "--url must be a loopback HTTP /mcp endpoint with an explicit nonzero fixed port"
                .to_string(),
        );
    }
    Ok(raw)
}

fn extract_explicit_port(raw: &str) -> Option<u16> {
    let rest = raw.strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') {
        return None;
    }
    let (_host, port_str) = authority.rsplit_once(':')?;
    if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    port_str.parse::<u16>().ok()
}

fn select_agents(agent_args: &[McpInstallAgent]) -> Vec<ConcreteAgent> {
    if agent_args.contains(&McpInstallAgent::All) {
        return ConcreteAgent::ALL.to_vec();
    }
    let mut seen = Vec::new();
    for agent in agent_args {
        let concrete = match agent {
            McpInstallAgent::Antigravity => ConcreteAgent::Antigravity,
            McpInstallAgent::ClaudeCode => ConcreteAgent::ClaudeCode,
            McpInstallAgent::Codex => ConcreteAgent::Codex,
            McpInstallAgent::Cursor => ConcreteAgent::Cursor,
            McpInstallAgent::GeminiCli => ConcreteAgent::GeminiCli,
            McpInstallAgent::Zcode => ConcreteAgent::Zcode,
            McpInstallAgent::All => unreachable!(),
        };
        if !seen.contains(&concrete) {
            seen.push(concrete);
        }
    }
    seen
}

fn dedupe_strings(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item.clone());
        }
    }
    out
}

fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    if let Ok(stripped) = path.strip_prefix("~") {
        home.join(stripped)
    } else {
        path.to_path_buf()
    }
}

fn resolve_explicit_workspace(
    args: &McpInstallArgs,
    home: &Path,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let Some(raw) = &args.workspace_root else {
        return Ok(None);
    };
    let expanded = expand_tilde(raw, home);
    if !expanded.is_absolute() {
        return Err("--workspace-root must be an absolute directory".into());
    }
    let canonical = std::fs::canonicalize(&expanded).map_err(|e| {
        format!(
            "--workspace-root '{}' is not accessible: {e}",
            expanded.display()
        )
    })?;
    if !canonical.is_dir() {
        return Err("--workspace-root must be a directory".into());
    }
    Ok(Some(canonical))
}

fn discover_workspace_root(directory: &Path, home: &Path) -> PathBuf {
    let canonical_dir =
        std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    for candidate in canonical_dir.ancestors() {
        if candidate.join(".git").exists() {
            return candidate.to_path_buf();
        }
    }
    let tachi_home = resolve_tachi_home(home);
    for candidate in canonical_dir.ancestors() {
        let candidate_tachi = candidate.join(".tachi");
        let resolved_candidate =
            std::fs::canonicalize(&candidate_tachi).unwrap_or(candidate_tachi.clone());
        if resolved_candidate == tachi_home {
            continue;
        }
        if candidate_tachi.join("tachi-memory.db").exists()
            || candidate_tachi.join("memory.db").exists()
        {
            return candidate.to_path_buf();
        }
    }
    canonical_dir
}

fn resolve_tachi_home(home: &Path) -> PathBuf {
    for key in ["TACHI_HOME", "SIGIL_HOME", "TACHI_APP_HOME"] {
        if let Ok(raw) = std::env::var(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let expanded = expand_tilde(Path::new(trimmed), home);
                return std::fs::canonicalize(&expanded).unwrap_or(expanded);
            }
        }
    }
    let default_home = home.join(".tachi");
    std::fs::canonicalize(&default_home).unwrap_or(default_home)
}

fn build_headers(
    agent: ConcreteAgent,
    workspace: Option<&Path>,
    project: Option<&str>,
    agent_identity: Option<&str>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("x-tachi-client".to_string(), agent.name().to_string());
    if let Some(identity) = agent_identity {
        headers.insert(
            "x-tachi-agent-identity".to_string(),
            identity.trim().to_string(),
        );
    }
    if let Some(proj) = project {
        headers.insert("x-tachi-project".to_string(), proj.to_string());
    } else if let Some(ws) = workspace {
        headers.insert(
            "x-tachi-workspace-root".to_string(),
            ws.display().to_string(),
        );
    }
    headers
}

fn build_json_entry(
    agent: ConcreteAgent,
    url: &str,
    workspace: Option<&Path>,
    project: Option<&str>,
    agent_identity: Option<&str>,
) -> Map<String, Value> {
    let headers = build_headers(agent, workspace, project, agent_identity);
    let headers_obj: Map<String, Value> = headers
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();

    let mut entry = Map::new();
    match agent {
        ConcreteAgent::Antigravity => {
            entry.insert("serverUrl".to_string(), Value::String(url.to_string()));
        }
        ConcreteAgent::GeminiCli => {
            entry.insert("httpUrl".to_string(), Value::String(url.to_string()));
        }
        ConcreteAgent::ClaudeCode | ConcreteAgent::Zcode => {
            entry.insert("type".to_string(), Value::String("http".to_string()));
            entry.insert("url".to_string(), Value::String(url.to_string()));
        }
        ConcreteAgent::Cursor => {
            entry.insert("url".to_string(), Value::String(url.to_string()));
        }
        ConcreteAgent::Codex => unreachable!("codex uses TOML"),
    }
    entry.insert("headers".to_string(), Value::Object(headers_obj));
    entry
}

fn merge_json_entry(existing: Option<&Value>, desired: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in RETIRED_JSON_KEYS {
        merged.remove(*key);
    }
    for (k, v) in desired {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

enum JsonOutcome {
    Changed,
    Unchanged,
    Missing,
}

fn handle_json_agent(
    agent: ConcreteAgent,
    ctx: &InstallContext<'_>,
    workspace: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<JsonOutcome, Box<dyn Error>> {
    let args = ctx.args;
    let path = match args.config_scope {
        McpInstallScope::Project => {
            let rel = agent
                .project_rel_path()
                .ok_or("no project config target; select --config-scope user explicitly")?;
            let ws = workspace.ok_or("project scope requires a workspace root")?;
            ws.join(rel)
        }
        McpInstallScope::User => {
            let rel = agent
                .user_rel_path()
                .ok_or("no user config target for this host")?;
            ctx.home.join(rel)
        }
    };

    // When `--agent all --config-scope user` is used, skip missing user configs
    // so we don't clutter HOME with directories for uninstalled tools.
    if !path.exists() && args.config_scope == McpInstallScope::User && ctx.select_all {
        diagnose_bindings(agent, ctx, workspace, None, None, err)?;
        writeln!(
            out,
            "[skip] {}: config not found at {}",
            agent.name(),
            path.display()
        )?;
        return Ok(JsonOutcome::Missing);
    }

    let mut cfg = if path.exists() {
        read_json_object(&path)?
    } else {
        Map::new()
    };

    let mcp_servers_val = cfg
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let mcp_servers = mcp_servers_val
        .as_object_mut()
        .ok_or("mcpServers must be an object; refusing to replace malformed configuration")?;

    let current_entry = mcp_servers.get(SERVER_KEY).cloned();

    // Migrate legacy server key (e.g. "memory", "sigil-memory") to "tachi".
    let mut migrated_from: Option<&str> = None;
    for &legacy_key in agent.legacy_keys() {
        if mcp_servers.contains_key(SERVER_KEY) {
            break;
        }
        if let Some(legacy_val) = mcp_servers.get(legacy_key).cloned() {
            mcp_servers.insert(SERVER_KEY.to_string(), legacy_val);
            migrated_from = Some(legacy_key);
            break;
        }
    }

    let desired_entry = build_json_entry(
        agent,
        &args.url,
        workspace,
        args.project.as_deref(),
        args.agent_identity.as_deref(),
    );
    let existing_entry = mcp_servers.get(SERVER_KEY);
    let merged_entry = merge_json_entry(existing_entry, &desired_entry);
    let merged_value = Value::Object(merged_entry.clone());

    diagnose_bindings(
        agent,
        ctx,
        workspace,
        current_entry.as_ref(),
        Some(&merged_value),
        err,
    )?;

    let entry_changed = existing_entry != Some(&merged_value);
    mcp_servers.insert(SERVER_KEY.to_string(), merged_value.clone());

    let mut removed_keys = Vec::new();
    for &legacy_key in agent.legacy_keys() {
        if legacy_key != SERVER_KEY && mcp_servers.remove(legacy_key).is_some() {
            removed_keys.push(legacy_key.to_string());
        }
    }
    for key in ctx.remove_servers {
        if key == SERVER_KEY {
            continue;
        }
        if mcp_servers.remove(key).is_some() && !removed_keys.contains(key) {
            removed_keys.push(key.clone());
        }
    }

    if !entry_changed && removed_keys.is_empty() {
        writeln!(
            out,
            "[ok]   {}: already configured ({SERVER_KEY})",
            agent.name()
        )?;
        return Ok(JsonOutcome::Unchanged);
    }

    let mut detail_parts = vec![format!("mcpServers.{SERVER_KEY}")];
    if let Some(from) = migrated_from {
        detail_parts.push(format!("migrated from '{from}'"));
    }
    if !removed_keys.is_empty() {
        detail_parts.push(format!("removed: {}", removed_keys.join(", ")));
    }

    if args.apply {
        let backup = if path.exists() {
            Some(backup_file(&path)?)
        } else {
            None
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let rendered = format!("{}\n", serde_json::to_string_pretty(&Value::Object(cfg))?);
        std::fs::write(&path, rendered)?;
        let backup_label = backup
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "new file".to_string());
        writeln!(
            out,
            "[edit] {}: updated {} ({}; backup: {})",
            agent.name(),
            path.display(),
            detail_parts.join("; "),
            backup_label
        )?;
    } else {
        writeln!(
            out,
            "[plan] {}: would update {} ({})",
            agent.name(),
            path.display(),
            detail_parts.join("; ")
        )?;
        let preview = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                SERVER_KEY: merged_value,
            }
        }))?;
        writeln!(out, "{preview}")?;
    }

    Ok(JsonOutcome::Changed)
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>, Box<dyn Error>> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse JSON in {}: {e}", path.display()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("top-level JSON must be an object".into()),
    }
}

fn diagnose_bindings(
    agent: ConcreteAgent,
    ctx: &InstallContext<'_>,
    workspace: Option<&Path>,
    current: Option<&Value>,
    planned: Option<&Value>,
    err: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let home = ctx.home;
    let cwd = ctx.cwd;
    let scope = ctx.args.config_scope;
    let Some(project_rel) = agent.project_rel_path() else {
        return Ok(());
    };
    let Some(user_rel) = agent.user_rel_path() else {
        return Ok(());
    };

    let root = workspace
        .map(Path::to_path_buf)
        .unwrap_or_else(|| discover_workspace_root(cwd, home));
    let local = root.join(project_rel);
    let mut user_paths = vec![home.join(user_rel)];
    for inspect in agent.inspect_only_user_rel_paths() {
        user_paths.push(home.join(inspect));
    }

    let active_path = match scope {
        McpInstallScope::Project => local.clone(),
        McpInstallScope::User => user_paths[0].clone(),
    };

    let mut entries: HashMap<PathBuf, Option<Value>> = HashMap::new();
    entries.insert(active_path.clone(), current.cloned());

    let mut companions = vec![local.clone()];
    companions.extend(user_paths.iter().cloned());
    for other in companions {
        if other == active_path || !other.is_file() {
            continue;
        }
        match read_json_object(&other) {
            Ok(obj) => {
                let entry = obj
                    .get("mcpServers")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(SERVER_KEY))
                    .cloned();
                entries.insert(other, entry);
            }
            Err(_) => {
                writeln!(
                    err,
                    "[warn] {}: cannot inspect {}; check its MCP JSON",
                    agent.name(),
                    other.display()
                )?;
            }
        }
    }

    let placeholder_re = Regex::new(r"\$\{[^}]+\}").expect("valid placeholder regex");
    let mut sorted_sources: Vec<&PathBuf> = entries.keys().collect();
    sorted_sources.sort();
    for source in sorted_sources {
        let entry = entries.get(source).and_then(Option::as_ref);
        let headers = extract_binding_headers(entry);
        if headers
            .get("x-tachi-workspace-root")
            .is_some_and(|v| placeholder_re.is_match(v))
        {
            writeln!(
                err,
                "[warn] {}: {} mcpServers.{SERVER_KEY} has a possibly unexpanded x-tachi-workspace-root placeholder; use a literal absolute path in the workspace config",
                agent.name(),
                source.display()
            )?;
        }
    }

    let conflicts = |user: &Path, map: &HashMap<PathBuf, Option<Value>>| -> bool {
        let user_entry = map.get(user).and_then(Option::as_ref);
        let local_entry = map.get(&local).and_then(Option::as_ref);
        user_entry.is_some_and(Value::is_object) && !is_scoped(user_entry) && is_scoped(local_entry)
    };

    let existing_conflicts: HashSet<PathBuf> = user_paths
        .iter()
        .filter(|u| conflicts(u, &entries))
        .cloned()
        .collect();

    entries.insert(active_path.clone(), planned.cloned());

    for user in &user_paths {
        if *user == local {
            continue;
        }
        let was_existing = existing_conflicts.contains(user);
        if !was_existing && !conflicts(user, &entries) {
            continue;
        }
        let phase = if was_existing { "current" } else { "planned" };
        writeln!(
            err,
            "[warn] {}: possible shadowing ({phase}): unscoped mcpServers.{SERVER_KEY} in {} may override the same name in {}; verify the active binding or rename the user entry",
            agent.name(),
            user.display(),
            local.display()
        )?;
    }

    if agent == ConcreteAgent::Antigravity
        && scope == McpInstallScope::User
        && planned.is_some_and(Value::is_object)
        && !is_scoped(planned)
    {
        let planned_headers = extract_binding_headers(planned);
        if planned_headers
            .get("x-tachi-agent-identity")
            .is_some_and(|v| !v.is_empty())
        {
            writeln!(
                err,
                "[warn] antigravity: {} mcpServers.{SERVER_KEY} uses x-tachi-agent-identity without x-tachi-workspace-root or x-tachi-project; Antigravity Desktop does not advertise MCP Roots, so sessions start unbound until calls pass project=<repo path> (or pass --workspace-root <repo> for single-repo auto-binding)",
                active_path.display()
            )?;
        } else {
            writeln!(
                err,
                "[warn] antigravity: {} mcpServers.{SERVER_KEY} has neither x-tachi-workspace-root / x-tachi-project nor x-tachi-agent-identity; Antigravity Desktop does not advertise MCP Roots, so sessions will remain unbound (pass --workspace-root <repo> or --agent-identity antigravity)",
                active_path.display()
            )?;
        }
    }

    Ok(())
}

fn extract_binding_headers(entry: Option<&Value>) -> HashMap<String, String> {
    let Some(headers) = entry
        .and_then(Value::as_object)
        .and_then(|o| o.get("headers"))
        .and_then(Value::as_object)
    else {
        return HashMap::new();
    };
    headers
        .iter()
        .filter_map(|(k, v)| Some((k.to_ascii_lowercase(), v.as_str()?.trim().to_string())))
        .collect()
}

fn is_scoped(entry: Option<&Value>) -> bool {
    let headers = extract_binding_headers(entry);
    headers
        .get("x-tachi-workspace-root")
        .is_some_and(|v| !v.is_empty())
        || headers
            .get("x-tachi-project")
            .is_some_and(|v| !v.is_empty())
}

// ─── Codex TOML Handler ───────────────────────────────────────────────────────

enum InstallOutcome {
    Changed,
    Unchanged,
}

fn handle_codex(
    args: &McpInstallArgs,
    home: &Path,
    explicit_workspace: Option<&Path>,
    remove_servers: &[String],
    out: &mut dyn Write,
) -> Result<InstallOutcome, Box<dyn Error>> {
    let path = home.join(
        ConcreteAgent::Codex
            .user_rel_path()
            .expect("codex has user path"),
    );
    let existing = if path.exists() {
        std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?
    } else {
        String::new()
    };

    let headers = build_headers(
        ConcreteAgent::Codex,
        explicit_workspace,
        args.project.as_deref(),
        args.agent_identity.as_deref(),
    );

    let (updated, tachi_block, removed_keys) =
        merge_codex_toml(&existing, &args.url, &headers, remove_servers)?;

    if path.exists() && updated == existing {
        writeln!(out, "[ok]   codex: already configured ({SERVER_KEY})")?;
        return Ok(InstallOutcome::Unchanged);
    }

    let mut detail_parts = vec![format!("mcp_servers.{SERVER_KEY}")];
    if !removed_keys.is_empty() {
        detail_parts.push(format!("removed: {}", removed_keys.join(", ")));
    }

    if args.apply {
        let backup = if path.exists() {
            Some(backup_file(&path)?)
        } else {
            None
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &updated)?;
        let backup_label = backup
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "new file".to_string());
        writeln!(
            out,
            "[edit] codex: updated {} ({}; backup: {})",
            path.display(),
            detail_parts.join("; "),
            backup_label
        )?;
    } else {
        writeln!(
            out,
            "[plan] codex: would update {} ({})",
            path.display(),
            detail_parts.join("; ")
        )?;
        writeln!(out, "{tachi_block}")?;
    }

    Ok(InstallOutcome::Changed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlSectionKind {
    Other,
    McpServersRoot,
    TachiRoot,
    TachiSubtable,
    RemovedServer,
}

fn classify_toml_section(segments: &[String], remove_set: &HashSet<&str>) -> TomlSectionKind {
    if segments.first().map(String::as_str) != Some("mcp_servers") {
        return TomlSectionKind::Other;
    }
    match segments.get(1).map(String::as_str) {
        None => TomlSectionKind::McpServersRoot,
        Some(SERVER_KEY) => {
            if segments.len() == 2 {
                TomlSectionKind::TachiRoot
            } else {
                TomlSectionKind::TachiSubtable
            }
        }
        Some(other) if remove_set.contains(other) => TomlSectionKind::RemovedServer,
        Some(_) => TomlSectionKind::Other,
    }
}

/// Validate TOML syntax and merge `[mcp_servers.tachi]` + `[mcp_servers.tachi.http_headers]`
/// while preserving all unrelated tables, keys, and comments byte-for-byte.
pub(crate) fn merge_codex_toml(
    existing: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    remove_servers: &[String],
) -> Result<(String, String, Vec<String>), String> {
    validate_toml_syntax(existing)?;

    let remove_set: HashSet<&str> = remove_servers
        .iter()
        .map(String::as_str)
        .filter(|k| *k != SERVER_KEY)
        .collect();

    let lines: Vec<&str> = existing.lines().collect();
    let mut output_lines: Vec<String> = Vec::new();
    let mut preserved_tachi_lines: Vec<String> = Vec::new();
    let mut insert_at: Option<usize> = None;
    let mut removed_keys: Vec<String> = Vec::new();

    let mut section = TomlSectionKind::Other;
    let mut pending_comments: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        // Check for table header outside multiline values.
        if trimmed.starts_with('[') && !trimmed.starts_with('#') {
            let header_segments = parse_table_header(trimmed)?;
            let new_section = classify_toml_section(&header_segments, &remove_set);

            if let TomlSectionKind::RemovedServer = new_section {
                if let Some(server_name) = header_segments.get(1) {
                    if !removed_keys.contains(server_name) {
                        removed_keys.push(server_name.clone());
                    }
                }
            }

            if new_section == TomlSectionKind::TachiRoot && insert_at.is_none() {
                insert_at = Some(output_lines.len());
            }

            section = new_section;
            if matches!(
                section,
                TomlSectionKind::Other | TomlSectionKind::McpServersRoot
            ) {
                if !pending_comments.is_empty() {
                    output_lines.append(&mut pending_comments);
                }
                output_lines.push(line.to_string());
            } else {
                pending_comments.clear();
            }
            idx += 1;
            continue;
        }

        match section {
            TomlSectionKind::Other => {
                output_lines.push(line.to_string());
                idx += 1;
            }
            TomlSectionKind::McpServersRoot => {
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    output_lines.push(line.to_string());
                    idx += 1;
                } else {
                    let end_idx = consume_toml_assignment(&lines, idx)?;
                    let key_name = parse_assignment_key(trimmed)?;
                    if key_name == SERVER_KEY {
                        if insert_at.is_none() {
                            insert_at = Some(output_lines.len());
                        }
                    } else if remove_set.contains(key_name.as_str()) {
                        if !removed_keys.contains(&key_name) {
                            removed_keys.push(key_name);
                        }
                    } else {
                        for item in &lines[idx..end_idx] {
                            output_lines.push((*item).to_string());
                        }
                    }
                    idx = end_idx;
                }
            }
            TomlSectionKind::TachiRoot => {
                if trimmed.is_empty() {
                    pending_comments.clear();
                    idx += 1;
                } else if trimmed.starts_with('#') {
                    pending_comments.push(line.to_string());
                    idx += 1;
                } else {
                    pending_comments.clear();
                    let end_idx = consume_toml_assignment(&lines, idx)?;
                    let key_name = parse_assignment_key(trimmed)?;
                    if !RETIRED_CODEX_KEYS.contains(&key_name.as_str()) {
                        for item in &lines[idx..end_idx] {
                            preserved_tachi_lines.push((*item).to_string());
                        }
                    }
                    idx = end_idx;
                }
            }
            TomlSectionKind::TachiSubtable | TomlSectionKind::RemovedServer => {
                if trimmed.is_empty() {
                    pending_comments.clear();
                    idx += 1;
                } else if trimmed.starts_with('#') {
                    pending_comments.push(line.to_string());
                    idx += 1;
                } else {
                    pending_comments.clear();
                    idx = consume_toml_assignment(&lines, idx)?;
                }
            }
        }
    }

    let tachi_block = render_codex_tachi_block(url, headers, &preserved_tachi_lines);
    let tachi_block_lines: Vec<String> = tachi_block.lines().map(ToString::to_string).collect();

    if let Some(pos) = insert_at {
        let pos = pos.min(output_lines.len());
        let mut prefix = output_lines[..pos].to_vec();
        let mut suffix = output_lines[pos..].to_vec();
        while prefix.last().is_some_and(|l| l.trim().is_empty()) {
            prefix.pop();
        }
        while suffix.first().is_some_and(|l| l.trim().is_empty()) {
            suffix.remove(0);
        }
        let mut combined = prefix;
        if !combined.is_empty() {
            combined.push(String::new());
        }
        combined.extend(tachi_block_lines);
        if !suffix.is_empty() {
            combined.push(String::new());
            combined.extend(suffix);
        }
        output_lines = combined;
    } else {
        while output_lines.last().is_some_and(|l| l.trim().is_empty()) {
            output_lines.pop();
        }
        if !output_lines.is_empty() {
            output_lines.push(String::new());
        }
        output_lines.extend(tachi_block_lines);
    }

    let mut rendered = output_lines.join("\n");
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }

    Ok((rendered, tachi_block, removed_keys))
}

fn render_codex_tachi_block(
    url: &str,
    headers: &BTreeMap<String, String>,
    preserved_lines: &[String],
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("[mcp_servers.{SERVER_KEY}]"));
    lines.push(format!("url = {}", toml_quote_string(url)));
    for extra in preserved_lines {
        lines.push(extra.clone());
    }
    if !headers.is_empty() {
        lines.push(String::new());
        lines.push(format!("[mcp_servers.{SERVER_KEY}.http_headers]"));
        for (k, v) in headers {
            lines.push(format!("{} = {}", toml_format_key(k), toml_quote_string(v)));
        }
    }
    lines.join("\n")
}

fn toml_format_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        key.to_string()
    } else {
        toml_quote_string(key)
    }
}

fn toml_quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Validates basic TOML 1.0 structure before editing so malformed configs fail cleanly.
fn validate_toml_syntax(input: &str) -> Result<(), String> {
    let lines: Vec<&str> = input.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        if trimmed.starts_with('[') {
            parse_table_header(trimmed)
                .map_err(|e| format!("invalid TOML at line {}: {e}", idx + 1))?;
            idx += 1;
            continue;
        }
        idx = consume_toml_assignment(&lines, idx)
            .map_err(|e| format!("invalid TOML at line {}: {e}", idx + 1))?;
    }
    Ok(())
}

fn parse_table_header(trimmed: &str) -> Result<Vec<String>, String> {
    // Strip trailing comment outside quotes.
    let without_comment = strip_toml_comment(trimmed);
    let header = without_comment.trim();
    let inner = if header.starts_with("[[") {
        header
            .strip_prefix("[[")
            .and_then(|s| s.strip_suffix("]]"))
            .ok_or_else(|| "unclosed array-of-tables header".to_string())?
    } else {
        header
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .ok_or_else(|| "unclosed table header".to_string())?
    };

    let segments = split_toml_dotted_key(inner.trim())?;
    if segments.is_empty() {
        return Err("empty table header".to_string());
    }
    Ok(segments)
}

fn parse_assignment_key(trimmed: &str) -> Result<String, String> {
    let eq_pos = find_top_level_equals(trimmed)
        .ok_or_else(|| "expected `key = value` assignment".to_string())?;
    let lhs = trimmed[..eq_pos].trim();
    let segments = split_toml_dotted_key(lhs)?;
    segments
        .into_iter()
        .next()
        .ok_or_else(|| "empty key name".to_string())
}

fn split_toml_dotted_key(raw: &str) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err("empty key".to_string());
    }
    let mut segments = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    loop {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            return Err("trailing dot in key".to_string());
        }
        let seg = if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            i += 1;
            let mut buf = String::new();
            let mut closed = false;
            while i < chars.len() {
                if quote == '"' && chars[i] == '\\' {
                    i += 1;
                    if i >= chars.len() {
                        return Err("unterminated escape in quoted key".to_string());
                    }
                    buf.push(chars[i]);
                    i += 1;
                } else if chars[i] == quote {
                    closed = true;
                    i += 1;
                    break;
                } else {
                    buf.push(chars[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated quoted key".to_string());
            }
            buf
        } else {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '-')
            {
                i += 1;
            }
            if i == start {
                return Err(format!("invalid character '{}' in key", chars[i]));
            }
            chars[start..i].iter().collect()
        };
        segments.push(seg);

        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '.' {
            i += 1;
        } else {
            return Err(format!("unexpected character '{}' in key", chars[i]));
        }
    }
    Ok(segments)
}

fn find_top_level_equals(line: &str) -> Option<usize> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return None,
                '=' => return Some(idx),
                _ => {}
            }
        }
    }
    None
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

/// Consumes a `key = value` assignment starting at `start_idx`, handling multiline
/// strings (`"""`, `'''`), arrays (`[...]`), and inline tables (`{...}`).
/// Returns the index of the next line after the assignment.
fn consume_toml_assignment(lines: &[&str], start_idx: usize) -> Result<usize, String> {
    let first = lines[start_idx];
    let eq_pos = find_top_level_equals(first)
        .ok_or_else(|| "expected `key = value` assignment".to_string())?;
    let lhs = first[..eq_pos].trim();
    split_toml_dotted_key(lhs)?;

    let rhs_first = &first[eq_pos + 1..];
    if strip_toml_comment(rhs_first).trim().is_empty() {
        return Err("missing value after `=`".to_string());
    }

    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut in_ml_double = false;
    let mut in_ml_single = false;

    let mut idx = start_idx;
    loop {
        let slice = if idx == start_idx {
            rhs_first
        } else {
            lines[idx]
        };
        let chars: Vec<char> = slice.chars().collect();
        let mut i = 0usize;
        let mut in_double = false;
        let mut in_single = false;

        while i < chars.len() {
            if in_ml_double {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if i + 2 < chars.len()
                    && chars[i] == '"'
                    && chars[i + 1] == '"'
                    && chars[i + 2] == '"'
                {
                    in_ml_double = false;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_ml_single {
                if i + 2 < chars.len()
                    && chars[i] == '\''
                    && chars[i + 1] == '\''
                    && chars[i + 2] == '\''
                {
                    in_ml_single = false;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_double {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if in_single {
                if chars[i] == '\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }

            match chars[i] {
                '#' => break,
                '"' => {
                    if i + 2 < chars.len() && chars[i + 1] == '"' && chars[i + 2] == '"' {
                        in_ml_double = true;
                        i += 3;
                        continue;
                    }
                    in_double = true;
                }
                '\'' => {
                    if i + 2 < chars.len() && chars[i + 1] == '\'' && chars[i + 2] == '\'' {
                        in_ml_single = true;
                        i += 3;
                        continue;
                    }
                    in_single = true;
                }
                '[' => bracket_depth += 1,
                ']' => {
                    bracket_depth -= 1;
                    if bracket_depth < 0 {
                        return Err("unexpected `]`".to_string());
                    }
                }
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        return Err("unexpected `}`".to_string());
                    }
                }
                _ => {}
            }
            i += 1;
        }

        if in_double || in_single {
            return Err("unterminated string literal".to_string());
        }

        idx += 1;
        if bracket_depth == 0 && brace_depth == 0 && !in_ml_double && !in_ml_single {
            return Ok(idx);
        }
        if idx >= lines.len() {
            return Err("unterminated multiline value or unclosed bracket/brace".to_string());
        }
    }
}

// ─── ZCode Handler ────────────────────────────────────────────────────────────

fn handle_zcode(
    args: &McpInstallArgs,
    explicit_workspace: Option<&Path>,
    out: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let entry = build_json_entry(
        ConcreteAgent::Zcode,
        &args.url,
        explicit_workspace,
        args.project.as_deref(),
        args.agent_identity.as_deref(),
    );
    let snippet = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            SERVER_KEY: Value::Object(entry),
        }
    }))?;
    writeln!(
        out,
        "[info] zcode: ZCode manages MCP servers in its host settings. Add this verified Streamable HTTP entry in ZCode (ZCode sends com.zcode/request-context.workspace_path automatically per call):"
    )?;
    writeln!(out, "{snippet}")?;
    Ok(())
}

// ─── Backup Helper ────────────────────────────────────────────────────────────

fn backup_file(path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let now = Timestamp::now();
    let stamp = now.strftime("%Y%m%d_%H%M%S_%6f").to_string();
    let file_name = path
        .file_name()
        .ok_or("cannot determine config file name for backup")?
        .to_string_lossy();
    let backup = path.with_file_name(format!("{file_name}.bak.{stamp}"));
    std::fs::copy(path, &backup)?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tachi_bootstrap::cli::DEFAULT_MCP_INSTALL_URL;

    fn base_args(agents: Vec<McpInstallAgent>) -> McpInstallArgs {
        McpInstallArgs {
            agent: agents,
            apply: false,
            transport: McpInstallTransport::Http,
            url: DEFAULT_MCP_INSTALL_URL.to_string(),
            config_scope: McpInstallScope::Project,
            workspace_root: None,
            project: None,
            agent_identity: None,
            remove_server: Vec::new(),
            command: None,
            retired_args: Vec::new(),
            memory_db_path: None,
            enable_pipeline: None,
        }
    }

    #[test]
    fn url_validation_accepts_loopback_fixed_port_and_rejects_invalid() {
        assert!(validate_http_url("http://127.0.0.1:6919/mcp").is_ok());
        assert!(validate_http_url("http://localhost:6919/mcp").is_ok());
        assert!(validate_http_url("http://127.0.0.1:80/mcp").is_ok());

        for bad in [
            "",
            "http://127.0.0.1:0/mcp",
            "http://127.0.0.1/mcp",
            "http://localhost/mcp",
            "https://127.0.0.1:6919/mcp",
            "http://example.com:6919/mcp",
            "http://token@localhost:6919/mcp",
            "http://localhost:6919/mcp?token=private",
            "http://localhost:6919/mcp#frag",
            "http://localhost:6919/sse",
            "http://localhost:99999/mcp",
            "http://local\nhost:6919/mcp",
            "http://127.0.0.1:6919/mcp ",
        ] {
            assert!(
                validate_http_url(bad).is_err(),
                "expected URL '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn stdio_and_retired_options_fail_without_touching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let mut stdio_args = base_args(vec![McpInstallAgent::ClaudeCode]);
        stdio_args.transport = McpInstallTransport::Stdio;
        stdio_args.apply = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = run_mcp_install_with_env(&stdio_args, &home, &work, &mut out, &mut err);
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("stdio has been retired"));
        assert!(!work.join(".mcp.json").exists());

        let mut cmd_args = base_args(vec![McpInstallAgent::ClaudeCode]);
        cmd_args.command = Some("tachi".to_string());
        cmd_args.apply = true;
        let res = run_mcp_install_with_env(&cmd_args, &home, &work, &mut out, &mut err);
        assert!(res.unwrap_err().to_string().contains("retired"));
        assert!(!work.join(".mcp.json").exists());
    }

    #[test]
    fn json_merge_migrates_legacy_key_preserves_other_servers_and_creates_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let config = work.join(".mcp.json");
        let before = json!({
            "setting": "keep",
            "mcpServers": {
                "sigil-memory": {
                    "command": "old-tachi",
                    "env": {"MEMORY_DB_PATH": "/wrong/db"},
                    "timeout": 7000
                },
                "other": {"command": "other-server"}
            }
        });
        std::fs::write(&config, serde_json::to_string_pretty(&before).unwrap()).unwrap();

        // Dry run does not modify file or create backup.
        let mut args = base_args(vec![McpInstallAgent::ClaudeCode]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out, &mut err).unwrap();
        let dry_out = String::from_utf8(out).unwrap();
        assert!(dry_out.contains("http://127.0.0.1:6919/mcp"));
        assert!(dry_out.contains("Run with --apply"));
        let after_dry: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(after_dry, before);

        // Apply creates backup, migrates legacy key, strips secrets, preserves other entries.
        args.apply = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out, &mut err).unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(after["setting"], "keep");
        assert_eq!(after["mcpServers"]["other"], before["mcpServers"]["other"]);
        assert!(after["mcpServers"].get("sigil-memory").is_none());
        assert_eq!(after["mcpServers"]["tachi"]["type"], "http");
        assert_eq!(after["mcpServers"]["tachi"]["url"], DEFAULT_MCP_INSTALL_URL);
        assert_eq!(after["mcpServers"]["tachi"]["timeout"], 7000);
        assert!(after["mcpServers"]["tachi"].get("command").is_none());
        assert!(after["mcpServers"]["tachi"].get("env").is_none());

        let backups: Vec<_> = std::fs::read_dir(&work)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mcp.json.bak.")
            })
            .collect();
        assert_eq!(backups.len(), 1);

        // Second apply is idempotent and does not create a second backup.
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out2, &mut err2).unwrap();
        assert!(String::from_utf8(out2)
            .unwrap()
            .contains("already configured"));
        let backups2: Vec<_> = std::fs::read_dir(&work)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mcp.json.bak.")
            })
            .collect();
        assert_eq!(backups2.len(), 1);
    }

    #[test]
    fn codex_toml_merge_preserves_comments_and_unrelated_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let config = home.join(".codex/config.toml");
        let original = "\
# Top-level Codex settings
model = \"gpt-5\"

[mcp_servers.other]
url = \"http://127.0.0.1:9000/mcp\"

[mcp_servers.tachi]
command = \"old-tachi\"
args = [
  \"serve\",
  \"--stdio\",
]
enabled = true

[mcp_servers.tachi.env]
MEMORY_DB_PATH = \"/old/db\"

# Keep projects table intact
[projects.\"/work/demo\"]
trust_level = \"trusted\"
";
        std::fs::write(&config, original).unwrap();

        let mut args = base_args(vec![McpInstallAgent::Codex]);
        args.apply = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out, &mut err).unwrap();

        let updated = std::fs::read_to_string(&config).unwrap();
        assert!(updated.contains("# Top-level Codex settings"));
        assert!(updated.contains("model = \"gpt-5\""));
        assert!(updated.contains("[mcp_servers.other]"));
        assert!(updated.contains("# Keep projects table intact"));
        assert!(updated.contains("[projects.\"/work/demo\"]"));
        assert!(updated.contains("enabled = true"));
        assert!(updated.contains("url = \"http://127.0.0.1:6919/mcp\""));
        assert!(updated.contains("[mcp_servers.tachi.http_headers]"));
        assert!(updated.contains("x-tachi-client = \"codex\""));
        assert!(!updated.contains("old-tachi"));
        assert!(!updated.contains("MEMORY_DB_PATH"));
        // Codex user-global config must not implicitly bind cwd.
        assert!(!updated.contains("x-tachi-workspace-root"));

        // Backup created once, second apply is idempotent.
        let backups: Vec<_> = std::fs::read_dir(home.join(".codex"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("config.toml.bak.")
            })
            .collect();
        assert_eq!(backups.len(), 1);

        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out2, &mut err2).unwrap();
        assert!(String::from_utf8(out2)
            .unwrap()
            .contains("already configured"));
    }

    #[test]
    fn malformed_json_and_toml_fail_without_modifying_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let bad_json = r#"{"mcpServers": ["invalid"]}"#;
        let json_path = work.join(".mcp.json");
        std::fs::write(&json_path, bad_json).unwrap();
        let mut json_args = base_args(vec![McpInstallAgent::ClaudeCode]);
        json_args.apply = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(run_mcp_install_with_env(&json_args, &home, &work, &mut out, &mut err).is_err());
        assert_eq!(std::fs::read_to_string(&json_path).unwrap(), bad_json);

        let bad_toml = "[mcp_servers.tachi\nurl = \"unterminated\n";
        let toml_path = home.join(".codex/config.toml");
        std::fs::write(&toml_path, bad_toml).unwrap();
        let mut toml_args = base_args(vec![McpInstallAgent::Codex]);
        toml_args.apply = true;
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(run_mcp_install_with_env(&toml_args, &home, &work, &mut out, &mut err).is_err());
        assert_eq!(std::fs::read_to_string(&toml_path).unwrap(), bad_toml);
    }

    #[test]
    fn shadowing_and_antigravity_warnings_emit_without_leaking_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("repo");
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/antigravity")).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let unscoped = json!({
            "mcpServers": {
                "tachi": {
                    "serverUrl": DEFAULT_MCP_INSTALL_URL,
                    "headers": {"Authorization": "SENSITIVE_TEST_MARKER"}
                }
            }
        });
        let raw = serde_json::to_string(&unscoped).unwrap();
        std::fs::write(home.join(".gemini/config/mcp_config.json"), &raw).unwrap();
        std::fs::write(home.join(".gemini/antigravity/mcp_config.json"), &raw).unwrap();

        let args = base_args(vec![McpInstallAgent::Antigravity]);
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_mcp_install_with_env(&args, &home, &work, &mut out, &mut err).unwrap();
        let err_str = String::from_utf8(err).unwrap();
        assert_eq!(err_str.matches("possible shadowing (planned)").count(), 2);
        assert!(!err_str.contains("SENSITIVE_TEST_MARKER"));

        // User-scope Antigravity without workspace/project warns.
        let mut user_args = base_args(vec![McpInstallAgent::Antigravity]);
        user_args.config_scope = McpInstallScope::User;
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_mcp_install_with_env(&user_args, &home, &work, &mut out, &mut err).unwrap();
        let err_str = String::from_utf8(err).unwrap();
        assert!(err_str.contains("neither x-tachi-workspace-root"));
    }

    #[test]
    fn every_agent_choice_succeeds_in_dry_run_and_apply() {
        for agent in [
            McpInstallAgent::Antigravity,
            McpInstallAgent::ClaudeCode,
            McpInstallAgent::Codex,
            McpInstallAgent::Cursor,
            McpInstallAgent::GeminiCli,
            McpInstallAgent::Zcode,
            McpInstallAgent::All,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let work = tmp.path().join("repo");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&work).unwrap();

            for apply in [false, true] {
                let mut args = base_args(vec![agent]);
                args.apply = apply;
                let mut out = Vec::new();
                let mut err = Vec::new();
                run_mcp_install_with_env(&args, &home, &work, &mut out, &mut err)
                    .unwrap_or_else(|e| panic!("agent={agent:?} apply={apply} failed: {e}"));
            }
        }
    }
}
