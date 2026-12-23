//! Metadata-only cross-workspace reader for DSH sessions (`~/.dsh`).
//! Reads only the first JSONL header line of the highest canonical generation
//! and the optional projection-cache `title` row after checking lifecycle
//! identity. Never reads `session.lock`, event bodies, or `titleInput`.

use super::activity::{
    sanitize_activity_title, sanitize_workspace, system_time_to_timestamp, ActivityCandidate,
    ActivityScan,
};
use super::codex::{Decoder, ZSTD};
use super::consent::ActivityHarness;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const UNAVAILABLE: &str = "dsh_unavailable";
const MAX_ENTRIES: usize = 50_000;
const MAX_SESSIONS: usize = 512;
const HEADER_LINE_MAX: u64 = 64 * 1024;
const PROJCACHE_MAX_BYTES: u64 = 512 * 1024;

#[derive(Clone)]
struct GenerationCandidate {
    encoded_id: String,
    version: u64,
    compressed: bool,
    path: PathBuf,
    mtime: Option<jiff::Timestamp>,
}

fn valid_dsh_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw != "."
        && raw != ".."
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_generation(filename: &str) -> Option<(u64, bool)> {
    let (stem, compressed) = if let Some(s) = filename.strip_suffix(".jsonl.zstd") {
        (s, true)
    } else {
        let s = filename.strip_suffix(".jsonl")?;
        (s, false)
    };
    if stem == "session" {
        return Some((0, compressed));
    }
    let version_str = stem.strip_prefix("session.v")?;
    if version_str.is_empty()
        || version_str.starts_with('0')
        || !version_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let version = version_str.parse::<u64>().ok()?;
    (1..=999)
        .contains(&version)
        .then_some((version, compressed))
}

pub(super) fn scan_activity(
    root: &Path,
    observed_at: jiff::Timestamp,
) -> Result<ActivityScan, String> {
    let sessions_dir = root.join("sessions");
    for dir in [root, &sessions_dir] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(UNAVAILABLE.into());
        }
    }
    let projcache_dir = root.join("storages/session_projcache/sessions");
    let mut scan = ActivityScan::default();
    let mut entries = MAX_ENTRIES;
    let mut best_by_dir: HashMap<PathBuf, GenerationCandidate> = HashMap::new();

    let project_dirs = fs::read_dir(&sessions_dir).map_err(|_| UNAVAILABLE.to_owned())?;
    'walk: for proj_entry in project_dirs {
        if entries == 0 {
            scan.truncated = true;
            break;
        }
        entries -= 1;
        let Ok(proj_entry) = proj_entry else {
            scan.unavailable_sessions += 1;
            continue;
        };
        if !proj_entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(session_dirs) = fs::read_dir(proj_entry.path()) else {
            scan.unavailable_sessions += 1;
            continue;
        };
        for sess_entry in session_dirs {
            if entries == 0 {
                scan.truncated = true;
                break 'walk;
            }
            entries -= 1;
            let Ok(sess_entry) = sess_entry else {
                scan.unavailable_sessions += 1;
                continue;
            };
            if !sess_entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let encoded_id = match sess_entry.file_name().into_string() {
                Ok(s) => s,
                Err(_) => {
                    scan.unavailable_sessions += 1;
                    continue;
                }
            };
            let sess_dir = sess_entry.path();
            let Ok(files) = fs::read_dir(&sess_dir) else {
                scan.unavailable_sessions += 1;
                continue;
            };
            for file_entry in files {
                if entries == 0 {
                    scan.truncated = true;
                    break 'walk;
                }
                entries -= 1;
                let Ok(file_entry) = file_entry else {
                    scan.unavailable_sessions += 1;
                    continue;
                };
                if !file_entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Some(name) = file_entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Some((version, compressed)) = parse_generation(&name) else {
                    continue;
                };
                let mtime = file_entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(system_time_to_timestamp);
                let candidate = GenerationCandidate {
                    encoded_id: encoded_id.clone(),
                    version,
                    compressed,
                    path: file_entry.path(),
                    mtime,
                };
                let replace = best_by_dir.get(&sess_dir).is_none_or(|prev| {
                    (candidate.version, !candidate.compressed, &candidate.path)
                        > (prev.version, !prev.compressed, &prev.path)
                });
                if replace {
                    best_by_dir.insert(sess_dir.clone(), candidate);
                }
            }
        }
    }

    let mut candidates: Vec<_> = best_by_dir.into_values().collect();
    candidates.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.path.cmp(&a.path)));
    if candidates.len() > MAX_SESSIONS {
        candidates.truncate(MAX_SESSIONS);
        scan.truncated = true;
    }

    for candidate in candidates {
        match read_session_header(&candidate) {
            Ok(Some(header)) => {
                let (title, cache_mtime) = read_projcache_title(
                    &projcache_dir,
                    &candidate.encoded_id,
                    header.created_at_ms,
                    header.workspace.as_deref(),
                );
                let started_at = jiff::Timestamp::from_millisecond(header.created_at_ms).ok();
                let last_activity_at = [started_at, candidate.mtime, cache_mtime]
                    .into_iter()
                    .flatten()
                    .max();
                let (workspace, project) = header
                    .workspace
                    .as_deref()
                    .and_then(sanitize_workspace)
                    .map(|(w, p)| (Some(w), p))
                    .unwrap_or((None, None));
                let _ = observed_at;
                scan.sessions += 1;
                scan.items.push(ActivityCandidate {
                    harness: ActivityHarness::Dsh,
                    session_id: header.id.clone(),
                    title,
                    project,
                    workspace,
                    started_at,
                    last_activity_at,
                    unavailable_reason: None,
                    open_ref: format!("dsh://session/{}", header.id),
                });
            }
            Ok(None) => {}
            Err(reason) => {
                scan.unavailable_sessions += 1;
                if valid_dsh_id(&candidate.encoded_id) {
                    scan.items.push(ActivityCandidate {
                        harness: ActivityHarness::Dsh,
                        session_id: candidate.encoded_id.clone(),
                        title: None,
                        project: None,
                        workspace: None,
                        started_at: None,
                        last_activity_at: candidate.mtime,
                        unavailable_reason: Some(reason),
                        open_ref: format!("dsh://session/{}", candidate.encoded_id),
                    });
                }
            }
        }
    }
    Ok(scan)
}

