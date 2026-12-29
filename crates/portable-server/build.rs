//! Match tachi-bootstrap provenance without linking the product bootstrap crate.
//! Debug builds use commit time, release builds use UTC, and SOURCE_DATE_EPOCH wins.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");

    println!("cargo:rerun-if-env-changed=TACHI_BUILD_WORKTREE");

    let git_sha = capture("git", &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GIT_SHA={git_sha}");

    println!("cargo:rustc-env=BUILD_TIME={}", build_time());

    for path in git_rerun_paths() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn build_time() -> String {
    if let Some(epoch) = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        return format_utc(epoch);
    }
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        return capture("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])
            .unwrap_or_else(|| "unknown".to_string());
    }
    capture("git", &["log", "-1", "--format=%ct", "HEAD"])
        .and_then(|v| v.parse::<i64>().ok())
        .map(format_utc)
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_utc(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn git_rerun_paths() -> Vec<PathBuf> {
    let Some(git_dir) = capture("git", &["rev-parse", "--git-dir"]) else {
        return Vec::new();
    };
    let common_dir =
        capture("git", &["rev-parse", "--git-common-dir"]).unwrap_or_else(|| git_dir.clone());
    let cwd = std::env::current_dir().unwrap_or_default();
    let git_dir = cwd.join(git_dir);
    let common_dir = cwd.join(common_dir);

    let mut paths = Vec::new();
    push_if_exists(&mut paths, git_dir.join("HEAD"));

    if let Some(symref) = capture("git", &["symbolic-ref", "-q", "HEAD"]) {
        let refs_root = common_dir.join("refs");
        let mut candidate = common_dir.join(&symref);
        while !candidate.exists() && candidate.starts_with(&refs_root) && candidate != refs_root {
            match candidate.parent() {
                Some(parent) => candidate = parent.to_path_buf(),
                None => break,
            }
        }
        if candidate.starts_with(&refs_root) {
            push_if_exists(&mut paths, candidate);
        }
    }

    push_if_exists(&mut paths, common_dir.join("packed-refs"));
    paths
}

fn push_if_exists(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if path.exists() {
        paths.push(path);
    }
}

fn capture(cmd: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(cmd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
