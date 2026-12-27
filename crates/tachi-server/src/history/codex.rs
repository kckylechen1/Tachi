//! Native, unarchived Codex rollouts. A physical line number survives filtering
//! and appends; the optional SQLite thread index can outlive the actual file.
use super::{same_workspace, Conversation, Coverage, Speaker, Step};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const LINE: u64 = 1024 * 1024;
const SESSION: u64 = 256 * LINE;
const TOTAL: u64 = 1024 * LINE;
const MAX_STARTS: usize = 4096;
pub(super) const ZSTD: [&str; 3] = [
    "/usr/bin/zstd",
    "/opt/homebrew/bin/zstd",
    "/usr/local/bin/zstd",
];
const UNAVAILABLE: &str = "codex_unavailable";

pub(super) fn scan(
    root: &Path,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> Result<Coverage, String> {
    let sessions = root.join("sessions");
    for dir in [root, &sessions] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(UNAVAILABLE.into());
        }
    }
    let mut coverage = Coverage::default();
    let mut budget = Budget {
        remaining: TOTAL,
        compressed: TOTAL,
        starts: MAX_STARTS,
    };
    let mut entries = 50_000;
    let mut files = HashMap::new();
    walk(
        &sessions,
        &[4, 2, 2],
        &mut entries,
        &mut coverage,
        &mut files,
    )
    .map_err(|_| UNAVAILABLE.to_owned())?;
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    for (id, path) in files {
        if target.is_some_and(|target| target != id) {
            continue;
        }
        match read_session(&path, &id, workspace, &mut budget, &mut coverage) {
            Ok(Some(session)) => {
                coverage.sessions += 1;
                visit(session);
                if target.is_some() {
                    break;
                }
            }
            Ok(None) => (),
            Err(_) => coverage.skipped += 1,
        }
        if budget.remaining == 0 {
            coverage.truncated = true;
            break;
        }
    }
    Ok(coverage)
}

// Resolve duplicates before starting any decoder, including for citation
// expansion. A stale compressed copy must never override a live plain file.
pub(super) fn walk(
    dir: &Path,
    widths: &[usize],
    budget: &mut usize,
    coverage: &mut Coverage,
    files: &mut HashMap<String, PathBuf>,
) -> io::Result<()> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        if *budget == 0 {
            coverage.truncated = true;
            break;
        }
        *budget -= 1;
        let Ok(entry) = entry else {
            coverage.skipped += 1;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            coverage.skipped += 1;
            continue;
        };
        let name = entry.file_name();
        if let Some(width) = widths.first() {
            if kind.is_dir()
                && name.len() == *width
                && name.as_encoded_bytes().iter().all(u8::is_ascii_digit)
            {
                dirs.push(entry.path());
            }
        } else if kind.is_file() {
            let Some(name) = name.to_str() else { continue };
            let Some(stem) = name
                .strip_suffix(".jsonl")
                .or_else(|| name.strip_suffix(".jsonl.zst"))
            else {
                continue;
            };
            if !stem.starts_with("rollout-") {
                continue;
            }
            // The timestamp can differ across copies of the same session.
            // The reference names the UUID, so search and expansion must agree.
            let Some(id) = stem.get(stem.len().saturating_sub(36)..) else {
                coverage.skipped += 1;
                continue;
            };
            if id.len() != 36 || !uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == id) {
                coverage.skipped += 1;
                continue;
            }
            let path = entry.path();
            if files.get(id).is_none_or(|previous| {
                let rank = |p: &Path| p.extension().is_some_and(|ext| ext == "jsonl");
                (rank(&path), &path) > (rank(previous), previous)
            }) {
                files.insert(id.to_owned(), path);
            }
        }
    }
    dirs.sort_unstable();
    for path in dirs.iter().rev() {
        if walk(path, &widths[1..], budget, coverage, files).is_err() {
            coverage.skipped += 1;
        }
    }
    Ok(())
}

struct Budget {
    remaining: u64,
    compressed: u64,
    starts: usize,
}

