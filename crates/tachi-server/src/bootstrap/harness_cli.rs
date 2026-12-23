use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use tachi_bootstrap::cli::HarnessAction;

use super::antigravity_mcp::{active_config_path, classify, McpBindingState};
use super::instruction_drift_sentinel::{build_instruction_drift_report, InstructionDriftReport};
use super::instruction_manifest::{scan_instruction_manifest, InstructionManifestStatus};
use super::instruction_sync::{
    inspect_sync_stamp, print_sync_report, read_regular_file_bytes_nofollow, run_plan, run_sync,
    SyncOptions, SyncStampState, MAX_INPUT_FILE_BYTES,
};
use super::setup_wizard::agent_rules::has_legacy_tachi_block;
use crate::shared_defs::is_managed_agent_rules;

const SUPPORTED_HOSTS: &[&str] = &[
    "constitution",
    "codex",
    "claude",
    "gemini",
    "antigravity",
    "cursor",
];

#[derive(Debug, Clone)]
struct HarnessTargetSpec {
    host: &'static str,
    kind: &'static str,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct HarnessTargetStatus {
    host: String,
    kind: String,
    path: String,
    // True only when metadata confirmed the target exists.
    exists: bool,
    status: String,
    managed: bool,
    mentions_tachi: bool,
    hash: Option<String>,
    bytes: Option<u64>,
    lines: Option<usize>,
    issues: Vec<String>,
    recommended_action: String,
}

