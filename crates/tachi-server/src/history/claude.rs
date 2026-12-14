use super::{same_workspace, valid_session_id, Conversation, Coverage, Speaker, Step};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const UNAVAILABLE: &str = "claude_unavailable";
const LINE: u64 = 1024 * 1024;
const SESSION: u64 = 256 * LINE;
const TOTAL: u64 = 1024 * LINE;
const MAX_ENTRIES: usize = 50_000;

pub(super) fn scan(
    root: &Path,
    workspace: &Path,
    target: Option<&str>,
    visit: &mut dyn FnMut(Conversation),
) -> Result<Coverage, String> {
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(UNAVAILABLE.into());
    }
    let mut coverage = Coverage::default();
    let mut entries = MAX_ENTRIES;
    let mut files = HashMap::new();
    let mut dirs = vec![root.to_owned()];
    'discover: while let Some(dir) = dirs.pop() {
        let children = match fs::read_dir(&dir) {
            Ok(children) => children,
            Err(_) if dir == root => return Err(UNAVAILABLE.into()),
            Err(_) => {
                coverage.skipped += 1;
                continue;
            }
        };
        for entry in children {
            if entries == 0 {
                coverage.truncated = true;
                break 'discover;
            }
            entries -= 1;
            let Ok((entry, kind)) = entry.and_then(|e| e.file_type().map(|t| (e, t))) else {
                coverage.skipped += 1;
                continue;
            };
            if dir == root {
                if kind.is_dir() {
                    dirs.push(entry.path());
                }
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
                continue;
            };
            if !kind.is_file() || target.is_some_and(|t| t != id) || !valid_session_id("claude", id)
            {
                continue;
            }
            let candidate = (
                entry.metadata().and_then(|m| m.modified()).ok(),
                entry.path(),
            );
            if files.get(id).is_none_or(|old| &candidate > old) {
                files.insert(id.to_owned(), candidate);
            }
        }
        if dir == root {
            dirs.sort_unstable();
        }
    }
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_unstable_by(|a, b| b.1.cmp(&a.1));
    let mut budget = TOTAL;
    for (id, (_, path)) in files {
        match read_session(&path, &id, workspace, &mut budget, &mut coverage) {
            Ok(Some(session)) => {
                coverage.sessions += 1;
                visit(session);
            }
            Ok(None) => (),
            Err(_) => coverage.skipped += 1,
        }
        if budget == 0 || target.is_some() {
            coverage.truncated |= budget == 0;
            break;
        }
    }
    Ok(coverage)
}

fn read_session(
    path: &Path,
    id: &str,
    workspace: &Path,
    budget: &mut u64,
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
        return Err(io::ErrorKind::InvalidData.into());
    }
    let cap = metadata.len().min(SESSION).min(*budget);
    let mut reader = BufReader::new(file.take(cap));
    let result = parse_session(&mut reader, id, workspace, coverage);
    // Charge read-ahead even on rejection, but not the unread tail of a foreign file.
    let left = reader.get_ref().limit();
    *budget -= cap - left;
    coverage.truncated |= cap < metadata.len() && left == 0;
    result
}