fn read_session(
    path: &Path,
    filename_id: &str,
    workspace: &Path,
    budget: &mut Budget,
    coverage: &mut Coverage,
) -> io::Result<Option<Conversation>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let size = metadata.len();
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        let mut reader = BufReader::new(file.take(size));
        return parse_session(
            &mut reader,
            filename_id,
            workspace,
            Some(size),
            &mut budget.remaining,
            coverage,
        );
    }
    if budget.starts == 0 || size > SESSION.min(budget.compressed) {
        coverage.truncated = true;
        return Err(io::ErrorKind::InvalidData.into());
    }
    let Some(binary) = ZSTD.iter().find(|binary| Path::new(binary).is_file()) else {
        *coverage.zstd_unavailable.get_or_insert(0) += 1;
        return Err(io::ErrorKind::NotFound.into());
    };
    budget.starts -= 1;
    budget.compressed -= size;
    let child = Command::new(binary)
        .env_clear()
        .args(["-qdc", "-M64MB"])
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|_| *coverage.zstd_unavailable.get_or_insert(0) += 1)?;
    decode(
        child,
        filename_id,
        workspace,
        &mut budget.remaining,
        coverage,
    )
}

pub(super) struct Decoder(pub(super) Child);

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn decode(
    child: Child,
    filename_id: &str,
    workspace: &Path,
    remaining: &mut u64,
    coverage: &mut Coverage,
) -> io::Result<Option<Conversation>> {
    let mut child = Decoder(child);
    let stdout = child.0.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let limit = SESSION.min(*remaining);
    // Meter below buffering so rejected metadata, read-ahead, skipped rows
    // and failed frames are charged even when parsing exits early.
    let mut reader = BufReader::new(stdout.take(limit));
    let result = parse_session(
        &mut reader,
        filename_id,
        workspace,
        None,
        remaining,
        coverage,
    )
    .and_then(|session| {
        if session.is_some() {
            // A workspace change stops extraction but not frame validation.
            io::copy(&mut reader, &mut io::sink())?;
        }
        Ok(session)
    });
    let left = reader.get_ref().limit();
    *remaining -= limit - left;
    if left == 0 {
        coverage.truncated = true;
        return Err(io::ErrorKind::InvalidData.into());
    }
    let Some(session) = result? else {
        return Ok(None);
    };
    if !child.0.wait()?.success() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(session))
}

fn parse_session(
    reader: &mut impl BufRead,
    filename_id: &str,
    workspace: &Path,
    plain_size: Option<u64>,
    remaining: &mut u64,
    coverage: &mut Coverage,
) -> io::Result<Option<Conversation>> {
    let mut buf = Vec::new();
    reader.by_ref().take(LINE).read_until(b'\n', &mut buf)?;
    if !buf.ends_with(b"\n") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let meta: Value = serde_json::from_slice(&buf)?;
    let p = &meta["payload"];
    let (Some(id), Some(cwd)) = (p["id"].as_str(), p["cwd"].as_str()) else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if meta["type"] != "session_meta" || id != filename_id || !Path::new(cwd).is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if (!p["thread_source"].is_null() && p["thread_source"] != "user")
        || (!p["source"].is_null()
            && !matches!(
                p["source"].as_str(),
                Some("cli" | "vscode" | "appServer" | "app_server")
            ))
        || !same_workspace(Path::new(cwd), workspace)
    {
        return Ok(None);
    }
    let limit = if let Some(size) = plain_size {
        let size = size.saturating_sub(buf.len() as u64);
        let limit = size.min(SESSION).min(*remaining);
        *remaining -= limit;
        coverage.truncated |= limit < size;
        limit
    } else {
        SESSION
    };
    let mut body = reader.by_ref().take(limit);
    let mut steps = Vec::new();
    let mut index = 1;
    while body.limit() > 0 {
        buf.clear();
        let n = body.by_ref().take(LINE).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        index += 1;
        if !buf.ends_with(b"\n") {
            coverage.skipped += 1;
            if n as u64 == LINE {
                coverage.truncated = true;
                if !safe_to_skip_long_line(&buf) {
                    break;
                }
                body.skip_until(b'\n')?;
                continue;
            }
            break;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&buf) else {
            coverage.skipped += 1;
            continue;
        };
        if row["type"] == "session_meta" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if row["type"] == "turn_context"
            && row["payload"]["cwd"]
                .as_str()
                .is_some_and(|cwd| !same_workspace(Path::new(cwd), workspace))
        {
            // A resumed rollout can change workspaces. Do not bridge a context
            // window across that transition or attribute later steps to its root.
            coverage.truncated = true;
            break;
        }
        if let Some(step) = utterance(&row, index) {
            steps.push(step);
        }
    }
    Ok(Some(Conversation {
        id: id.to_owned(),
        steps,
    }))
}