#[derive(Debug, Clone, Serialize)]
struct DuplicateGroup {
    hash: String,
    paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct HarnessSummary {
    targets: usize,
    missing: usize,
    managed: usize,
    legacy_tachi: usize,
    unmanaged: usize,
    unreadable: usize,
    duplicate_groups: usize,
    issue_count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct HarnessStatusReport {
    schema_version: String,
    generated_at: String,
    home: String,
    hosts: Vec<String>,
    summary: HarnessSummary,
    targets: Vec<HarnessTargetStatus>,
    duplicate_groups: Vec<DuplicateGroup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instruction_manifest: Option<InstructionManifestStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instruction_drift: Option<InstructionDriftReport>,
}

pub(super) async fn run_harness_command(
    action: HarnessAction,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        HarnessAction::Snapshot { home, output } => {
            let mut command = audit_command("snapshot", home);
            if let Some(path) = output {
                command.arg(path_option("--output=", path));
            }
            run_audit(command)
        }
        HarnessAction::Compare {
            baseline,
            peer,
            home,
            json,
            check,
        } => {
            let mut command = audit_command("compare", home);
            if json {
                command.arg("--json");
            }
            if check {
                command.arg("--check");
            }
            command.arg("--").arg(baseline).args(peer);
            run_audit(command)
        }
        HarnessAction::Status {
            hosts,
            home,
            manifest,
            json,
        } => {
            let home = crate::utils::resolve_home_arg(home)?;
            let report = match manifest.as_deref() {
                Some(manifest_path) => {
                    build_harness_report_with_manifest(&home, &hosts, Some(manifest_path))?
                }
                None => build_harness_report(&home, &hosts)?,
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_harness_report(&report);
            }
            Ok(())
        }
        HarnessAction::Plan {
            source_dir,
            machine_local,
            hosts,
            home,
            json,
        } => {
            let report = run_plan(&SyncOptions {
                source_dir,
                machine_local,
                hosts,
                home,
                adopt: false,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_sync_report(&report);
            }
            Ok(())
        }
        HarnessAction::Sync {
            source_dir,
            machine_local,
            hosts,
            home,
            adopt,
            json,
        } => {
            let report = run_sync(&SyncOptions {
                source_dir,
                machine_local,
                hosts,
                home,
                adopt,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_sync_report(&report);
            }
            Ok(())
        }
        HarnessAction::Activity(args) => crate::history::run_activity(&args),
    }
}

// Keep paths opaque, even when their first byte is a dash.
fn path_option(prefix: &str, path: PathBuf) -> OsString {
    let mut arg = OsString::from(prefix);
    arg.push(path);
    arg
}

fn audit_command(action: &str, home: Option<PathBuf>) -> Command {
    const SCRIPT: &str = include_str!("../../../../scripts/tachi_harness_audit.py");
    let mut command = Command::new("python3");
    command.args(["-I", "-B", "-S", "-c", SCRIPT, action]);
    if let Some(path) = home {
        command.arg(path_option("--home=", path));
    }
    command
}

fn run_audit(mut command: Command) -> Result<(), Box<dyn std::error::Error>> {
    let status = command.status().map_err(|err| {
        format!("cannot start harness audit (requires Python 3.11+ as python3 on PATH): {err}")
    })?;
    if !status.success() {
        return Err(format!("harness audit failed ({status})").into());
    }
    Ok(())
}

fn build_harness_report(
    home: &Path,
    host_filters: &[String],
) -> Result<HarnessStatusReport, String> {
    build_harness_report_with_manifest(home, host_filters, None)
}

fn build_harness_report_with_manifest(
    home: &Path,
    host_filters: &[String],
    manifest_path: Option<&Path>,
) -> Result<HarnessStatusReport, String> {
    let hosts =
        crate::utils::normalize_supported_values(host_filters, SUPPORTED_HOSTS, "harness host")?;
    let explicit_constitution = host_filters
        .iter()
        .any(|host| host.trim().eq_ignore_ascii_case("constitution"));
    let mut specs = Vec::new();
    for host in &hosts {
        specs.extend(target_specs_for_host(home, host, explicit_constitution));
    }

    let mut targets: Vec<HarnessTargetStatus> = specs.iter().map(inspect_harness_target).collect();
    let duplicate_groups = duplicate_groups(&targets);
    annotate_duplicate_targets(&mut targets, &duplicate_groups);

    let mut summary = HarnessSummary {
        targets: targets.len(),
        duplicate_groups: duplicate_groups.len(),
        ..HarnessSummary::default()
    };

    for target in &targets {
        match target.status.as_str() {
            "missing" => summary.missing += 1,
            "managed" => summary.managed += 1,
            "legacy_tachi" => summary.legacy_tachi += 1,
            "unmanaged" => summary.unmanaged += 1,
            "unreadable" => summary.unreadable += 1,
            _ => {}
        }
        summary.issue_count += target.issues.len();
    }

    let instruction_manifest = manifest_path.map(scan_instruction_manifest).transpose()?;
    let instruction_drift = instruction_manifest
        .as_ref()
        .map(build_instruction_drift_report)
        .transpose()?;

    Ok(HarnessStatusReport {
        schema_version: "tachi.harness.status.v1".to_string(),
        generated_at: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        home: home.display().to_string(),
        hosts: hosts.iter().map(|h| h.to_string()).collect(),
        summary,
        targets,
        duplicate_groups,
        instruction_manifest,
        instruction_drift,
    })
}

fn target_specs_for_host(
    home: &Path,
    host: &str,
    explicit_constitution: bool,
) -> Vec<HarnessTargetSpec> {
    match host {
        "constitution" => {
            let dir = home.join(".agents").join("constitution");
            if explicit_constitution || dir.exists() {
                vec![HarnessTargetSpec {
                    host: "constitution",
                    kind: "constitution",
                    path: dir.join("core.md"),
                }]
            } else {
                Vec::new()
            }
        }
        "codex" => vec![HarnessTargetSpec {
            host: "codex",
            kind: "agent_md",
            path: home.join(".codex").join("AGENTS.md"),
        }],
        "claude" => {
            let claude_root = home.join(".claude");
            let mut specs = vec![
                HarnessTargetSpec {
                    host: "claude",
                    kind: "claude_md",
                    path: claude_root.join("CLAUDE.md"),
                },
                HarnessTargetSpec {
                    host: "claude",
                    kind: "agent_md",
                    path: claude_root.join("AGENTS.md"),
                },
            ];
            if claude_root.join("agents").exists() {
                specs.push(HarnessTargetSpec {
                    host: "claude",
                    kind: "claude_agent",
                    path: claude_root.join("agents").join("wizard.md"),
                });
            }
            if claude_root.join("skills").join("dispatch").exists() {
                specs.push(HarnessTargetSpec {
                    host: "claude",
                    kind: "claude_skill",
                    path: claude_root.join("skills").join("dispatch").join("SKILL.md"),
                });
            }
            specs
        }
        "gemini" => vec![HarnessTargetSpec {
            host: "gemini",
            kind: "gemini_md",
            path: home.join(".gemini").join("GEMINI.md"),
        }],
        "cursor" => vec![HarnessTargetSpec {
            host: "cursor",
            kind: "cursor_rule",
            path: home.join(".cursor").join("rules").join("tachi-memory.mdc"),
        }],
        "antigravity" => antigravity_specs(home),
        _ => Vec::new(),
    }
}

fn antigravity_specs(home: &Path) -> Vec<HarnessTargetSpec> {
    let gemini_root = home.join(".gemini");
    let mut specs = Vec::new();

    if gemini_root.join("config").exists() {
        specs.push(HarnessTargetSpec {
            host: "antigravity",
            kind: "agent_md",
            path: gemini_root.join("config").join("AGENTS.md"),
        });
    }

    if let Some(mcp_config) = active_config_path(home) {
        specs.push(HarnessTargetSpec {
            host: "antigravity",
            kind: "mcp_config",
            path: mcp_config,
        });
    }

    if let Ok(entries) = std::fs::read_dir(&gemini_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !name.contains("antigravity") {
                continue;
            }
            let path = entry.path().join("global_workflows").join("multi-agent.md");
            specs.push(HarnessTargetSpec {
                host: "antigravity",
                kind: "global_workflow",
                path,
            });
        }
    }

    if specs.is_empty() {
        specs.push(HarnessTargetSpec {
            host: "antigravity",
            kind: "global_workflow",
            path: gemini_root
                .join("antigravity")
                .join("global_workflows")
                .join("multi-agent.md"),
        });
    }

    specs.sort_by(|a, b| a.path.cmp(&b.path));
    specs
}

fn inspect_harness_target(spec: &HarnessTargetSpec) -> HarnessTargetStatus {
    let without_content =
        |exists, bytes, status: &str, issue: &str, action: &str| HarnessTargetStatus {
            host: spec.host.to_string(),
            kind: spec.kind.to_string(),
            path: spec.path.display().to_string(),
            exists,
            status: status.to_string(),
            managed: false,
            mentions_tachi: false,
            hash: None,
            bytes,
            lines: None,
            issues: vec![issue.to_string()],
            recommended_action: action.to_string(),
        };
    let metadata = match std::fs::symlink_metadata(&spec.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return without_content(
                false,
                None,
                "missing",
                "missing_target",
                "create_managed_projection",
            );
        }
        Err(_) => {
            return without_content(
                false,
                None,
                "unreadable",
                "target_metadata_failed",
                "inspect_target",
            )
        }
    };

    if metadata.file_type().is_symlink() {
        return without_content(
            true,
            None,
            "unmanaged",
            "symlink_target",
            "adopt_or_replace_symlink_target",
        );
    }
    if !metadata.is_file() {
        return without_content(
            true,
            None,
            "unmanaged",
            "non_regular_target",
            "inspect_non_regular_target",
        );
    }

    let unreadable = |issue| {
        without_content(
            true,
            Some(metadata.len()),
            "unreadable",
            issue,
            "inspect_target",
        )
    };
    if metadata.len() > MAX_INPUT_FILE_BYTES {
        return unreadable("target_too_large");
    }
    let bytes = match read_regular_file_bytes_nofollow(&spec.path) {
        Ok(bytes) => bytes,
        Err(_) => return unreadable("target_read_failed"),
    };
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(_) => return unreadable("target_invalid_utf8"),
    };
    if spec.kind == "mcp_config" {
        return inspect_antigravity_mcp_target(spec, &content);
    }
    let lower = content.to_ascii_lowercase();
    let sync_stamp = inspect_sync_stamp(&content);
    let managed = match &sync_stamp {
        SyncStampState::ValidClean { .. } | SyncStampState::TamperedOrEdited => true,
        SyncStampState::Absent => is_managed_agent_rules(&content),
    };
    let legacy = has_legacy_tachi_block(&content);
    let mentions_tachi = lower.contains("tachi");
    let mut issues = detect_harness_issues(&content);
    if matches!(sync_stamp, SyncStampState::TamperedOrEdited) {
        issues.push("instruction_sync_local_edit_drift".to_string());
    }

