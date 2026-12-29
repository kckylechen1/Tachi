//! Cross-workspace read-only external harness activity view (`ADR-031` §4).
//!
//! Off by default, opt-in per named harness (`codex`, `claude`, `dsh`, `zcode`, `reiclaw`)
//! via owner-local `$TACHI_HOME/harness_activity.json`. Returns metadata only
//! (no prompts, transcripts, tool outputs, or credentials). Quiet sessions are
//! reported as `no_recent_activity`, never `done`.

use super::consent::{
    enroll_client, load_config, parse_harness_list, revoke_client, update_config_locked,
    ActivityHarness, HarnessActivityConfig,
};
use super::{claude, codex, dsh, reiclaw, zcode};
use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;
use tachi_bootstrap::cli::HarnessActivityArgs;

pub(crate) const CONTRACT: &str = "tachi.harness_activity.v1";
pub(crate) const DEFAULT_LIMIT: usize = 20;
pub(crate) const MAX_LIMIT: usize = 100;
pub(crate) const DEFAULT_ACTIVE_WINDOW_SECS: u64 = 300;
pub(crate) const MIN_ACTIVE_WINDOW_SECS: u64 = 30;
pub(crate) const MAX_ACTIVE_WINDOW_SECS: u64 = 3600;
const MAX_TITLE_CHARS: usize = 120;
const MAX_WORKSPACE_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ObservedActivityState {
    ActiveRecently,
    NoRecentActivity,
    Unavailable,
}

#[derive(Clone, Debug)]
pub(super) struct ActivityCandidate {
    pub harness: ActivityHarness,
    pub session_id: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub workspace: Option<String>,
    pub started_at: Option<jiff::Timestamp>,
    pub last_activity_at: Option<jiff::Timestamp>,
    pub unavailable_reason: Option<&'static str>,
    pub open_ref: String,
}

#[derive(Default, Debug)]
pub(super) struct ActivityScan {
    pub sessions: usize,
    pub unavailable_sessions: usize,
    pub truncated: bool,
    pub items: Vec<ActivityCandidate>,
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub(crate) struct ActivityItem {
    pub harness: ActivityHarness,
    pub session_id: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub workspace: Option<String>,
    pub started_at: Option<String>,
    pub last_activity_at: Option<String>,
    pub observed_state: ObservedActivityState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<&'static str>,
    pub open_ref: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct HarnessActivityCoverage {
    pub enabled: bool,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

impl HarnessActivityCoverage {
    fn disabled() -> Self {
        Self {
            enabled: false,
            state: "disabled",
            reason: None,
            sessions: None,
            unavailable_sessions: None,
            truncated: None,
        }
    }

    fn unavailable(reason: String) -> Self {
        Self {
            enabled: true,
            state: "unavailable",
            reason: Some(reason),
            sessions: None,
            unavailable_sessions: None,
            truncated: None,
        }
    }

    fn ok(scan: &ActivityScan) -> Self {
        Self {
            enabled: true,
            state: "ok",
            reason: None,
            sessions: Some(scan.sessions),
            unavailable_sessions: Some(scan.unavailable_sessions),
            truncated: Some(scan.truncated),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct HarnessActivityReport {
    pub contract: &'static str,
    pub observed_at: String,
    pub active_window_secs: u64,
    pub enabled_harnesses: Vec<ActivityHarness>,
    pub harnesses: BTreeMap<ActivityHarness, HarnessActivityCoverage>,
    pub more: bool,
    pub items: Vec<ActivityItem>,
}

#[derive(Clone, Debug)]
pub(crate) struct ActivityQuery {
    pub harnesses: Vec<ActivityHarness>,
    pub limit: usize,
    pub active_window_secs: u64,
}

pub(super) fn system_time_to_timestamp(time: SystemTime) -> Option<jiff::Timestamp> {
    jiff::Timestamp::try_from(time).ok()
}

fn secret_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            Regex::new(
                r"\b(?:sk-[A-Za-z0-9_-]{12,}|gh[pousr]_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{16,}|AIza[0-9A-Za-z_-]{20,}|AKIA[0-9A-Z]{12,}|xox[baprs]-[A-Za-z0-9-]{12,}|tha_[0-9a-f]{32,})\b",
            )
            .expect("valid token regex"),
            Regex::new(
                r"(?i)\b(?:authorization\s*:\s*bearer|bearer\s+[A-Za-z0-9._~+/=-]{12,}|(?:api[_-]?key|secret|password|passwd|access[_-]?token|refresh[_-]?token)\s*[:=]\s*\S+)",
            )
            .expect("valid secret assignment regex"),
            Regex::new(r"[a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]+:[^/\s@]+@")
                .expect("valid URL credential regex"),
        ]
    })
}

pub(super) fn sanitize_activity_title(raw: &str) -> Option<String> {
    let raw_lower = raw.to_ascii_lowercase();
    if raw_lower.contains("<think") || raw_lower.contains("</think>") {
        return None;
    }
    if secret_patterns().iter().any(|re| re.is_match(raw)) {
        return None;
    }
    let scrubbed = crate::memory_search_ops::scrub_generated_memory_text(raw);
    let lower = scrubbed.to_ascii_lowercase();
    if lower.contains("<think") || lower.contains("</think>") {
        return None;
    }
    if secret_patterns().iter().any(|re| re.is_match(&scrubbed)) {
        return None;
    }
    let mut normalized = String::new();
    let mut pending_space = false;
    for ch in scrubbed.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !normalized.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(ch);
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_TITLE_CHARS).collect())
}

