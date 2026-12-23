use crate::shared_defs::{
    is_managed_agent_rules, ordered_marker_range, AGENT_RULES_END, AGENT_RULES_START,
    HARNESS_MARKER_END, HARNESS_MARKER_START,
};
use std::error::Error;
use std::path::{Path, PathBuf};

pub(crate) fn has_legacy_tachi_block(content: &str) -> bool {
    if is_managed_agent_rules(content) {
        return false;
    }
    content.lines().any(|line| {
        let line = line.trim();
        line == AGENT_RULES_START
            || line == AGENT_RULES_END
            || matches!(
                line.to_ascii_lowercase().as_str(),
                "## tachi memory rules"
                    | "### tachi memory rules"
                    | "tachi rules"
                    | "# tachi rules"
                    | "## tachi rules"
                    | "### tachi rules"
            )
    })
}

pub(crate) fn agent_memory_rules_body() -> String {
    format!(
        "## Tachi Memory Rules\n\n\
### Project memory with `tachi_memory`\n\
Check the instance and workspace binding first. Omit project in bound sessions. Never substitute global memory for missing project access. Writes require owner authorization and host permission.\n\
- `action=\"briefing\"` resumes work after handoff or context loss.\n\
- `action=\"ask\"` returns evidence only. Interpret sources yourself, flag gaps and verify live state.\n\
- `action=\"save\"` records one confirmed decision, explicit correction or verified reusable result. For project decisions set project scope and storage_scope and use category `decision`. Supply minimal text, a specific path, a short summary and verified references when available. Verify the prior ID with `get` before using `supersedes`.\n\
- `action=\"checkpoint\"` records progress, gaps and next steps at a milestone, pause or handoff.\n\
Check receipts. The legacy OpenClaw `agent_end` auto-capture adapter is retired. Never save secrets or raw transcripts. Reserve `action=\"extract_facts\"` for explicit bulk imports (LLM processing and writes).\n\n\
### Project lifecycle (issue/PR/flow work)\n\
- When a `flow_id`, `issue_ref`, or `pr_ref` exists, run `tachi_task` with `action=\"status\"` before handing off issue/PR work or reporting completion.\n\
- Treat the nested `status.cycle` view as read-only lifecycle state; follow its `next_action`.\n\n\
### Delegation — native subagent first\n\
- Use the host harness's native subagent for ordinary local delegation. Tachi remains memory, policy, claims, ledger, receipts, and eval.\n\
- `tachi_task` no longer owns worker launch (`action=\"dispatch\"`/`wait`/`cancel` were removed): use the host harness's native subagent, or `tachi_staff(action=\"start\", task=..., staffing_reason=\"durable_cross_session\")` for an explicit durable/remote exception. `staffing_reason` is a REQUIRED typed value: explicit_user_request | durable_cross_session | cross_device_remote | native_subagent_unavailable. Tachi availability, parallelism, tracking, or vendor choice alone is not a reason.\n"
    )
}

pub(crate) fn agent_memory_rules_block() -> String {
    format!(
        "{HARNESS_MARKER_START}\n\
{AGENT_RULES_START}\n\
{}\
{AGENT_RULES_END}\n\
{HARNESS_MARKER_END}\n",
        agent_memory_rules_body()
    )
}

fn cursor_memory_rules_mdc(block: &str) -> String {
    format!(
        "---\n\
description: Tachi project memory (briefing, ask, save, checkpoint)\n\
globs:\n\
alwaysApply: true\n\
---\n\n\
{block}"
    )
}

#[cfg(target_os = "macos")]
fn windsurf_rule_markdown(block: &str) -> String {
    format!(
        "---\n\
trigger: always_on\n\
description: Tachi project memory (briefing, ask, save, checkpoint)\n\
---\n\n\
{block}"
    )
}

fn find_managed_block_range(existing: &str) -> Option<(usize, usize)> {
    ordered_marker_range(existing, HARNESS_MARKER_START, HARNESS_MARKER_END)
        .or_else(|| ordered_marker_range(existing, AGENT_RULES_START, AGENT_RULES_END))
}

pub(super) fn merge_managed_block(existing: &str, block: &str) -> String {
    if let Some((start, end)) = find_managed_block_range(existing) {
        let mut out = String::new();
        out.push_str(&existing[..start]);
        out.push_str(block.trim_end());
        out.push('\n');
        out.push_str(&existing[end..]);
        return out;
    }

    let mut out = existing.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
    }
    out.push_str(block.trim_end());
    out.push('\n');
    out
}

pub(crate) fn install_agent_memory_rules(home: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let markdown_candidates = [
        home.join(".claude").join("CLAUDE.md"),
        home.join(".codex").join("AGENTS.md"),
        home.join(".gemini").join("GEMINI.md"),
    ];
    let block = agent_memory_rules_block();
    let mut updated = Vec::new();
    for path in markdown_candidates {
        let Some(parent) = path.parent() else {
            continue;
        };
        if !parent.exists() {
            continue;
        }
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let merged = merge_managed_block(&existing, &block);
        if merged != existing {
            std::fs::write(&path, merged)?;
            updated.push(path);
        }
    }

    let cursor_dir = home.join(".cursor");
    if cursor_dir.exists() {
        let rules_dir = cursor_dir.join("rules");
        std::fs::create_dir_all(&rules_dir)?;
        let path = rules_dir.join("tachi-memory.mdc");
        let mdc = cursor_memory_rules_mdc(block.trim());
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if existing != mdc {
            std::fs::write(&path, mdc)?;
            updated.push(path);
        }
    }

    let windsurf_global = home
        .join(".codeium")
        .join("windsurf")
        .join("memories")
        .join("global_rules.md");
    if let Some(parent) = windsurf_global.parent() {
        if parent.exists() {
            let existing = std::fs::read_to_string(&windsurf_global).unwrap_or_default();
            let merged = merge_managed_block(&existing, &block);
            if merged != existing {
                std::fs::write(&windsurf_global, merged)?;
                updated.push(windsurf_global);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let windsurf_system = home
            .join("Library")
            .join("Application Support")
            .join("Windsurf")
            .join("rules")
            .join("tachi-memory.md");
        if let Some(parent) = windsurf_system.parent() {
            if parent.exists() {
                let md = windsurf_rule_markdown(block.trim());
                let existing = std::fs::read_to_string(&windsurf_system).unwrap_or_default();
                if existing != md {
                    std::fs::write(&windsurf_system, md)?;
                    updated.push(windsurf_system);
                }
            }
        }
    }

    Ok(updated)
}
