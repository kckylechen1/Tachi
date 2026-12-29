//! Host-local history. Never route source reads through a caller-supplied MCP
//! project or copy discussion text into a Tachi database.
mod activity;
mod antigravity;
mod claude;
mod codex;
mod consent;
mod dsh;
mod opencode;
mod reiclaw;
// The socket broker is Unix-only. Both read-only consumers also run on Windows.
#[path = "../bootstrap/broker_inference/settlements.rs"]
pub(crate) mod settlements;
mod zcode;

pub(crate) use activity::{
    query_activity_with_config, run_activity, ActivityQuery, DEFAULT_ACTIVE_WINDOW_SECS,
    DEFAULT_LIMIT, MAX_ACTIVE_WINDOW_SECS, MAX_LIMIT, MIN_ACTIVE_WINDOW_SECS,
};
pub(crate) use consent::{load_config as load_activity_config, parse_harness_list};

use jiff::Timestamp;
use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use tachi_bootstrap::cli::HistoryArgs;

const SOURCES: [&str; 4] = ["antigravity", "claude", "codex", "opencode"];
const PREFIX: &str = "tachi-history://v1/";
const UNAVAILABLE: &str = "history source step unavailable, changed or outside this project";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Speaker {
    User,
    Assistant,
}

struct Step {
    index: u64,
    speaker: Speaker,
    at: Option<Timestamp>,
    text: String,
}

struct Conversation {
    id: String,
    steps: Vec<Step>,
}

#[derive(Default, Debug, Serialize)]
struct Coverage {
    sessions: usize,
    matched: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_sessions: Option<usize>,
    skipped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    zstd_unavailable: Option<usize>,
    truncated: bool,
}

fn same_workspace(path: &Path, workspace: &Path) -> bool {
    path.is_absolute() && (path == workspace || path.canonicalize().is_ok_and(|p| p == workspace))
}

struct Anchor<'a> {
    source: &'a str,
    id: &'a str,
    step: u64,
}

pub(super) fn valid_session_id(source: &str, id: &str) -> bool {
    match source {
        "opencode" => id.strip_prefix("ses_").is_some_and(|rest| {
            (20..=40).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric())
        }),
        "antigravity" | "claude" | "codex" => {
            uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
        }
        _ => false,
    }
}

fn parse(reference: &str) -> Option<Anchor<'_>> {
    let mut fields = reference.strip_prefix(PREFIX)?.split('/');
    let source = fields.next()?;
    let id = fields.next()?;
    let step = fields.next()?;
    let digest = fields.next()?;
    let index = step.parse::<u64>().ok()?;
    if fields.next().is_some()
        || !SOURCES.contains(&source)
        || !valid_session_id(source, id)
        || index.to_string() != step
        || (source == "codex" && index < 2)
        || (matches!(source, "claude" | "opencode") && index < 1)
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    Some(Anchor {
        source,
        id,
        step: index,
    })
}

// The memory writer validates only the shape of a citation. It must never
// dereference host history on behalf of an MCP client.
pub(crate) fn is_reference(reference: &str) -> bool {
    parse(reference).is_some()
}

