//! Native, unarchived Codex rollouts. A physical line number survives filtering
//! and appends; the optional SQLite thread index can outlive the actual file.
use super::{same_workspace, Conversation, Coverage, Speaker, Step};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const LINE: u64 = 1024 * 1024;
const SESSION: u64 = 256 * LINE;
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
    let mut remaining = 1024 * LINE;
    let mut entries = 50_000;
    walk(
        &sessions,
        &[4, 2, 2],
        &mut entries,
        &mut coverage,
        &mut |path, coverage| {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                return true;
            };
            if !stem.starts_with("rollout-")
                || path.extension().is_none_or(|s| s != "jsonl")
                || target.is_some_and(|id| !stem.ends_with(id))
            {
                return true;
            }
            match read_session(path, workspace, target, &mut remaining, coverage) {
                Ok(Some(session)) => {
                    coverage.sessions += 1;
                    visit(session);
                    if target.is_some() {
                        return false;
                    }
                }
                Ok(None) => (),
                Err(_) => coverage.skipped += 1,
            }
            if remaining == 0 {
                coverage.truncated = true;
            }
            remaining > 0
        },
    )
    .map_err(|_| UNAVAILABLE.to_owned())?;
    Ok(coverage)
}

// DirEntry::file_type never follows links. Visit the newest dates first.
fn walk(
    dir: &Path,
    widths: &[usize],
    budget: &mut usize,
    coverage: &mut Coverage,
    file: &mut dyn FnMut(&Path, &mut Coverage) -> bool,
) -> io::Result<bool> {
    let mut paths = Vec::new();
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
        if let Some(width) = widths.first() {
            let name = entry.file_name();
            if kind.is_dir()
                && name.len() == *width
                && name.as_encoded_bytes().iter().all(u8::is_ascii_digit)
            {
                paths.push(entry.path());
            }
        } else if kind.is_file() {
            paths.push(entry.path());
        }
    }
    paths.sort_unstable();
    for path in paths.iter().rev() {
        if widths.is_empty() {
            if !file(path, coverage) {
                return Ok(false);
            }
        } else {
            match walk(path, &widths[1..], budget, coverage, file) {
                Ok(false) => return Ok(false),
                Err(_) => coverage.skipped += 1,
                Ok(true) => (),
            }
        }
    }
    Ok(true)
}

fn read_session(
    path: &Path,
    workspace: &Path,
    target: Option<&str>,
    remaining: &mut u64,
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
    let mut reader = BufReader::new(file.take(metadata.len()));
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
    if meta["type"] != "session_meta"
        || id.len() != 36
        || !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
        || !Path::new(cwd).is_absolute()
        || !path
            .file_stem()
            .is_some_and(|s| s.to_string_lossy().ends_with(id))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if target.is_some_and(|t| t != id)
        || (!p["thread_source"].is_null() && p["thread_source"] != "user")
        || (!p["source"].is_null()
            && !matches!(
                p["source"].as_str(),
                Some("cli" | "vscode" | "appServer" | "app_server")
            ))
        || !same_workspace(Path::new(cwd), workspace)
    {
        return Ok(None);
    }
    let size = metadata.len().saturating_sub(buf.len() as u64);
    let limit = size.min(SESSION).min(*remaining);
    *remaining -= limit;
    coverage.truncated |= limit < size;
    let mut body = reader.take(limit);
    let mut steps = Vec::new();
    let mut index = 1;
    while body.limit() > 0 {
        buf.clear();
        let n = body.by_ref().take(LINE).read_until(b'\n', &mut buf)?;
        index += 1;
        if !buf.ends_with(b"\n") {
            coverage.skipped += 1;
            if n as u64 == LINE {
                coverage.truncated = true;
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
        let mut found = Vec::new();
        let coverage = scan(&root, &root, Some(id), &mut |c| found.push(c)).unwrap();
        assert!(coverage.truncated);
        assert_eq!(coverage.sessions, 1);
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