fn parse_session(
    reader: &mut impl BufRead,
    id: &str,
    workspace: &Path,
    coverage: &mut Coverage,
) -> io::Result<Option<Conversation>> {
    let mut buf = Vec::new();
    let mut steps = Vec::new();
    let mut admitted = false;
    for index in 1.. {
        buf.clear();
        let n = reader.by_ref().take(LINE).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        // Even an oversized metadata line could carry a workspace transition.
        if !buf.ends_with(b"\n") {
            coverage.skipped += 1;
            coverage.truncated |= n as u64 == LINE;
            break;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&buf) else {
            coverage.skipped += 1;
            continue;
        };
        if !row["sessionId"].is_null() && row["sessionId"].as_str() != Some(id) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !row["cwd"].is_null() {
            let Some(cwd) = row["cwd"]
                .as_str()
                .map(Path::new)
                .filter(|p| p.is_absolute())
            else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            if !same_workspace(cwd, workspace) {
                if !admitted {
                    return Ok(None);
                }
                coverage.truncated = true;
                break;
            }
            admitted = true;
        }
        if !admitted
            || row["isSidechain"] == true
            || row["isMeta"] == true
            || row["isApiErrorMessage"] == true
        {
            continue;
        }
        let message = &row["message"];
        let speaker = match (row["type"].as_str(), message["role"].as_str()) {
            (Some("user"), Some("user")) => Speaker::User,
            (Some("assistant"), Some("assistant")) => Speaker::Assistant,
            _ => continue,
        };
        let text = match &message["content"] {
            Value::String(s) => s.trim().to_owned(),
            Value::Array(items) => items
                .iter()
                .filter(|item| item["type"] == "text")
                .filter_map(|item| item["text"].as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        if !text.is_empty() {
            let at = row["timestamp"].as_str().and_then(|s| s.parse().ok());
            steps.push(Step {
                index,
                speaker,
                at,
                text,
            });
        }
    }
    Ok(admitted.then(|| Conversation {
        id: id.to_owned(),
        steps,
    }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    pub const ID: &str = "e275ad2e-032d-4a00-b910-776d27ac7b96";

    pub fn fixture(root: &Path, workspace: &Path) {
        let dir = root.join("project");
        let nested = dir.join(ID).join("subagents");
        fs::create_dir_all(&nested).unwrap();
        let first = json!({"sessionId":ID,"type":"user","cwd":workspace,"message":{"role":"user","content":" question "}});
        fs::write(nested.join("agent-a.jsonl"), format!("{first}\n")).unwrap();
        let mut data = format!("{{\"type\":\"session-owner\"}}\n{first}\n");
        for flag in ["isMeta", "isSidechain", "isApiErrorMessage"] {
            let mut hidden = first.clone();
            hidden[flag] = json!(true);
            data.push_str(&format!("{hidden}\n"));
        }
        let user = json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"more"},{"type":"tool_result","text":"private"}]}});
        let reply = json!({"type":"assistant","timestamp":"2026-01-01T00:00:00Z","message":{"role":"assistant","content":[{"type":"thinking","text":"private"},{"type":"text","text":"answer"},{"type":"tool_use","text":"private"}]}});
        let switch = json!({"cwd":workspace.join("other")});
        fs::write(
            dir.join(format!("{ID}.jsonl")),
            format!("{data}{user}\n{reply}\n{switch}\n{first}\n"),
        )
        .unwrap();
    }

    #[test]
    fn metadata_and_private_blocks_do_not_shift_or_bridge_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fixture(root, root);
        let c = scan(root, root, None, &mut |chat| {
            assert_eq!(
                chat.steps
                    .iter()
                    .map(|s| (s.index, s.text.as_str()))
                    .collect::<Vec<_>>(),
                [(2, "question"), (6, "more"), (7, "answer")]
            );
            assert_eq!(chat.steps[2].speaker, Speaker::Assistant);
            assert!(chat.steps[2].at.is_some());
        })
        .unwrap();
        assert_eq!((c.sessions, c.skipped, c.truncated), (1, 0, true));
    }

    #[test]
    fn rejected_files_charge_only_actual_reads_and_leave_room_for_local_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let foreign = root.join("foreign.jsonl");
        let local = root.join("local.jsonl");
        let mut budget = 64 * 1024;
        let mut coverage = Coverage::default();
        let turn = json!({"cwd":root,"type":"user","message":{"role":"user","content":"local"}});
        fs::write(&local, format!("{turn}\n")).unwrap();
        for row in [
            json!({"cwd":root.join("other")}),
            json!({"cwd":42}),
            json!({"sessionId":false}),
        ] {
            let before = budget;
            fs::write(
                &foreign,
                format!("{row}\n{turn}\n{}", "x".repeat(128 * 1024)),
            )
            .unwrap();
            let result = read_session(&foreign, ID, root, &mut budget, &mut coverage);
            if row["cwd"].is_string() {
                assert!(result.unwrap().is_none());
            } else {
                assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData));
            }
            assert!(budget > 0 && budget < before);
            assert!(!coverage.truncated);
        }
        let chat = read_session(&local, ID, root, &mut budget, &mut coverage)
            .unwrap()
            .unwrap();
        assert_eq!(chat.steps[0].text, "local");
        assert!(!coverage.truncated);
    }

    #[test]
    fn foreign_and_mismatched_sessions_are_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fixture(root, &root.join("foreign"));
        let check = || scan(root, root, None, &mut |_| panic!("unexpected session")).unwrap();
        let c = check();
        assert_eq!((c.sessions, c.skipped), (0, 0));
        let row = json!({"cwd":root,"sessionId":"wrong"});
        fs::write(root.join(format!("project/{ID}.jsonl")), format!("{row}\n")).unwrap();
        assert_eq!(check().skipped, 1);
    }
}