    let status = if managed {
        "managed"
    } else if legacy {
        issues.push("legacy_tachi_block_without_managed_marker".to_string());
        "legacy_tachi"
    } else {
        "unmanaged"
    };

    let recommended_action = if managed && issues.is_empty() {
        "none".to_string()
    } else if managed {
        "review_managed_block".to_string()
    } else if legacy {
        "adopt_marker_bounded_tachi_block".to_string()
    } else {
        "add_marker_bounded_tachi_block".to_string()
    };

    HarnessTargetStatus {
        host: spec.host.to_string(),
        kind: spec.kind.to_string(),
        path: spec.path.display().to_string(),
        exists: true,
        status: status.to_string(),
        managed,
        mentions_tachi,
        hash: Some(crate::utils::stable_hash(&content)),
        bytes: Some(content.len() as u64),
        lines: Some(content.lines().count()),
        issues,
        recommended_action,
    }
}

fn inspect_antigravity_mcp_target(spec: &HarnessTargetSpec, content: &str) -> HarnessTargetStatus {
    let hash = Some(crate::utils::stable_hash(content));
    let bytes = Some(content.len() as u64);
    let lines = Some(content.lines().count());
    let mentions_tachi = content.to_ascii_lowercase().contains("tachi");

    let parsed: serde_json::Value = match serde_json::from_str(content) {
        Ok(value) => value,
        Err(_) => {
            return HarnessTargetStatus {
                host: spec.host.to_string(),
                kind: spec.kind.to_string(),
                path: spec.path.display().to_string(),
                exists: true,
                status: "unreadable".to_string(),
                managed: false,
                mentions_tachi,
                hash: None,
                bytes,
                lines: None,
                issues: vec!["invalid_mcp_json".to_string()],
                recommended_action: "repair_mcp_config_json".to_string(),
            };
        }
    };

    let binding = classify(&parsed);
    // The entry was written for Tachi when it carries a client header or a
    // binding, even if that binding is only an unexpanded placeholder. Once
    // the parsed entry exists the config mentions Tachi, however the key is
    // spelled (`ta\u0063hi` never appears as a substring).
    let addressed = binding.client || binding.identity;
    let (managed, issues, recommended_action): (bool, Vec<String>, &str) = match binding.state {
        McpBindingState::MissingEntry => (
            false,
            vec!["missing_tachi_mcp_entry".to_string()],
            "configure_tachi_mcp_server",
        ),
        McpBindingState::Disabled => (
            false,
            vec!["tachi_mcp_disabled".to_string()],
            "enable_tachi_mcp_server",
        ),
        McpBindingState::UnexpandedPlaceholder => (
            addressed,
            vec!["unexpanded_workspace_root_placeholder".to_string()],
            "set_literal_x_tachi_workspace_root",
        ),
        McpBindingState::Unbound => (
            addressed,
            vec!["missing_workspace_binding_and_agent_identity".to_string()],
            "set_x_tachi_workspace_root_or_agent_identity",
        ),
        McpBindingState::IdentityOnly => (
            true,
            vec!["unbound_default_session_missing_workspace_root".to_string()],
            "set_x_tachi_workspace_root_or_pass_project_per_call",
        ),
        McpBindingState::WorkspaceBound => (true, Vec::new(), "none"),
    };
    let mentions = binding.state != McpBindingState::MissingEntry || mentions_tachi;
    let status = if managed { "managed" } else { "unmanaged" };

    HarnessTargetStatus {
        host: spec.host.to_string(),
        kind: spec.kind.to_string(),
        path: spec.path.display().to_string(),
        exists: true,
        status: status.to_string(),
        managed,
        mentions_tachi: mentions,
        hash,
        bytes,
        lines,
        issues,
        recommended_action: recommended_action.to_string(),
    }
}