fn reference(workspace: &Path, source: &str, id: &str, step: &Step) -> String {
    let mut hash = Sha256::new();
    hash.update(workspace.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(source);
    hash.update(id);
    hash.update(step.index.to_be_bytes());
    hash.update([u8::from(step.speaker == Speaker::Assistant)]);
    // A later reply changes Antigravity's activity clock for every previous step.
    hash.update(step.text.as_bytes());
    format!("{PREFIX}{source}/{id}/{}/{:x}", step.index, hash.finalize())
}

struct Filter {
    speaker: Option<Speaker>,
    since: Option<Timestamp>,
    until: Option<Timestamp>,
    patterns: Vec<Regex>,
}

impl Filter {
    fn new(args: &HistoryArgs) -> Result<Self, String> {
        let instant = |s: &str| {
            s.parse::<Timestamp>()
                .map_err(|_| "expected an RFC 3339 timestamp")
        };
        let since = args.since.as_deref().map(instant).transpose()?;
        let until = args.until.as_deref().map(instant).transpose()?;
        if since.zip(until).is_some_and(|(start, end)| start >= end) {
            return Err("--since must precede --until".into());
        }
        let speaker = match args.speaker.as_deref() {
            Some("user") => Some(Speaker::User),
            Some("assistant") => Some(Speaker::Assistant),
            Some(_) => return Err("invalid speaker".into()),
            None => None,
        };
        let mut patterns = Vec::new();
        for (field, raw) in [
            ("query", &args.query),
            ("issue", &args.issue),
            ("file", &args.file),
            ("symbol", &args.symbol),
        ] {
            let Some(value) = raw.as_deref().map(str::trim) else {
                continue;
            };
            if value.is_empty() || value.len() > 512 || value.contains('\0') {
                return Err(format!("{field} must be 1..=512 bytes"));
            }
            let literal = regex::escape(value);
            let pattern = match field {
                "query" => format!("(?i){literal}"),
                "issue" => issue_pattern(value)?,
                "file" => {
                    format!(r"(?:^|[^a-zA-Z0-9_.-]){literal}(?:$|[^a-zA-Z0-9_./-]|\.(?:$|\s))")
                }
                _ => format!(r"(?:^|[^a-zA-Z0-9_]){literal}(?:$|[^a-zA-Z0-9_])"),
            };
            patterns.push(Regex::new(&pattern).map_err(|_| format!("invalid {field}"))?);
        }
        Ok(Self {
            since,
            until,
            speaker,
            patterns,
        })
    }

    fn position(&self, step: &Step) -> Option<usize> {
        if self.speaker.is_some_and(|speaker| speaker != step.speaker)
            || self.since.is_some_and(|ts| step.at.is_none_or(|t| t < ts))
            || self.until.is_some_and(|ts| step.at.is_none_or(|t| t >= ts))
        {
            return None;
        }
        let mut offset = None;
        for pattern in &self.patterns {
            let hit = pattern.find(&step.text)?;
            offset.get_or_insert(hit.start());
        }
        Some(offset.unwrap_or(0))
    }
}

fn issue_pattern(raw: &str) -> Result<String, String> {
    let invalid = "expected issue number, owner/repo#N or GitHub issue URL";
    let (repo, n) = if let Some(path) = raw.strip_prefix("https://github.com/") {
        let (repo, n) = path.split_once("/issues/").ok_or(invalid)?;
        (Some(repo), n)
    } else if let Some((repo, n)) = raw.split_once('#') {
        ((!repo.is_empty()).then_some(repo), n)
    } else {
        (None, raw)
    };
    if !n.bytes().all(|b| b.is_ascii_digit()) || n.starts_with('0') || n.parse::<u64>().is_err() {
        return Err(invalid.into());
    }
    let prefix = if let Some(repo) = repo {
        if !Regex::new(r"^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.-]+$")
            .unwrap()
            .is_match(repo)
        {
            return Err(invalid.into());
        }
        let repo = regex::escape(repo);
        format!(r"(?:^|[^a-zA-Z0-9_./-])(?:{repo}#|https://github\.com/{repo}/issues/)")
    } else {
        r"(?:#|/issues/|\bissue\s+)".to_owned()
    };
    Ok(format!(r"(?i){prefix}{n}(?:$|[^a-z0-9_])"))
}

#[derive(Serialize)]
struct Hit {
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_matches: Option<usize>,
    step: u64,
    speaker: Speaker,
    at: Option<String>,
    time_basis: &'static str,
    reference: String,
    text: String,
    offset: usize,
    next_offset: Option<usize>,
    anchor: bool,
}

impl Hit {
    fn new(
        source: &'static str,
        reference: String,
        step: &Step,
        offset: usize,
        width: usize,
        anchor: bool,
    ) -> Self {
        let mut chars = step.text.chars().skip(offset);
        let text = chars.by_ref().take(width).collect();
        let next_offset = chars.next().map(|_| offset + width);
        Self {
            source,
            session_id: None,
            session_matches: None,
            step: step.index,
            speaker: step.speaker,
            at: step.at.map(|t| t.to_string()),
            time_basis: if source == "antigravity" {
                "conversation_activity"
            } else {
                "utterance"
            },
            reference,
            text,
            offset,
            next_offset,
            anchor,
        }
    }
}

#[derive(Serialize)]
struct Report {
    contract: &'static str,
    coverage: std::collections::BTreeMap<&'static str, serde_json::Value>,
    matched: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_sessions: Option<usize>,
    more: bool,
    results: Vec<Hit>,
}

#[cfg(test)]
fn search(home: &Path, workspace: &Path, args: &HistoryArgs) -> Result<Report, String> {
    search_with_opencode_root(home, &home.join(".local/share/opencode"), workspace, args)
}

fn search_with_opencode_root(
    home: &Path,
    opencode_root: &Path,
    workspace: &Path,
    args: &HistoryArgs,
) -> Result<Report, String> {
    let requested = args.expand.as_deref().or(args.before_in_session.as_deref());
    let anchor = requested
        .map(|r| parse(r).ok_or("invalid history reference"))
        .transpose()?;
    let (selected, target) = if let Some(id) = args.session_id.as_deref() {
        if anchor.is_some() {
            return Err("--session-id conflicts with a history reference".into());
        }
        let source = args
            .source
            .as_deref()
            .ok_or("--session-id requires --source")?;
        if !valid_session_id(source, id) {
            return Err("invalid --session-id for the selected --source".into());
        }
        (Some(source), Some(id))
    } else if let Some(a) = &anchor {
        (Some(a.source), Some(a.id))
    } else {
        (args.source.as_deref(), None)
    };
    let filter = Filter::new(args)?;
    let limit = usize::from(args.limit.unwrap_or(10));
    let mut report = Report {
        contract: "tachi.history.v1",
        coverage: Default::default(),
        matched: 0,
        matched_sessions: args.by_session.then_some(0),
        more: false,
        results: Vec::new(),
    };
    let mut combined = Vec::new();
    let mut verified = 0;
    for source in SOURCES {
        if selected.is_some_and(|s| s != source) {
            continue;
        }
        let mut hits = Vec::new();
        let mut matched = 0;
        let mut matched_sessions = 0;
        let mut visit = |mut chat: Conversation| {
            chat.steps.retain_mut(|step| {
                step.text = crate::memory_search_ops::scrub_generated_memory_text(&step.text);
                !step.text.is_empty() && !step.text.to_ascii_lowercase().contains("<think")
            });
            let locate = |step: &Step| reference(workspace, source, &chat.id, step);
            let boundary = if let Some(a) = &anchor {
                let Some(index) = chat.steps.iter().position(|s| s.index == a.step) else {
                    return;
                };
                if requested != Some(&locate(&chat.steps[index])) {
                    return;
                }
                verified += 1;
                Some(index)
            } else {
                None
            };
            if let Some(index) = boundary.filter(|_| args.expand.is_some()) {
                let offset = args.offset.unwrap_or_default();
                if offset >= chat.steps[index].text.chars().count() {
                    return;
                }
                let radius = usize::from(args.context.unwrap_or(2));
                let start = index.saturating_sub(radius);
                let end = chat.steps.len().min(index + radius + 1);
                for step in &chat.steps[start..end] {
                    let at_anchor = step.index == chat.steps[index].index;
                    report.results.push(Hit::new(
                        source,
                        locate(step),
                        step,
                        if at_anchor { offset } else { 0 },
                        4096,
                        at_anchor,
                    ));
                }
                matched += 1;
                return;
            }
            // Within one session the other two sort fields are constant. A time
            // cutoff alone skips every earlier Antigravity step in the session.
            let before = boundary.map(|i| (chat.steps[i].at, chat.steps[i].index));
            let mut count = 0;
            let matches = chat.steps.iter().filter_map(|step| {
                if before.is_some_and(|key| (step.at, step.index) >= key) {
                    return None;
                }
                let position = filter.position(step)?;
                count += 1;
                Some((step, position))
            });
            // Bound retained text even when a broad filter matches the whole project.
            let mut retain = |step: &Step, position: usize, session_matches: Option<usize>| {
                let key = (step.at, source, chat.id.clone(), step.index);
                let i = hits.partition_point(|(k, _)| *k > key);
                if i < limit {
                    let start = step.text[..position].chars().count().saturating_sub(120);
                    let mut hit = Hit::new(source, locate(step), step, start, 720, false);
                    hit.session_id = session_matches.map(|_| chat.id.clone());
                    hit.session_matches = session_matches;
                    hits.insert(i, (key, hit));
                    hits.truncate(limit);
                }
            };
            if args.by_session {
                let newest = matches.max_by_key(|(s, _)| (s.at, s.index));
                if let Some((step, position)) = newest {
                    matched_sessions += 1;
                    retain(step, position, Some(count));
                }
            } else {
                for (step, position) in matches {
                    retain(step, position, None);
                }
            }
            matched += count;
        };
        let coverage = match source {
            "antigravity" => antigravity::scan(
                &home.join(".gemini/antigravity"),
                workspace,
                target,
                &mut visit,
            ),
            "claude" => claude::scan(
                &home.join(".claude/projects"),
                workspace,
                target,
                &mut visit,
            ),
            "codex" => codex::scan(&home.join(".codex"), workspace, target, &mut visit),
            "opencode" => opencode::scan(opencode_root, workspace, target, &mut visit),
            _ => unreachable!(),
        };
        let status = match coverage {
            Ok(mut counts) => {
                counts.matched = matched;
                if let Some(total) = &mut report.matched_sessions {
                    counts.matched_sessions = Some(matched_sessions);
                    *total += matched_sessions;
                }
                combined.extend(hits);
                report.matched += matched;
                serde_json::json!(counts)
            }
            Err(reason) => {
                if anchor.is_some() {
                    return Err(UNAVAILABLE.into());
                }
                serde_json::json!({"unavailable":reason})
            }
        };
        report.coverage.insert(source, status);
    }
    if (anchor.is_some() && verified != 1) || (args.expand.is_some() && report.matched != 1) {
        return Err(UNAVAILABLE.into());
    }
    if args.expand.is_none() {
        combined.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        report.results = combined
            .into_iter()
            .take(limit)
            .map(|(_, hit)| hit)
            .collect();
        report.more = report.matched_sessions.unwrap_or(report.matched) > report.results.len();
    }
    Ok(report)
}

pub(crate) fn run(args: &HistoryArgs) -> Result<(), Box<dyn std::error::Error>> {
    let home = dirs::home_dir()
        .filter(|p| p.is_absolute())
        .ok_or("no local home directory")?
        .canonicalize()?;
    let workspace = args
        .project
        .as_deref()
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    if !workspace.is_dir() {
        return Err("expected a project directory".into());
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"));
    let opencode_root = data.canonicalize().unwrap_or(data).join("opencode");
    let report = search_with_opencode_root(&home, &opencode_root, &workspace, args)?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_ids_round_trip_through_search_pagination_and_expansion() {
        use clap::Parser;
        use tachi_bootstrap::cli::{Cli, Commands};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        claude::tests::fixture(&home.join(".claude/projects"), &home);
        drop(opencode::tests::fixture(
            &home.join(".local/share/opencode"),
            &home,
        ));
        let run = |flags: &[&str]| {
            let cli = Cli::try_parse_from(
                ["tachi", "history"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
            .unwrap();
            let Some(Commands::History(args)) = cli.command else {
                panic!()
            };
            search(&home, &home, &args)
        };
        assert_eq!(run(&["--by-session"]).unwrap().matched_sessions, Some(2));
        for (source, id, wrong, count) in [
            ("claude", claude::tests::ID, opencode::tests::ID, 3),
            ("opencode", opencode::tests::ID, claude::tests::ID, 2),
        ] {
            let grouped = run(&["--source", source, "--by-session"]).unwrap();
            assert_eq!(grouped.results.len(), 1);
            let newest = &grouped.results[0];
            assert_eq!(newest.session_id.as_deref(), Some(id));
            assert_eq!(newest.session_matches, Some(count));
            assert_eq!(newest.time_basis, "utterance");
            let anchor = &newest.reference;
            assert!(is_reference(anchor));
            assert!(!is_reference(&anchor.replace(id, wrong)));
            assert!(!is_reference(
                &anchor.replace(&format!("/{}/", newest.step), "/0/")
            ));
            assert!(run(&["--source", source, "--session-id", wrong]).is_err());
            assert_eq!(
                run(&["--source", source, "--session-id", id])
                    .unwrap()
                    .matched,
                count
            );
            let older = run(&["--before-in-session", anchor]).unwrap();
            assert_eq!(older.matched, count - 1);
            let expanded = run(&["--expand", anchor]).unwrap();
            assert_eq!(expanded.results.len(), count);
            assert_eq!(expanded.results[0].text, "question");
            assert!(expanded.results[count - 1].anchor);
        }
    }

    #[test]
    fn filters_match_one_literal_step_across_languages_and_respect_boundaries() {
        let args = HistoryArgs {
            query: Some("C++ [ABI]".into()),
            issue: Some("org/repo#42".into()),
            file: Some("src/lib.rs".into()),
            symbol: Some("Queue::pop".into()),
            since: Some("2026-01-01T00:00:00Z".into()),
            until: Some("2026-01-02T00:00:00Z".into()),
            ..Default::default()
        };
        let filter = Filter::new(&args).unwrap();
        let text =
            "c++ [abi] 见https://github.com/Org/Repo/issues/42，文件src/lib.rs里Queue::pop()";
        let mut step = Step {
            index: 1,
            speaker: Speaker::Assistant,
            text: text.into(),
            at: Some("2026-01-01T08:00:00+08:00".parse().unwrap()),
        };
        assert_eq!(filter.position(&step), Some(0));
        step.text = text.replace("https://github.com/Org/Repo/issues/42", "org/repo#42");
        assert!(filter.position(&step).is_some());
        for (from, to) in [
            ("Org", "another"),
            ("42", "421"),
            ("lib.rs", "lib.rsx"),
            ("Queue", "OldQueue"),
            ("pop", "pop_all"),
            ("[abi]", "a"),
        ] {
            step.text = text.replace(from, to);
            assert_eq!(filter.position(&step), None, "{from}");
        }
        step.text = text.into();
        for at in [None, filter.until] {
            step.at = at;
            assert_eq!(filter.position(&step), None);
        }
    }

    #[test]
    fn expansion_rechecks_content_and_can_resume_long_multibyte_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let dir = home.join(".codex/sessions/2026/12/12");
        std::fs::create_dir_all(&dir).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let file = dir.join(format!("rollout-test-{id}.jsonl"));
        let write = |prefix: &str| {
            let meta = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":home}});
            let message = |text: String| {
                serde_json::json!({"type":"response_item","payload":{
                "type":"message","role":"assistant","content":[{"type":"output_text","text":text}] }})
            };
            let long = message(format!(
                "{prefix}<think>private</think> {}尾部",
                "测".repeat(4200)
            ));
            let switch = serde_json::json!({"type":"turn_context","payload":{"cwd":dir}});
            let foreign = message("another project".to_owned());
            std::fs::write(&file, format!("{meta}\n{long}\n{switch}\n{foreign}\n")).unwrap();
        };
        write("初版");
        let mut args = HistoryArgs {
            query: Some("尾部".to_owned()),
            ..Default::default()
        };
        let results = search(&home, &home, &args).unwrap();
        assert_eq!(results.coverage["codex"]["truncated"], true);
        let h = &results.results[0];
        assert!(h.offset > 0 && h.text.ends_with("尾部"));
        args.query = None;
        args.expand = Some(h.reference.clone());
        let results = search(&home, &home, &args).unwrap();
        assert_eq!(results.results.len(), 1);
        let start = &results.results[0];
        assert!(!start.text.contains("private"));
        assert_eq!(start.next_offset, Some(4096));
        args.offset = start.next_offset;
        let rest = search(&home, &home, &args).unwrap();
        assert_eq!(
            format!("{}{}", start.text, rest.results[0].text),
            format!("初版 {}尾部", "测".repeat(4200))
        );
        write("修订");
        assert!(search(&home, &home, &args).is_err());
        for bad in [
            h.reference.replace("/codex/", "/../"),
            h.reference.replace("/2/", "/02/"),
            format!("{}?x", h.reference),
        ] {
            assert!(!is_reference(&bad));
        }
    }
}