pub(super) fn sanitize_workspace(raw: &str) -> Option<(String, Option<String>)> {
    if raw.is_empty() || raw.len() > MAX_WORKSPACE_BYTES || raw.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return None;
    }
    let project = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(sanitize_activity_title);
    Some((raw.to_owned(), project))
}

fn observe_state(
    candidate: &ActivityCandidate,
    observed_at: jiff::Timestamp,
    active_window_secs: u64,
) -> ObservedActivityState {
    if candidate.unavailable_reason.is_some() {
        return ObservedActivityState::Unavailable;
    }
    let Some(last) = candidate.last_activity_at else {
        return ObservedActivityState::NoRecentActivity;
    };
    let elapsed_secs = observed_at.as_second().saturating_sub(last.as_second());
    if elapsed_secs <= active_window_secs as i64 {
        ObservedActivityState::ActiveRecently
    } else {
        ObservedActivityState::NoRecentActivity
    }
}

pub(crate) fn query_activity_at(
    tachi_home: &Path,
    user_home: &Path,
    query: &ActivityQuery,
    observed_at: jiff::Timestamp,
) -> Result<HarnessActivityReport, String> {
    let config = load_config(tachi_home)?;
    Ok(query_activity_with_config(
        &config,
        tachi_home,
        user_home,
        query,
        observed_at,
    ))
}

pub(crate) fn query_activity(
    tachi_home: &Path,
    user_home: &Path,
    query: &ActivityQuery,
) -> Result<HarnessActivityReport, String> {
    query_activity_at(tachi_home, user_home, query, jiff::Timestamp::now())
}

pub(crate) fn query_activity_with_config(
    config: &HarnessActivityConfig,
    tachi_home: &Path,
    user_home: &Path,
    query: &ActivityQuery,
    observed_at: jiff::Timestamp,
) -> HarnessActivityReport {
    let requested: Vec<ActivityHarness> = if query.harnesses.is_empty() {
        ActivityHarness::ALL.to_vec()
    } else {
        query.harnesses.clone()
    };
    let mut harnesses = BTreeMap::new();
    let mut candidates = Vec::new();
    for harness in requested {
        if !config.enabled_harnesses.contains(&harness) {
            harnesses.insert(harness, HarnessActivityCoverage::disabled());
            continue;
        }
        let result = match harness {
            ActivityHarness::Codex => codex::scan_activity(&user_home.join(".codex"), observed_at),
            ActivityHarness::Claude => {
                claude::scan_activity(&user_home.join(".claude/projects"), observed_at)
            }
            ActivityHarness::Dsh => dsh::scan_activity(&user_home.join(".dsh"), observed_at),
            ActivityHarness::Reiclaw => reiclaw::scan_activity(tachi_home, observed_at),
            ActivityHarness::Zcode => zcode::scan_activity(&user_home.join(".zcode"), observed_at),
        };
        match result {
            Ok(scan) => {
                harnesses.insert(harness, HarnessActivityCoverage::ok(&scan));
                candidates.extend(scan.items);
            }
            Err(reason) => {
                harnesses.insert(harness, HarnessActivityCoverage::unavailable(reason));
            }
        }
    }

    candidates.sort_unstable_by(|a, b| {
        b.last_activity_at
            .cmp(&a.last_activity_at)
            .then_with(|| b.started_at.cmp(&a.started_at))
            .then_with(|| a.harness.cmp(&b.harness))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let more = candidates.len() > query.limit;
    let items = candidates
        .into_iter()
        .take(query.limit)
        .map(|candidate| {
            let observed_state = observe_state(&candidate, observed_at, query.active_window_secs);
            ActivityItem {
                harness: candidate.harness,
                session_id: candidate.session_id,
                title: candidate.title,
                project: candidate.project,
                workspace: candidate.workspace,
                started_at: candidate.started_at.map(|t| t.to_string()),
                last_activity_at: candidate.last_activity_at.map(|t| t.to_string()),
                observed_state,
                unavailable_reason: candidate.unavailable_reason,
                open_ref: candidate.open_ref,
            }
        })
        .collect();

    HarnessActivityReport {
        contract: CONTRACT,
        observed_at: observed_at.to_string(),
        active_window_secs: query.active_window_secs,
        enabled_harnesses: config.enabled_harnesses.iter().copied().collect(),
        harnesses,
        more,
        items,
    }
}

fn resolve_tachi_home(explicit: Option<PathBuf>, resolved_home: &Path) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if !path.is_absolute() {
            return Err("--tachi-home must be an absolute path".into());
        }
        return Ok(path);
    }
    if let Some(env) = std::env::var_os("TACHI_HOME") {
        let path = PathBuf::from(env);
        if path.is_absolute() {
            return Ok(path);
        }
    }
    Ok(resolved_home.join(".tachi"))
}