fn detect_harness_issues(content: &str) -> Vec<String> {
    let lower = content.to_ascii_lowercase();
    let mut issues = BTreeSet::new();

    for pattern in [
        "opus 4.6",
        "codex o3",
        "mcp_claude-code",
        "mcp_gemini-cli",
        "tachi_task(action=\"plan\")",
        "tachi_task(action='plan')",
    ] {
        if lower.contains(pattern) {
            issues.insert("stale_or_host_specific_hardcode".to_string());
        }
    }

    if lower.contains("do not directly use run_command")
        || lower.contains("must not directly use run_command")
    {
        issues.insert("host_specific_command_policy".to_string());
    }

    issues.into_iter().collect()
}

fn duplicate_groups(targets: &[HarnessTargetStatus]) -> Vec<DuplicateGroup> {
    let mut by_hash: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for target in targets {
        if let Some(hash) = target.hash.as_deref() {
            by_hash
                .entry(hash.to_string())
                .or_default()
                .push(target.path.clone());
        }
    }

    by_hash
        .into_iter()
        .filter_map(|(hash, paths)| {
            if paths.len() > 1 {
                Some(DuplicateGroup { hash, paths })
            } else {
                None
            }
        })
        .collect()
}

fn annotate_duplicate_targets(targets: &mut [HarnessTargetStatus], groups: &[DuplicateGroup]) {
    let duplicate_paths: BTreeSet<&str> = groups
        .iter()
        .flat_map(|group| group.paths.iter().map(String::as_str))
        .collect();
    for target in targets {
        if duplicate_paths.contains(target.path.as_str()) {
            target.issues.push("duplicate_content".to_string());
            if target.recommended_action == "none" {
                target.recommended_action = "deduplicate_or_confirm_shared_projection".to_string();
            }
        }
    }
}