struct DshHeader {
    id: String,
    created_at_ms: i64,
    workspace: Option<String>,
}

fn open_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn read_session_header(candidate: &GenerationCandidate) -> Result<Option<DshHeader>, &'static str> {
    let file = open_nofollow(&candidate.path).map_err(|_| "unparseable_session_header")?;
    let mut buf = Vec::new();
    if candidate.compressed {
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
        let stdout = child.0.stdout.take().ok_or("unparseable_session_header")?;
        let mut reader = BufReader::new(stdout.take(HEADER_LINE_MAX));
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|_| "unparseable_session_header")?;
        // Dropping `child` kills zstd immediately without decoding event bodies.
        drop(child);
        if n == 0 || !buf.ends_with(b"\n") {
            return Err("unparseable_session_header");
        }
    } else {
        let mut reader = BufReader::new(file.take(HEADER_LINE_MAX));
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|_| "unparseable_session_header")?;
        if n == 0 || !buf.ends_with(b"\n") {
            return Err("unparseable_session_header");
        }
    }

    let header: Value = serde_json::from_slice(&buf).map_err(|_| "unparseable_session_header")?;
    if header["type"] != "session" {
        return Err("unparseable_session_header");
    }
    if header["version"].as_u64() != Some(candidate.version) {
        return Err("unsupported_session_version");
    }
    let Some(id) = header["id"].as_str().filter(|s| valid_dsh_id(s)) else {
        return Err("unparseable_session_header");
    };
    let Some(created_at_ms) = header["createdAt"].as_i64() else {
        return Err("unparseable_session_header");
    };
    if header["origin"] == "subagent" || header["delegationDepth"].as_u64().unwrap_or(0) > 0 {
        return Ok(None);
    }
    let workspace = header["cwd"].as_str().map(str::to_owned);
    Ok(Some(DshHeader {
        id: id.to_owned(),
        created_at_ms,
        workspace,
    }))
}

fn read_projcache_title(
    projcache_dir: &Path,
    encoded_id: &str,
    expected_created_at_ms: i64,
    expected_cwd: Option<&str>,
) -> (Option<String>, Option<jiff::Timestamp>) {
    if !valid_dsh_id(encoded_id) {
        return (None, None);
    }
    let path = projcache_dir.join(format!("{encoded_id}.json"));
    let Ok(file) = open_nofollow(&path) else {
        return (None, None);
    };
    let Ok(meta) = file.metadata() else {
        return (None, None);
    };
    if meta.len() > PROJCACHE_MAX_BYTES {
        return (None, None);
    }
    let cache_mtime = meta.modified().ok().and_then(system_time_to_timestamp);
    let mut raw = Vec::new();
    if file
        .take(PROJCACHE_MAX_BYTES + 1)
        .read_to_end(&mut raw)
        .is_err()
        || raw.len() as u64 > PROJCACHE_MAX_BYTES
    {
        return (None, None);
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else {
        return (None, None);
    };
    let identity = &doc["record"]["identity"];
    if identity["createdAt"].as_i64() != Some(expected_created_at_ms) {
        return (None, None);
    }
    if identity["cwd"].as_str() != expected_cwd {
        return (None, None);
    }
    // Never inspect `titleInput` or any other projection row.
    let title = doc["record"]["rows"]["title"]["val"]
        .as_str()
        .and_then(sanitize_activity_title);
    (title, cache_mtime)
}