pub(super) fn scan_activity(
    root: &Path,
    observed_at: jiff::Timestamp,
) -> Result<super::activity::ActivityScan, String> {
    let _ = observed_at;
    let sessions = root.join("sessions");
    for dir in [root, &sessions] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(UNAVAILABLE.into());
        }
    }
    let mut scan = super::activity::ActivityScan::default();
    let mut coverage = Coverage::default();
    let mut entries = 50_000;
    let mut files = HashMap::new();
    walk(
        &sessions,
        &[4, 2, 2],
        &mut entries,
        &mut coverage,
        &mut files,
    )
    .map_err(|_| UNAVAILABLE.to_owned())?;
    scan.unavailable_sessions += coverage.skipped;
    scan.truncated |= coverage.truncated;

    let titles = read_session_index_titles(&root.join("session_index.jsonl"));
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    if files.len() > 512 {
        files.truncate(512);
        scan.truncated = true;
    }

    for (id, path) in files {
        let mtime = path
            .symlink_metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(super::activity::system_time_to_timestamp);
        match read_session_meta_only(&path, &id) {
            Ok(Some(meta)) => {
                let (workspace, project) = super::activity::sanitize_workspace(&meta.cwd)
                    .map(|(w, p)| (Some(w), p))
                    .unwrap_or((None, None));
                let title = titles
                    .get(&id)
                    .cloned()
                    .or(meta.title)
                    .and_then(|t| super::activity::sanitize_activity_title(&t));
                let last_activity_at = [meta.started_at, mtime].into_iter().flatten().max();
                scan.sessions += 1;
                scan.items.push(super::activity::ActivityCandidate {
                    harness: super::consent::ActivityHarness::Codex,
                    session_id: id.clone(),
                    title,
                    project,
                    workspace,
                    started_at: meta.started_at,
                    last_activity_at,
                    unavailable_reason: None,
                    open_ref: format!("codex://session/{id}"),
                });
            }
            Ok(None) => {}
            Err(reason) => {
                scan.unavailable_sessions += 1;
                scan.items.push(super::activity::ActivityCandidate {
                    harness: super::consent::ActivityHarness::Codex,
                    session_id: id.clone(),
                    title: None,
                    project: None,
                    workspace: None,
                    started_at: None,
                    last_activity_at: mtime,
                    unavailable_reason: Some(reason),
                    open_ref: format!("codex://session/{id}"),
                });
            }
        }
    }
    Ok(scan)
}

fn read_session_index_titles(path: &Path) -> HashMap<String, String> {
    const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
    let mut map = HashMap::new();
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return map;
    };
    let Ok(meta) = file.metadata() else {
        return map;
    };
    if !meta.is_file() {
        return map;
    }
    let mut reader = BufReader::new(file.take(meta.len().min(MAX_INDEX_BYTES)));
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(id), Some(name)) = (row["id"].as_str(), row["thread_name"].as_str()) else {
            continue;
        };
        if super::valid_session_id("codex", id) && !name.trim().is_empty() {
            map.insert(id.to_owned(), name.to_owned());
        }
    }
    map
}

struct SessionMetaSummary {
    cwd: String,
    started_at: Option<jiff::Timestamp>,
    title: Option<String>,
}