fn print_harness_report(report: &HarnessStatusReport) {
    println!("Tachi harness status");
    println!("  home: {}", report.home);
    println!("  hosts: {}", report.hosts.join(", "));
    println!(
        "  targets: {} (managed {}, legacy_tachi {}, unmanaged {}, missing {}, unreadable {})",
        report.summary.targets,
        report.summary.managed,
        report.summary.legacy_tachi,
        report.summary.unmanaged,
        report.summary.missing,
        report.summary.unreadable
    );
    println!(
        "  issues: {} across {} duplicate group(s)",
        report.summary.issue_count, report.summary.duplicate_groups
    );
    println!();

    for target in &report.targets {
        let hash = target.hash.as_deref().unwrap_or("-");
        let lines = target
            .lines
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<12} {:<16} {:<13} lines={:<4} hash={}  {}",
            target.host, target.kind, target.status, lines, hash, target.path
        );
        if !target.issues.is_empty() {
            println!("  issues: {}", target.issues.join(", "));
        }
        if target.recommended_action != "none" {
            println!("  action: {}", target.recommended_action);
        }
    }

    if !report.duplicate_groups.is_empty() {
        println!();
        println!("Duplicate content groups:");
        for group in &report.duplicate_groups {
            println!("  {}", group.hash);
            for path in &group.paths {
                println!("    - {path}");
            }
        }
    }

    if let Some(instruction_manifest) = &report.instruction_manifest {
        println!();
        println!("Instruction manifest:");
        println!("  manifest: {}", instruction_manifest.manifest_path);
        println!("  root: {}", instruction_manifest.root);
        println!("  status: {}", instruction_manifest.status);
        println!("  manifest_hash: {}", instruction_manifest.manifest_hash);
        for source in &instruction_manifest.sources {
            let hash = source.hash.as_deref().unwrap_or("-");
            let bytes = source
                .bytes
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  source {:<20} {:<10} exists={} bytes={} hash={} {}",
                source.id, source.status, source.exists, bytes, hash, source.resolved_path
            );
            println!(
                "    audience={} tier={} adapter_version={} budget={} ({} bytes) remediation_owner={}",
                source.audience,
                source.tier,
                source.adapter_version,
                source.density_budget.name,
                source.density_budget.bytes,
                source.remediation_owner
            );
            for carrier in &source.direct_consumers {
                println!(
                    "    direct {:<12} source={} {}",
                    carrier, source.source, source.resolved_path
                );
            }
            for target in &source.targets {
                let hash = target.hash.as_deref().unwrap_or("-");
                let bytes = target
                    .bytes
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "    target {:<12} {:<13} {:<10} projection={} exists={} bytes={} hash={} {}",
                    target.carrier,
                    target.ownership_mode,
                    target.status,
                    target.projection,
                    target.exists,
                    bytes,
                    hash,
                    target.resolved_path
                );
            }
        }
    }

    if let Some(instruction_drift) = &report.instruction_drift {
        println!();
        println!("Instruction drift sentinel:");
        println!("  status: {}", instruction_drift.status);
        println!(
            "  findings: {} (incomplete {}, parity {}, density {}, audience_leak {}, unreadable_inputs {})",
            instruction_drift.summary.findings,
            instruction_drift.summary.incomplete,
            instruction_drift.summary.parity_drift,
            instruction_drift.summary.density_overrun,
            instruction_drift.summary.audience_leak,
            instruction_drift.summary.unreadable_inputs
        );
        for finding in &instruction_drift.manifest_findings {
            println!(
                "  - [manifest] surface={} role={} check={}",
                finding.surface_id, finding.role, finding.check_kind
            );
            println!("    declared_path: {}", finding.declared_path);
            if let Some(carrier) = &finding.carrier {
                println!("    carrier: {carrier}");
            }
            println!("    evidence: {}", finding.evidence_span);
        }
        for finding in &instruction_drift.findings {
            println!(
                "  - [{}] source={} revision={} check={}",
                finding.remediation_owner,
                finding.source_id,
                finding.source_revision,
                finding.check_kind
            );
            println!("    evidence: {}", finding.evidence_span);
            if let Some(target_path) = &finding.target_path {
                println!(
                    "    target={} hash={}",
                    target_path,
                    finding.target_hash.as_deref().unwrap_or("-")
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_home(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        crate::utils::test_fixture_path(format!("tachi-{name}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn harness_status_detects_legacy_and_duplicate_antigravity_workflows() {
        let home = temp_home("harness-status");
        let codex = home.join(".codex");
        let ag = home
            .join(".gemini")
            .join("antigravity")
            .join("global_workflows");
        let ag_backup = home
            .join(".gemini")
            .join("antigravity-backup")
            .join("global_workflows");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&ag).unwrap();
        std::fs::create_dir_all(&ag_backup).unwrap();
        std::fs::write(
            codex.join("AGENTS.md"),
            "<!-- TACHI:HARNESS:START -->\nmanaged rules\n<!-- TACHI:HARNESS:END -->\n",
        )
        .unwrap();
        let stale = "Tachi rules\nAntigravity Opus 4.6\nmcp_claude-code_run\n";
        std::fs::write(ag.join("multi-agent.md"), stale).unwrap();
        std::fs::write(ag_backup.join("multi-agent.md"), stale).unwrap();

        let report =
            build_harness_report(&home, &["codex".to_string(), "antigravity".to_string()]).unwrap();

        assert_eq!(report.summary.managed, 1);
        assert_eq!(report.summary.legacy_tachi, 2);
        assert_eq!(report.duplicate_groups.len(), 1);
        assert!(report.targets.iter().any(|target| target
            .issues
            .contains(&"stale_or_host_specific_hardcode".to_string())));

        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn harness_status_only_groups_targets_with_readable_utf8_content() {
        let home = temp_home("harness-unreadable");
        let fixtures = [
            (".codex/AGENTS.md", vec![0xff]),
            (
                ".gemini/GEMINI.md",
                vec![b'x'; MAX_INPUT_FILE_BYTES as usize + 1],
            ),
            (".claude/CLAUDE.md", Vec::new()),
            (".claude/AGENTS.md", Vec::new()),
        ];
        for (relative, bytes) in fixtures {
            let path = home.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        let report =
            build_harness_report(&home, &["codex".into(), "gemini".into(), "claude".into()])
                .unwrap();
        assert_eq!(report.summary.unreadable, 2);
        assert_eq!(report.summary.unmanaged, 2);
        assert_eq!(report.duplicate_groups.len(), 1);
        assert_eq!(report.duplicate_groups[0].paths.len(), 2);
        for target in &report.targets {
            if target.host == "claude" {
                assert_eq!(target.lines, Some(0));
                assert!(target.hash.is_some());
                assert!(target
                    .issues
                    .iter()
                    .any(|issue| issue == "duplicate_content"));
                continue;
            }
            assert!(target.exists);
            assert_eq!(target.status, "unreadable");
            let (issue, bytes) = match target.host.as_str() {
                "codex" => ("target_invalid_utf8", 1),
                "gemini" => ("target_too_large", MAX_INPUT_FILE_BYTES + 1),
                unexpected => panic!("unexpected host {unexpected}"),
            };
            assert_eq!(target.issues, [issue]);
            assert_eq!(target.bytes, Some(bytes));
            assert!(target.hash.is_none() && target.lines.is_none());
            assert_eq!(target.recommended_action, "inspect_target");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn harness_status_distinguishes_metadata_errors_from_missing_targets() {
        let home = temp_home("harness-metadata");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".codex"), "parent is a regular file").unwrap();

        let report = build_harness_report(&home, &["codex".into(), "gemini".into()]).unwrap();
        assert_eq!(report.summary.unreadable, 1);
        assert_eq!(report.summary.missing, 1);
        let target = report.targets.iter().find(|t| t.host == "codex").unwrap();
        assert_eq!(target.issues, ["target_metadata_failed"]);
        assert!(!target.exists);
        assert!(target.hash.is_none() && target.bytes.is_none() && target.lines.is_none());
        let missing = report.targets.iter().find(|t| t.host == "gemini").unwrap();
        assert!(!missing.exists);
        assert_eq!(missing.issues, ["missing_target"]);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn legacy_harness_report_omits_optional_instruction_manifest_section() {
        let home = temp_home("legacy-shape");
        let report = build_harness_report(&home, &[]).expect("legacy report");
        let value = serde_json::to_value(report).expect("legacy JSON");
        assert!(value.get("instruction_manifest").is_none());
        assert!(value.get("instruction_drift").is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn harness_status_reports_wizard_written_rules_as_managed() {
        let home = temp_home("wizard-managed");
        let codex = home.join(".codex");
        let claude = home.join(".claude");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&claude).unwrap();

        crate::bootstrap::setup_wizard::agent_rules::install_agent_memory_rules(&home).unwrap();

        let report =
            build_harness_report(&home, &["codex".to_string(), "claude".to_string()]).unwrap();

        assert_eq!(report.summary.legacy_tachi, 0);
        assert!(report.summary.managed >= 2);
        for target in &report.targets {
            if target.exists {
                assert_eq!(
                    target.status, "managed",
                    "target {} should be managed",
                    target.path
                );
                assert!(target.managed);
                assert!(!target
                    .issues
                    .contains(&"legacy_tachi_block_without_managed_marker".to_string()));
            }
        }

        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn harness_status_does_not_flag_casual_prose_as_legacy_tachi() {
        let home = temp_home("prose-unmanaged");
        let claude = home.join(".claude");
        std::fs::create_dir_all(&claude).unwrap();

        let prose =
            "# Project Guidelines\nWe work on the tachi repo. Run `cargo test` for tachi crates.\n";
        std::fs::write(claude.join("CLAUDE.md"), prose).unwrap();

        let report = build_harness_report(&home, &["claude".to_string()]).unwrap();

        let claude_md = report
            .targets
            .iter()
            .find(|t| t.kind == "claude_md")
            .unwrap();
        assert_eq!(claude_md.status, "unmanaged");
        assert!(!claude_md.managed);
        assert!(claude_md.mentions_tachi);
        assert!(!claude_md
            .issues
            .contains(&"legacy_tachi_block_without_managed_marker".to_string()));
        assert_eq!(
            claude_md.recommended_action,
            "add_marker_bounded_tachi_block"
        );
        assert_eq!(report.summary.legacy_tachi, 0);
        assert_eq!(report.summary.unmanaged, 1);

        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn harness_status_recognizes_synced_instruction_stamps_and_detects_local_edits() {
        let root = temp_home("sync-status");
        let home = root.join("home");
        let bundle = root.join("bundle");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(bundle.join("constitution")).unwrap();
        std::fs::create_dir_all(bundle.join("adapters/claude")).unwrap();
        std::fs::write(bundle.join("constitution/core.md"), "# Core\n").unwrap();
        std::fs::write(bundle.join("adapters/claude/CLAUDE.md"), "# Claude\n").unwrap();
        std::fs::write(
            bundle.join("bundle.json"),
            r#"{
  "schema_version": "tachi.instruction_bundle.v1",
  "revision": "2026-11-28.1",
  "constitution": {
    "source": "constitution/core.md",
    "target": ".agents/constitution/core.md",
    "max_bytes": 4096
  },
  "targets": [
    {
      "id": "claude-global-md",
      "host": "claude",
      "source": "adapters/claude/CLAUDE.md",
      "target": ".claude/CLAUDE.md",
      "include_constitution_import": true,
      "include_machine_local": false,
      "max_bytes": 4096
    }
  ]
}"#,
        )
        .unwrap();

        run_sync(&SyncOptions {
            source_dir: Some(bundle),
            machine_local: None,
            hosts: vec![],
            home: Some(home.clone()),
            adopt: false,
        })
        .expect("sync succeeds");

        let clean =
            build_harness_report(&home, &["constitution".to_string(), "claude".to_string()])
                .expect("status report");
        let core = clean
            .targets
            .iter()
            .find(|t| t.kind == "constitution")
            .unwrap();
        assert_eq!(core.status, "managed");
        assert!(core.issues.is_empty());

        let claude_path = home.join(".claude/CLAUDE.md");
        let edited = format!(
            "{}# manual edit\n",
            std::fs::read_to_string(&claude_path).unwrap()
        );
        std::fs::write(&claude_path, edited).unwrap();

        let drifted = build_harness_report(&home, &["claude".to_string()]).expect("drifted report");
        let claude_md = drifted
            .targets
            .iter()
            .find(|t| t.kind == "claude_md")
            .unwrap();
        assert_eq!(claude_md.status, "managed");
        assert!(claude_md
            .issues
            .contains(&"instruction_sync_local_edit_drift".to_string()));
        assert_eq!(claude_md.recommended_action, "review_managed_block");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn harness_status_detects_antigravity_mcp_workspace_binding_gaps() {
        let home = temp_home("antigravity-mcp-gap");
        let cfg_dir = home.join(".gemini").join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let mcp_path = cfg_dir.join("mcp_config.json");

        std::fs::write(
            &mcp_path,
            r#"{"mcpServers":{"tachi":{"serverUrl":"http://127.0.0.1:6919/mcp","headers":{"x-tachi-client":"antigravity"}}}}"#,
        )
        .unwrap();
        let unscoped = build_harness_report(&home, &["antigravity".to_string()]).unwrap();
        let mcp_target = unscoped
            .targets
            .iter()
            .find(|t| t.kind == "mcp_config")
            .expect("mcp_config target");
        assert_eq!(mcp_target.status, "managed");
        assert_eq!(
            mcp_target.issues,
            vec!["missing_workspace_binding_and_agent_identity"]
        );

        std::fs::write(
            &mcp_path,
            r#"{"mcpServers":{"tachi":{"serverUrl":"http://127.0.0.1:6919/mcp","headers":{"x-tachi-client":"antigravity","x-tachi-agent-identity":"antigravity"}}}}"#,
        )
        .unwrap();
        let dynamic_only = build_harness_report(&home, &["antigravity".to_string()]).unwrap();
        let mcp_target = dynamic_only
            .targets
            .iter()
            .find(|t| t.kind == "mcp_config")
            .unwrap();
        assert_eq!(
            mcp_target.issues,
            vec!["unbound_default_session_missing_workspace_root"]
        );

        std::fs::write(
            &mcp_path,
            r#"{"mcpServers":{"tachi":{"serverUrl":"http://127.0.0.1:6919/mcp","headers":{"x-tachi-client":"antigravity","x-tachi-workspace-root":"/work/repo"}}}}"#,
        )
        .unwrap();
        let bound = build_harness_report(&home, &["antigravity".to_string()]).unwrap();
        let mcp_target = bound
            .targets
            .iter()
            .find(|t| t.kind == "mcp_config")
            .unwrap();
        assert!(mcp_target.issues.is_empty());
        assert_eq!(mcp_target.recommended_action, "none");

        let _ = std::fs::remove_dir_all(home);
    }

    /// The structured result must not depend on how the JSON spells the key.
    #[test]
    fn harness_status_reports_an_escaped_tachi_entry_as_present() {
        let home = temp_home("antigravity-escaped-key");
        let cfg_dir = home.join(".gemini").join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("mcp_config.json"),
            r#"{"mcpServers":{"ta\u0063hi":{}}}"#,
        )
        .unwrap();

        let report = build_harness_report(&home, &["antigravity".to_string()]).unwrap();

        let mcp_target = report
            .targets
            .iter()
            .find(|t| t.kind == "mcp_config")
            .expect("mcp_config target");
        assert!(mcp_target.mentions_tachi, "the parsed entry exists");
        assert_eq!(
            mcp_target.issues,
            vec!["missing_workspace_binding_and_agent_identity"]
        );
        let _ = std::fs::remove_dir_all(home);
    }
}