fn format_human(report: &HarnessActivityReport) -> String {
    let mut lines = Vec::new();
    let enabled = if report.enabled_harnesses.is_empty() {
        "none (all disabled)".to_owned()
    } else {
        report
            .enabled_harnesses
            .iter()
            .map(|h| h.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    lines.push(format!(
        "Harness activity @ {} (window={}s, enabled: {})",
        report.observed_at, report.active_window_secs, enabled
    ));
    for (harness, cov) in &report.harnesses {
        match cov.state {
            "disabled" => lines.push(format!("  - {harness}: disabled")),
            "unavailable" => lines.push(format!(
                "  - {harness}: unavailable ({})",
                cov.reason.as_deref().unwrap_or("unknown")
            )),
            _ => lines.push(format!(
                "  - {harness}: {} sessions ({} unavailable{})",
                cov.sessions.unwrap_or(0),
                cov.unavailable_sessions.unwrap_or(0),
                if cov.truncated.unwrap_or(false) {
                    ", truncated"
                } else {
                    ""
                }
            )),
        }
    }
    if report.items.is_empty() {
        lines.push("No sessions returned.".to_owned());
    } else {
        for item in &report.items {
            let state = match item.observed_state {
                ObservedActivityState::ActiveRecently => "active_recently",
                ObservedActivityState::NoRecentActivity => "no_recent_activity",
                ObservedActivityState::Unavailable => "unavailable",
            };
            let title = item.title.as_deref().unwrap_or("(no metadata title)");
            let project = item.project.as_deref().unwrap_or("-");
            let last = item.last_activity_at.as_deref().unwrap_or("-");
            lines.push(format!(
                "  [{state}] {}/{} project={project} last={last} title={title}",
                item.harness, item.session_id
            ));
        }
        if report.more {
            lines.push("  ... more sessions available (increase --limit)".to_owned());
        }
    }
    lines.join("\n")
}

pub(crate) fn run_activity(args: &HarnessActivityArgs) -> Result<(), Box<dyn std::error::Error>> {
    let home = crate::utils::resolve_home_arg(args.home.clone())?;
    let tachi_home = resolve_tachi_home(args.tachi_home.clone(), &home)?;

    if let Some(client_id) = args.enroll_client.as_deref() {
        let receipt = enroll_client(&tachi_home, client_id)?;
        println!("{}", serde_json::to_string_pretty(&receipt)?);
        return Ok(());
    }

    if !args.enable.is_empty() || !args.disable.is_empty() || args.revoke_client.is_some() {
        let updated = match args.revoke_client.as_deref() {
            Some(id) if args.enable.is_empty() && args.disable.is_empty() => {
                revoke_client(&tachi_home, id)?
            }
            revoke => update_config_locked(&tachi_home, |config| {
                config
                    .enabled_harnesses
                    .extend(parse_harness_list(&args.enable)?);
                for h in parse_harness_list(&args.disable)? {
                    config.enabled_harnesses.remove(&h);
                }
                if let Some(id) = revoke {
                    config.revoke(id)?;
                }
                Ok(config.clone())
            })?,
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "contract": "tachi.harness_activity_config.v1",
                "enabled_harnesses": updated.enabled_harnesses,
                "enrolled_clients": updated.client_tokens.keys().collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }

    let harnesses = parse_harness_list(&args.harness)?;
    let query = ActivityQuery {
        harnesses,
        limit: usize::from(args.limit.unwrap_or(DEFAULT_LIMIT as u8)),
        active_window_secs: args
            .active_window_secs
            .unwrap_or(DEFAULT_ACTIVE_WINDOW_SECS),
    };
    let report = query_activity(&tachi_home, &home, &query)?;
    if args.human {
        println!("{}", format_human(&report));
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::consent::save_config;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn seed_all_harnesses(home: &Path, now_ms: i64) {
        let old_iso = jiff::Timestamp::from_millisecond(now_ms - 7_200_000)
            .unwrap()
            .to_string();
        let now_iso = jiff::Timestamp::from_millisecond(now_ms - 30_000)
            .unwrap()
            .to_string();

        // Codex fixture
        let codex_id = "00000000-0000-4000-8000-000000000011";
        let codex_sub_id = "00000000-0000-4000-8000-000000000012";
        let codex_corrupt_id = "00000000-0000-4000-8000-000000000013";
        let codex_dir = home.join(".codex/sessions/2026/12/23");
        fs::create_dir_all(&codex_dir).unwrap();
        let meta = json!({"timestamp": old_iso, "type": "session_meta", "payload": {"id": codex_id, "cwd": "/tmp/alpha", "source": "cli"}});
        let msg = json!({"timestamp": now_iso, "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "CODEX_SECRET_PROMPT_DO_NOT_LEAK sk-live1234567890abcdef"}]}});
        fs::write(
            codex_dir.join(format!("rollout-2026-12-23-{codex_id}.jsonl")),
            format!("{meta}\n{msg}\n"),
        )
        .unwrap();
        let sub_meta = json!({"timestamp": now_iso, "type": "session_meta", "payload": {"id": codex_sub_id, "cwd": "/tmp/alpha", "source": {"subagent": {}}}});
        fs::write(
            codex_dir.join(format!("rollout-2026-12-23-{codex_sub_id}.jsonl")),
            format!("{sub_meta}\n"),
        )
        .unwrap();
        fs::write(
            codex_dir.join(format!("rollout-2026-12-23-{codex_corrupt_id}.jsonl")),
            "not-json\n",
        )
        .unwrap();
        fs::write(
            home.join(".codex/session_index.jsonl"),
            format!(
                "{}\n",
                json!({"id": codex_id, "thread_name": "Codex Refactor Task", "updated_at": now_iso})
            ),
        )
        .unwrap();

        // Claude fixture
        let claude_id = "e275ad2e-032d-4a00-b910-776d27ac7b96";
        let claude_dir = home.join(".claude/projects/proj-beta");
        let claude_sub = claude_dir.join(claude_id).join("subagents");
        fs::create_dir_all(&claude_sub).unwrap();
        fs::write(
            claude_sub.join("agent-a.jsonl"),
            format!(
                "{}\n",
                json!({"sessionId": claude_id, "cwd": "/tmp/beta", "type": "user", "message": {"role": "user", "content": "SUBAGENT_SECRET"}})
            ),
        )
        .unwrap();
        let claude_lines = [
            json!({"sessionId": claude_id, "cwd": "/tmp/beta", "timestamp": old_iso, "type": "user", "message": {"role": "user", "content": "CLAUDE_SECRET_PROMPT_DO_NOT_LEAK"}}),
            json!({"sessionId": claude_id, "type": "custom-title", "customTitle": "Claude Review Session", "timestamp": old_iso}),
            json!({"sessionId": claude_id, "type": "assistant", "timestamp": old_iso, "message": {"role": "assistant", "content": "CLAUDE_SECRET_REPLY"}}),
        ];
        fs::write(
            claude_dir.join(format!("{claude_id}.jsonl")),
            claude_lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        // DSH fixture (v4 preferred over v2; subagent skipped; projcache titleInput never read)
        let dsh_id = "session-099d1cc8-429e-43e7-95f6-0c99e759d22b";
        let dsh_sub = "session-subagent-1111";
        let dsh_dir = home.join(".dsh/sessions/--tmp-gamma--").join(dsh_id);
        let dsh_sub_dir = home.join(".dsh/sessions/--tmp-gamma--").join(dsh_sub);
        let projcache = home.join(".dsh/storages/session_projcache/sessions");
        fs::create_dir_all(&dsh_dir).unwrap();
        fs::create_dir_all(&dsh_sub_dir).unwrap();
        fs::create_dir_all(&projcache).unwrap();
        let created_ms = now_ms - 60_000;
        let v2_hdr = json!({"type": "session", "version": 2, "id": dsh_id, "createdAt": created_ms, "cwd": "/tmp/old-gamma", "isSeeded": false, "delegationDepth": 0});
        let v4_hdr = json!({"type": "session", "version": 4, "id": dsh_id, "createdAt": created_ms, "cwd": "/tmp/gamma", "isSeeded": false, "delegationDepth": 0});
        let v4_body = json!({"type": "message", "text": "DSH_SECRET_EVENT_BODY"});
        fs::write(dsh_dir.join("session.v2.jsonl"), format!("{v2_hdr}\n")).unwrap();
        fs::write(
            dsh_dir.join("session.v4.jsonl"),
            format!("{v4_hdr}\n{v4_body}\n"),
        )
        .unwrap();
        let sub_hdr = json!({"type": "session", "version": 4, "id": dsh_sub, "createdAt": created_ms, "cwd": "/tmp/gamma", "isSeeded": false, "origin": "subagent", "delegationDepth": 1});
        fs::write(dsh_sub_dir.join("session.v4.jsonl"), format!("{sub_hdr}\n")).unwrap();
        let cache = json!({
            "version": 1,
            "record": {
                "identity": {
                    "formatVersion": 4,
                    "createdAt": created_ms,
                    "cwd": "/tmp/gamma",
                    "isSeeded": false,
                    "inheritedEventCount": 0
                },
                "rows": {
                    "title": {"ver": 1, "seq": 5, "val": "DSH Build Fix"},
                    "titleInput": {"ver": 3, "seq": 5, "val": {"first": "DSH_SECRET_TITLE_INPUT"}}
                }
            }
        });
        fs::write(projcache.join(format!("{dsh_id}.json")), cache.to_string()).unwrap();

        // ZCode fixture
        let zcode_cli_dir = home.join(".zcode/cli/db");
        let zcode_v2_dir = home.join(".zcode/v2");
        fs::create_dir_all(&zcode_cli_dir).unwrap();
        fs::create_dir_all(&zcode_v2_dir).unwrap();
        let cli_db = Connection::open(zcode_cli_dir.join("db.sqlite")).unwrap();
        cli_db
            .execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL,
                    owner_project_path TEXT, title TEXT NOT NULL, title_source TEXT NOT NULL,
                    time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                    time_archived INTEGER, time_deleted INTEGER
                );
                CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);",
            )
            .unwrap();
        cli_db
            .execute(
                "INSERT INTO session VALUES (?1, NULL, '/tmp/delta', NULL, 'ZCode Generated Title', 'generated', ?2, ?3, NULL, NULL)",
                rusqlite::params!["sess_11111111-2222-3333-4444-555555555551", now_ms - 120_000, now_ms - 20_000],
            )
            .unwrap();
        cli_db
            .execute(
                "INSERT INTO session VALUES (?1, NULL, '/tmp/delta', NULL, 'ZCODE_SECRET_FIRST_INPUT', 'first_input', ?2, ?3, NULL, NULL)",
                rusqlite::params!["sess_11111111-2222-3333-4444-555555555552", now_ms - 120_000, now_ms - 30_000],
            )
            .unwrap();
        cli_db
            .execute(
                "INSERT INTO session VALUES (?1, NULL, '/tmp/delta', NULL, 'Hidden Subagent', 'generated', ?2, ?3, NULL, NULL)",
                rusqlite::params!["sess_subagent_agent_1234567890", now_ms - 120_000, now_ms - 10_000],
            )
            .unwrap();
        cli_db
            .execute(
                "INSERT INTO session VALUES (?1, NULL, '/tmp/delta', NULL, 'Archived', 'custom', ?2, ?3, ?3, NULL)",
                rusqlite::params!["sess_11111111-2222-3333-4444-555555555553", now_ms - 120_000, now_ms - 10_000],
            )
            .unwrap();
        cli_db
            .execute(
                "INSERT INTO message VALUES ('m1', 'sess_11111111-2222-3333-4444-555555555551', 'ZCODE_SECRET_MESSAGE_BODY')",
                [],
            )
            .unwrap();

        let tasks_db = Connection::open(zcode_v2_dir.join("tasks-index.sqlite")).unwrap();
        tasks_db
            .execute_batch(
                "CREATE TABLE tasks (
                    workspace_key TEXT NOT NULL, workspace_path TEXT NOT NULL, task_id TEXT NOT NULL,
                    root_path TEXT, title TEXT NOT NULL, title_overridden INTEGER NOT NULL DEFAULT 0,
                    cli_title TEXT, cli_title_source TEXT, created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL, cli_created_at INTEGER, cli_updated_at INTEGER,
                    archived INTEGER NOT NULL DEFAULT 0, deleted INTEGER NOT NULL DEFAULT 0,
                    cli_deleted INTEGER, PRIMARY KEY (workspace_key, task_id)
                );",
            )
            .unwrap();
        tasks_db
            .execute(
                "INSERT INTO tasks VALUES ('k1', '/tmp/epsilon', 'sess_99999999-8888-7777-6666-555555555559', NULL, 'Desktop Custom Title', 1, NULL, NULL, 0, ?1, NULL, NULL, 0, 0, NULL)",
                [now_ms - 500_000],
            )
            .unwrap();
        tasks_db
            .execute(
                "INSERT INTO tasks VALUES ('k2', '/tmp/epsilon', 'sess_99999999-8888-7777-6666-555555555560', NULL, 'ZCODE_SECRET_TASK_FIRST_INPUT', 0, NULL, 'first_input', 0, 0, NULL, NULL, 0, 0, NULL)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn reiclaw_opt_in_projects_only_canonical_conversation_metadata() {
        use crate::history::settlements::{append, fixture_record};
        use std::io::Write;
        use uuid::Uuid;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let tachi = home.join("tachi");
        let query = ActivityQuery {
            harnesses: vec![ActivityHarness::Reiclaw],
            limit: 20,
            active_window_secs: 300,
        };
        let now = "2026-12-29T12:00:00Z".parse().unwrap();
        let read = || query_activity_at(&tachi, &home, &query, now).unwrap();
        assert_eq!(
            read().harnesses[&ActivityHarness::Reiclaw].state,
            "disabled"
        );
        run_activity(&HarnessActivityArgs {
            home: Some(home.clone()),
            tachi_home: Some(tachi.clone()),
            enable: vec!["reiclaw".into()],
            ..Default::default()
        })
        .unwrap();
        let missing = read();
        assert_eq!(
            missing.harnesses[&ActivityHarness::Reiclaw].state,
            "unavailable"
        );
        assert_eq!(
            missing.harnesses[&ActivityHarness::Reiclaw]
                .reason
                .as_deref(),
            Some("reiclaw_unavailable")
        );
        let dir = tachi.join("inference");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let mut record = fixture_record();
        let conversation = record.conversation.clone();
        record.model = "private_model".into();
        record.receipt["unused"] = json!("private_metadata");
        append(&dir, &record).unwrap();
        record.admitted_at = "2026-12-29T11:00:00Z".into();
        append(&dir, &record).unwrap();
        record.id = "b".into();
        record.agent = "coder".into();
        record.admitted_at = "2026-12-29T11:58:00Z".into();
        record.settled_at = "2026-12-29T11:59:00Z".into();
        append(&dir, &record).unwrap();
        record.id = "c".into();
        record.conversation = Uuid::new_v4().simple().to_string();
        append(&dir, &record).unwrap();
        let path = dir.join("settlements.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"bad line\n{").unwrap();
        drop(file);
        let bytes = fs::read(&path).unwrap();
        let report = read();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(report.items.len(), 1);
        let item = &report.items[0];
        assert_eq!(item.session_id, conversation);
        assert_eq!(
            item.open_ref,
            format!("reiclaw://conversation/{conversation}")
        );
        assert_eq!(item.title.as_deref(), Some("coder/chat (openai.default)"));
        assert!(item.workspace.is_none() && item.project.is_none());
        assert_eq!(item.started_at.as_deref(), Some("2026-12-29T11:00:00Z"));
        assert_eq!(
            item.last_activity_at.as_deref(),
            Some("2026-12-29T11:59:00Z")
        );
        assert_eq!(item.observed_state, ObservedActivityState::ActiveRecently);
        let encoded = serde_json::to_string(&report).unwrap();
        assert!(!encoded.contains("private_"));
        assert!(!encoded.contains(&record.binding.to_string()));
    }

    #[test]
    fn default_off_and_per_harness_opt_in_isolate_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let tachi_home = base.join("tachi");
        let now = jiff::Timestamp::now();
        seed_all_harnesses(&home, now.as_millisecond());

        let query = ActivityQuery {
            harnesses: vec![],
            limit: 20,
            active_window_secs: 300,
        };
        let off = query_activity_at(&tachi_home, &home, &query, now).unwrap();
        assert!(off.items.is_empty());
        assert!(off
            .harnesses
            .values()
            .all(|c| !c.enabled && c.state == "disabled"));

        let mut cfg = HarnessActivityConfig::default();
        cfg.enabled_harnesses.insert(ActivityHarness::Codex);
        cfg.enabled_harnesses.insert(ActivityHarness::Zcode);
        save_config(&tachi_home, &cfg).unwrap();

        let partial = query_activity_at(&tachi_home, &home, &query, now).unwrap();
        assert!(partial.harnesses[&ActivityHarness::Codex].enabled);
        assert!(partial.harnesses[&ActivityHarness::Zcode].enabled);
        assert!(!partial.harnesses[&ActivityHarness::Claude].enabled);
        assert!(!partial.harnesses[&ActivityHarness::Dsh].enabled);
        assert!(partial
            .items
            .iter()
            .all(|i| matches!(i.harness, ActivityHarness::Codex | ActivityHarness::Zcode)));
    }

    #[test]
    fn all_four_harnesses_enforce_metadata_only_honest_state_and_privacy() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let tachi_home = base.join("tachi");
        let now = jiff::Timestamp::now();
        seed_all_harnesses(&home, now.as_millisecond());

        let mut cfg = HarnessActivityConfig::default();
        for h in ActivityHarness::ALL {
            cfg.enabled_harnesses.insert(h);
        }
        save_config(&tachi_home, &cfg).unwrap();

        let report = query_activity_at(
            &tachi_home,
            &home,
            &ActivityQuery {
                harnesses: vec![],
                limit: 50,
                active_window_secs: 300,
            },
            now,
        )
        .unwrap();
        let encoded = serde_json::to_string(&report).unwrap();
        for secret in [
            "CODEX_SECRET_PROMPT_DO_NOT_LEAK",
            "sk-live1234567890abcdef",
            "CLAUDE_SECRET_PROMPT_DO_NOT_LEAK",
            "CLAUDE_SECRET_REPLY",
            "SUBAGENT_SECRET",
            "DSH_SECRET_EVENT_BODY",
            "DSH_SECRET_TITLE_INPUT",
            "ZCODE_SECRET_FIRST_INPUT",
            "ZCODE_SECRET_MESSAGE_BODY",
            "ZCODE_SECRET_TASK_FIRST_INPUT",
            "Hidden Subagent",
            "Archived",
        ] {
            assert!(!encoded.contains(secret), "leaked forbidden text: {secret}");
        }
        assert!(!encoded.contains("\"done\""));

        let codex_ok = report
            .items
            .iter()
            .find(|i| i.session_id == "00000000-0000-4000-8000-000000000011")
            .unwrap();
        assert_eq!(codex_ok.title.as_deref(), Some("Codex Refactor Task"));
        assert_eq!(codex_ok.project.as_deref(), Some("alpha"));
        assert_eq!(
            codex_ok.open_ref,
            "codex://session/00000000-0000-4000-8000-000000000011"
        );

        let codex_corrupt = report
            .items
            .iter()
            .find(|i| i.session_id == "00000000-0000-4000-8000-000000000013")
            .unwrap();
        assert_eq!(
            codex_corrupt.observed_state,
            ObservedActivityState::Unavailable
        );
        assert_eq!(
            report.harnesses[&ActivityHarness::Codex].unavailable_sessions,
            Some(1)
        );

        let claude = report
            .items
            .iter()
            .find(|i| i.harness == ActivityHarness::Claude)
            .unwrap();
        assert_eq!(claude.title.as_deref(), Some("Claude Review Session"));
        assert_eq!(claude.project.as_deref(), Some("beta"));

        let dsh = report
            .items
            .iter()
            .find(|i| i.harness == ActivityHarness::Dsh)
            .unwrap();
        assert_eq!(dsh.title.as_deref(), Some("DSH Build Fix"));
        assert_eq!(dsh.workspace.as_deref(), Some("/tmp/gamma"));
        assert_eq!(dsh.project.as_deref(), Some("gamma"));

        let zcode_gen = report
            .items
            .iter()
            .find(|i| i.session_id == "sess_11111111-2222-3333-4444-555555555551")
            .unwrap_or_else(|| {
                panic!(
                    "missing zcode_gen; zcode coverage={:?}, items={:?}",
                    report.harnesses[&ActivityHarness::Zcode],
                    report.items
                )
            });
        assert_eq!(zcode_gen.title.as_deref(), Some("ZCode Generated Title"));
        assert_eq!(
            zcode_gen.observed_state,
            ObservedActivityState::ActiveRecently
        );

        let zcode_first_input = report
            .items
            .iter()
            .find(|i| i.session_id == "sess_11111111-2222-3333-4444-555555555552")
            .unwrap();
        assert_eq!(zcode_first_input.title, None);

        let zcode_desktop = report
            .items
            .iter()
            .find(|i| i.session_id == "sess_99999999-8888-7777-6666-555555555559")
            .unwrap();
        assert_eq!(zcode_desktop.title.as_deref(), Some("Desktop Custom Title"));
        assert_eq!(
            zcode_desktop.observed_state,
            ObservedActivityState::NoRecentActivity
        );
    }

    #[test]
    fn title_sanitizer_drops_secrets_and_thinking_tags() {
        assert_eq!(
            sanitize_activity_title("  Fix   build\nerror  "),
            Some("Fix build error".to_owned())
        );
        assert_eq!(
            sanitize_activity_title("token sk-1234567890abcdef1234"),
            None
        );
        assert_eq!(
            sanitize_activity_title("Authorization: Bearer abcdefghijklmno"),
            None
        );
        assert_eq!(sanitize_activity_title("<think>internal</think>"), None);
        assert_eq!(
            sanitize_activity_title("postgres://user:pass@localhost/db"),
            None
        );
        assert_eq!(
            sanitize_activity_title(&"a".repeat(200))
                .unwrap()
                .chars()
                .count(),
            120
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_consent_config_permissions_and_symlinks_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let tachi_home = tmp.path().join("tachi");
        let cfg = HarnessActivityConfig::default();
        save_config(&tachi_home, &cfg).unwrap();
        let cfg_path = tachi_home.join("harness_activity.json");
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_config(&tachi_home).is_err());

        let symlink_home = tmp.path().join("tachi-sym");
        fs::create_dir_all(&symlink_home).unwrap();
        fs::set_permissions(&symlink_home, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&cfg_path, symlink_home.join("harness_activity.json")).unwrap();
        assert!(load_config(&symlink_home).is_err());
    }

    #[test]
    fn concurrent_enable_never_restores_revoked_reiclaw_token() {
        let tmp = tempfile::tempdir().unwrap();
        for round in 0..32 {
            let home = tmp.path().join(round.to_string());
            let receipt = enroll_client(&home, "reiclaw").unwrap();
            let args = HarnessActivityArgs {
                home: Some(tmp.path().to_owned()),
                tachi_home: Some(home.clone()),
                enable: vec!["codex".into()],
                ..Default::default()
            };
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    run_activity(&args).unwrap();
                });
                start.wait();
                revoke_client(&home, "reiclaw").unwrap();
            });
            let config = load_config(&home).unwrap();
            assert!(config.enabled_harnesses.contains(&ActivityHarness::Codex));
            assert!(!config.client_tokens.contains_key("reiclaw"));
            assert_eq!(config.admits_bearer_token(&receipt.token), None);
        }
    }

    #[test]
    fn invalid_combined_revoke_leaves_harness_selection_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("tachi");
        let mut args = HarnessActivityArgs {
            home: Some(tmp.path().to_owned()),
            tachi_home: Some(home.clone()),
            enable: vec!["codex".into()],
            ..Default::default()
        };
        run_activity(&args).unwrap();
        let before = load_config(&home).unwrap();
        args.enable = vec!["claude".into()];
        args.disable = vec!["codex".into()];
        args.revoke_client = Some("bad id".into());
        assert!(run_activity(&args).is_err());
        assert_eq!(load_config(&home).unwrap(), before);
    }

    #[test]
    fn enrollment_and_revocation_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let tachi_home = tmp.path().join("tachi");
        let receipt = enroll_client(&tachi_home, "reiclaw").unwrap();
        assert_eq!(receipt.client, "reiclaw");
        assert!(receipt.token.starts_with("tha_"));

        let loaded = load_config(&tachi_home).unwrap();
        assert_eq!(loaded.admits_bearer_token(&receipt.token), Some("reiclaw"));
        assert_eq!(loaded.admits_bearer_token("tha_bad"), None);

        let revoked = revoke_client(&tachi_home, "reiclaw").unwrap();
        assert_eq!(revoked.admits_bearer_token(&receipt.token), None);
    }
}