fn read_session_meta_only(
    path: &Path,
    filename_id: &str,
) -> Result<Option<SessionMetaSummary>, &'static str> {
    const META_LINE_MAX: u64 = 64 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| "unparseable_session_meta")?;
    let metadata = file.metadata().map_err(|_| "unparseable_session_meta")?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        let mut reader = BufReader::new(file.take(META_LINE_MAX));
        reader
            .read_until(b'\n', &mut buf)
            .map_err(|_| "unparseable_session_meta")?;
    } else {
        let Some(binary) = ZSTD.iter().find(|binary| Path::new(binary).is_file()) else {
            return Err("zstd_unavailable");
        };
        let mut child = Decoder(
            Command::new(binary)
                .env_clear()
                .args(["-qdc", "-M64MB"])
                .stdin(file)
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| "zstd_unavailable")?,
        );
        let stdout = child.0.stdout.take().ok_or("unparseable_session_meta")?;
        let mut reader = BufReader::new(stdout.take(META_LINE_MAX));
        reader
            .read_until(b'\n', &mut buf)
            .map_err(|_| "unparseable_session_meta")?;
        drop(child);
    }
    if !buf.ends_with(b"\n") {
        return Err("unparseable_session_meta");
    }
    let meta: Value = serde_json::from_slice(&buf).map_err(|_| "unparseable_session_meta")?;
    let p = &meta["payload"];
    let (Some(id), Some(cwd)) = (p["id"].as_str(), p["cwd"].as_str()) else {
        return Err("unparseable_session_meta");
    };
    if meta["type"] != "session_meta" || id != filename_id || !Path::new(cwd).is_absolute() {
        return Err("unparseable_session_meta");
    }
    if (!p["thread_source"].is_null() && p["thread_source"] != "user")
        || (!p["source"].is_null()
            && !matches!(
                p["source"].as_str(),
                Some("cli" | "vscode" | "appServer" | "app_server")
            ))
    {
        return Ok(None);
    }
    let started_at = meta["timestamp"]
        .as_str()
        .or_else(|| p["timestamp"].as_str())
        .and_then(|s| s.parse().ok())
        .or_else(|| {
            metadata
                .created()
                .ok()
                .and_then(super::activity::system_time_to_timestamp)
        });
    let meta_title = p["title"]
        .as_str()
        .or_else(|| p["thread_name"].as_str())
        .map(str::to_owned);
    Ok(Some(SessionMetaSummary {
        cwd: cwd.to_owned(),
        started_at,
        title: meta_title,
    }))
}

// A giant payload may be a workspace switch. Only skip a structured
// line when its native header identifies a message or event first.
// Never search the payload itself for markers that might be quoted text.
fn safe_to_skip_long_line(line: &[u8]) -> bool {
    let line = line.trim_ascii_start();
    if !line.starts_with(b"{") {
        return !line.is_empty();
    }
    const PAYLOAD: &[u8] = br#""payload""#;
    let prefix = &line[..line.len().min(512)];
    let Some(start) = prefix.windows(PAYLOAD.len()).position(|w| w == PAYLOAD) else {
        return false;
    };
    let Some(header) = prefix[..start].trim_ascii_end().strip_suffix(b",") else {
        return false;
    };
    let mut header = header.to_vec();
    header.push(b'}');
    serde_json::from_slice::<Value>(&header)
        .is_ok_and(|v| matches!(v["type"].as_str(), Some("response_item" | "event_msg")))
}

fn utterance(row: &Value, index: u64) -> Option<Step> {
    let msg = &row["payload"];
    if row["type"] != "response_item"
        || msg["type"] != "message"
        || (!msg["status"].is_null() && msg["status"] != "completed")
        || msg["hidden"] == true
        || msg["is_hidden"] == true
        || msg["recipient"].as_str().is_some_and(|r| r != "all")
    {
        return None;
    }
    let (speaker, kind) = match msg["role"].as_str()? {
        "user" if msg["phase"].is_null() => (Speaker::User, "input_text"),
        "assistant"
            if msg["phase"].is_null()
                || msg["phase"] == "final_answer"
                || msg["phase"] == "commentary" =>
        {
            (Speaker::Assistant, "output_text")
        }
        _ => return None,
    };
    let md = &msg["internal_chat_message_metadata_passthrough"];
    let text = msg["content"]
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(i, part)| {
            if part["type"] != kind {
                return None;
            }
            let text = part["text"].as_str()?.trim();
            if text.is_empty() {
                return None;
            }
            if matches!(speaker, Speaker::User) {
                let kinds = &md["content_item_kinds"];
                let metadata = &md["content_item_metadata"];
                if (!kinds.is_null() && kinds[i] != "user.text")
                    || (!metadata.is_null() && metadata[i]["provenance"]["type"] != "user")
                {
                    return None;
                }
                // Only older rollouts lack per-part authorship. A user may
                // legitimately quote a wrapper or start a question with JSX.
                if kinds.is_null()
                    && metadata.is_null()
                    && [
                        "# AGENTS.md",
                        "<environment_context>",
                        "<turn_aborted>",
                        "<subagent_notification>",
                        "<user_instructions>",
                        "<skill>",
                        "Message Type:",
                        "You are a coding agent",
                        "# Context from my IDE",
                    ]
                    .iter()
                    .any(|p| text.starts_with(p))
                {
                    return None;
                }
            }
            Some(text)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return None;
    }
    Some(Step {
        index,
        speaker,
        at: row["timestamp"].as_str().and_then(|s| s.parse().ok()),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn oversized_records_cannot_hide_a_project_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let meta = json!({"type":"session_meta","payload":{"id":id,"cwd":root}});
        let msg = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"visible"}]}});
        let large = "x".repeat(LINE as usize);
        let payload = json!({"cwd":root.join("foreign"), "extra":large});
        let sw = format!(r#"{{"type":"turn_context","payload":{payload}}}"#);
        let late = format!(r#"{{"payload":{payload},"type":"turn_context"}}"#);
        let event =
            format!(r#"{{"timestamp":"2026-01-01","type":"event_msg","payload":{payload}}}"#);
        for (row, visible) in [(sw, 1), (late, 1), (event, 2)] {
            let data = format!("{meta}\n{msg}\n{row}\n{msg}\n");
            let mut remaining = TOTAL;
            let mut coverage = Coverage::default();
            let session = parse_session(
                &mut data.as_bytes(),
                id,
                &root,
                Some(data.len() as u64),
                &mut remaining,
                &mut coverage,
            )
            .unwrap()
            .unwrap();
            assert!(coverage.truncated);
            assert_eq!(session.steps.len(), visible);
            assert_eq!(session.steps[0].index, 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn decoder_requires_success_and_charges_discarded_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let meta = json!({"type":"session_meta","payload":{"id":id,"cwd":root}});
        let msg = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"visible"}]}});
        let switch = json!({"type":"turn_context","payload":{"cwd":root.join("other")}});
        let prefix = format!("{meta}\ninvalid\n{msg}\n{switch}\n");
        let stream = format!("{prefix}{}", "x".repeat(65536));
        let input = root.join("input");
        fs::write(&input, &stream).unwrap();
        // cat emits the entire fixture before failing on the missing file.
        let run = |fail: bool, remaining: &mut u64, coverage: &mut Coverage| {
            let mut command = Command::new("/bin/cat");
            command.arg(&input);
            if fail {
                command.arg(root.join("missing"));
            }
            let child = command
                .env_clear()
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            decode(child, id, &root, remaining, coverage)
        };
        let mut coverage = Coverage::default();
        let mut remaining = TOTAL;
        let session = run(false, &mut remaining, &mut coverage).unwrap().unwrap();
        assert_eq!(session.steps.len(), 1);
        assert_eq!(session.steps[0].index, 3);
        assert_eq!(coverage.skipped, 1);
        assert!(coverage.truncated);
        assert_eq!(remaining, TOTAL - stream.len() as u64);

        assert!(run(true, &mut remaining, &mut coverage).is_err());
        assert_eq!(remaining, TOTAL - 2 * stream.len() as u64);

        let mut remaining = prefix.len() as u64 + 1;
        assert!(run(false, &mut remaining, &mut coverage).is_err());
        assert_eq!(remaining, 0);
    }

    #[test]
    fn compressed_input_and_start_limits_precede_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = root.join("rollout-a.jsonl.zst");
        fs::write(&file, b"ab").unwrap();
        for (starts, compressed) in [(0, TOTAL), (MAX_STARTS, 1)] {
            let mut coverage = Coverage::default();
            let mut budget = Budget {
                remaining: TOTAL,
                compressed,
                starts,
            };
            assert!(read_session(&file, "rollout-a", root, &mut budget, &mut coverage).is_err());
            assert!(coverage.truncated);
            assert_eq!(budget.starts, starts);
            assert_eq!(budget.compressed, compressed);
            assert_eq!(coverage.zstd_unavailable, None);
        }
    }

    #[test]
    fn user_authorship_precedes_legacy_envelope_filter() {
        let mut row = json!({"type":"response_item","payload":{
            "type":"message","role":"user","content":[
                {"type":"input_text","text":"<Button /> 为什么报错 #42"},
                {"type":"input_text","text":"<turn_aborted> 是什么意思？"},
                {"type":"input_text","text":"internal note"}
            ],
            "internal_chat_message_metadata_passthrough":{
                "content_item_kinds":["user.text","user.text","user.text"],
                "content_item_metadata":[
                    {"provenance":{"type":"user"}},
                    {"provenance":{"type":"user"}},
                    {"provenance":{"type":"harness"}}
                ]
            }
        }});
        assert_eq!(
            utterance(&row, 2).unwrap().text,
            "<Button /> 为什么报错 #42\n<turn_aborted> 是什么意思？"
        );
        row["payload"]["internal_chat_message_metadata_passthrough"] = Value::Null;
        row["payload"]["content"] = json!([
            {"type":"input_text","text":"<environment_context>private</environment_context>"},
            {"type":"input_text","text":"<turn_aborted>interrupted</turn_aborted>"},
            {"type":"input_text","text":"<Panel> 错了 #46"}
        ]);
        assert_eq!(utterance(&row, 3).unwrap().text, "<Panel> 错了 #46");
    }

    #[test]
    fn scoped_rollout_preserves_offsets_across_oversize_and_private_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("sessions/2026/12/12");
        fs::create_dir_all(&dir).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let file = dir.join(format!("rollout-2026-12-12-{id}.jsonl"));
        let mut meta =
            json!({"type":"session_meta","payload":{"id":id,"cwd":root,"source":"vscode"}});
        let user = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"injected"},{"type":"input_text","text":"hello"},{"type":"input_image","image_url":"data:"}],
            "internal_chat_message_metadata_passthrough":{"content_item_kinds":["agents_md.instructions","user.text","user.image"]}}});
        let answer = json!({"timestamp":"2026-12-12T00:00:00Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"world"}]}});
        let mut private = answer.clone();
        private["payload"]["phase"] = json!("analysis");
        let body = format!(
            "{user}\n{private}\n{}\n{answer}\n{user}",
            "x".repeat(LINE as usize + 1)
        );
        fs::write(&file, format!("{meta}\n{body}")).unwrap();
        fs::write(
            dir.join(format!("rollout-2099-12-12-{id}.jsonl.zst")),
            "stale",
        )
        .unwrap();
        let mut found = Vec::new();
        let coverage = scan(&root, &root, Some(id), &mut |c| found.push(c)).unwrap();
        assert!(coverage.truncated);
        assert_eq!(coverage.sessions, 1);
        assert_eq!(coverage.skipped, 2);
        let steps = &found[0].steps;
        assert_eq!(
            steps
                .iter()
                .map(|s| (s.index, s.text.as_str()))
                .collect::<Vec<_>>(),
            [(2, "hello"), (5, "world")]
        );
        assert!(steps[1].at.is_some());
        scan(&root, &dir, None, &mut |_| panic!("wrong workspace")).unwrap();
        meta["payload"]["source"] = json!({"subagent":{}});
        fs::write(&file, format!("{meta}\n{user}\n")).unwrap();
        scan(&root, &root, None, &mut |_| panic!("subagent")).unwrap();
    }
}
