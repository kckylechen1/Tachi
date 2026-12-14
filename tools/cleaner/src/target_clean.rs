use std::path::{Path, PathBuf};

use crate::wt_clean::OutputFormat;

#[derive(Debug)]
pub struct TargetCleanOptions {
    pub path: Option<PathBuf>,
    pub force: bool,
    pub output: OutputFormat,
}

#[derive(Debug, serde::Serialize)]
struct TargetCleanReport {
    action: &'static str,
    path: String,
    target_dir: Option<String>,
    dry_run: bool,
    removed: Vec<String>,
    candidates: Vec<TargetCleanCandidate>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
struct TargetCleanCandidate {
    path: String,
    #[serde(skip)]
    fs_path: PathBuf,
    kind: &'static str,
    exists: bool,
    bytes: u64,
}

pub fn run_target_clean(options: TargetCleanOptions) -> Result<(), String> {
    let mut report = plan_target_clean(options.path.as_deref(), !options.force);
    if options.force && report.errors.is_empty() {
        execute_target_clean(&mut report);
    }

    emit_report(&report, options.output)?;
    if report.errors.is_empty() {
        Ok(())
    } else {
        Err(report.errors.join("; "))
    }
}

fn plan_target_clean(path: Option<&Path>, dry_run: bool) -> TargetCleanReport {
    let mut report = TargetCleanReport {
        action: "target-clean",
        path: path.unwrap_or(Path::new(".")).display().to_string(),
        target_dir: None,
        dry_run,
        removed: Vec::new(),
        candidates: Vec::new(),
        warnings: Vec::new(),
        errors: Vec::new(),
    };

    let (target_dir, preview_only) = match resolve_target_dir(path) {
        Ok(resolved) => resolved,
        Err(error) => {
            report.errors.push(error);
            return report;
        }
    };
    match std::fs::metadata(&target_dir) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            report.warnings.push(format!(
                "{} does not exist; nothing to clean",
                target_dir.display()
            ));
            return report;
        }
        Ok(_) => {
            report
                .errors
                .push(format!("{} is not a directory", target_dir.display()));
            return report;
        }
        Err(err) => {
            report
                .errors
                .push(format!("cannot inspect {}: {err}", target_dir.display()));
            return report;
        }
    }
    report.target_dir = Some(target_dir.display().to_string());
    if preview_only {
        let message =
            "configured, shared or linked Cargo target is report-only; --force is refused";
        if !dry_run {
            report.errors.push(message.into());
            return report;
        }
        report.warnings.push(message.into());
    }

    for (path, kind) in target_artifacts(&target_dir) {
        let exists = path.exists();
        report.candidates.push(TargetCleanCandidate {
            bytes: if exists {
                crate::observed_bytes(&path)
            } else {
                0
            },
            path: path.display().to_string(),
            fs_path: path,
            kind,
            exists,
        });
    }

    if report.candidates.iter().all(|candidate| !candidate.exists) {
        report
            .warnings
            .push("no cleanable target artifacts found".to_string());
    }

    report
}

fn execute_target_clean(report: &mut TargetCleanReport) {
    for candidate in &report.candidates {
        if !candidate.exists {
            continue;
        }
        let path = &candidate.fs_path;
        match std::fs::remove_dir_all(path) {
            Ok(()) => report.removed.push(candidate.path.clone()),
            Err(err) => report
                .errors
                .push(format!("failed to remove {}: {err}", candidate.path)),
        }
    }
    if report.errors.is_empty() {
        report.dry_run = false;
    }
}

fn target_artifacts(target_dir: &Path) -> [(PathBuf, &'static str); 6] {
    let release_dir = target_dir.join("release");
    [
        (target_dir.join("debug"), "debug"),
        (release_dir.join("deps"), "release-deps"),
        (release_dir.join("build"), "release-build"),
        (release_dir.join("incremental"), "release-incremental"),
        (release_dir.join("examples"), "release-examples"),
        (release_dir.join(".fingerprint"), "release-fingerprint"),
    ]
}

/// Only the existing local target route authorizes removal. Discovery via
/// Cargo or a shared worktree setting adds visibility, never deletion scope.
fn resolve_target_dir(path: Option<&Path>) -> Result<(PathBuf, bool), String> {
    fn absolute(path: &Path) -> Result<PathBuf, String> {
        std::path::absolute(path).map_err(|e| format!("cannot resolve {}: {e}", path.display()))
    }

    fn same_dir(a: &Path, b: &Path) -> bool {
        a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
    }

    /// True if `raw` is a relative path that traverses a symlink component from
    /// the current working directory. System root symlinks above `cwd` (such as
    /// macOS `/var` -> `/private/var`) are intentionally outside this walk.
    fn relative_traverses_symlink(raw: &Path) -> Result<bool, String> {
        if !raw.is_relative() {
            return Ok(false);
        }
        let mut cursor = std::env::current_dir()
            .map_err(|e| format!("cannot resolve current directory: {e}"))?;
        for component in raw.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    cursor.push("..");
                }
                std::path::Component::Normal(part) => {
                    cursor.push(part);
                    if cursor.is_symlink() {
                        return Ok(true);
                    }
                }
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
            }
        }
        Ok(false)
    }

    let cargo = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| absolute(Path::new(&value)))
        .transpose()?;
    let shared = crate::wt_open::default_shared_cargo_target_dir();
    // Strip trailing separators before inspecting the final component. On
    // Unix, lstat("target/") dereferences a link that lstat("target") sees.
    let requested: PathBuf = absolute(path.unwrap_or(Path::new(".")))?
        .components()
        .collect();
    if let (None, Some(dir)) = (path, &cargo) {
        return Ok((dir.clone(), true));
    }
    let configured = [cargo.as_ref(), shared.as_ref().ok()];
    let requested_is_symlink = requested.is_symlink();
    if configured
        .into_iter()
        .flatten()
        .any(|dir| same_dir(&requested, dir))
        || (requested.ends_with("target") && requested_is_symlink)
    {
        return Ok((requested, true));
    }
    let traversed_symlink = requested_is_symlink
        || requested.parent().is_some_and(Path::is_symlink)
        || path
            .map(relative_traverses_symlink)
            .transpose()?
            .unwrap_or(false);

    let root = requested
        .canonicalize()
        .map_err(|err| format!("cannot canonicalize path: {err}"))?;
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    let local = if root.file_name().is_some_and(|name| name == "target") {
        root
    } else {
        root.join("target")
    };
    if path.is_none()
        && !local
            .try_exists()
            .map_err(|err| format!("cannot inspect {}: {err}", local.display()))?
    {
        return Ok((shared?, true));
    }
    // Removal is recursive. Reject the whole plan before touching any
    // sibling if a configured cache contains or lies inside a removal tree.
    let artifacts = target_artifacts(&local);
    let overlaps = |dir: &Path| {
        artifacts
            .iter()
            .any(|(path, _)| path.starts_with(dir) || dir.starts_with(path))
    };
    let protected = configured
        .into_iter()
        .flatten()
        .any(|dir| overlaps(dir) || dir.canonicalize().is_ok_and(|real| overlaps(&real)));
    let linked_artifact = artifacts.iter().any(|(path, _)| path.is_symlink());
    let preview_only = protected
        || traversed_symlink
        || local.is_symlink()
        || local.join("release").is_symlink()
        || linked_artifact;
    Ok((local, preview_only))
}

fn emit_report(report: &TargetCleanReport, output: OutputFormat) -> Result<(), String> {
    match output {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(report)
                .map_err(|err| format!("serialize report: {err}"))?
        ),
        OutputFormat::Text => {
            let mode = if report.dry_run { "dry-run" } else { "force" };
            println!("tachi-clean target ({mode})");
            println!("  path: {}", report.path);
            if let Some(target_dir) = &report.target_dir {
                println!("  target: {target_dir}");
            }
            for candidate in &report.candidates {
                println!(
                    "  candidate: {} exists={} bytes={}",
                    candidate.path, candidate.exists, candidate.bytes
                );
            }
            for removed in &report.removed {
                println!("  removed: {removed}");
            }
            for warning in &report.warnings {
                println!("  warning: {warning}");
            }
            for error in &report.errors {
                println!("  error: {error}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_clean_keeps_release_outputs_and_removes_only_build_artifacts() {
        let root = unique_temp_dir("tachi-clean-target-test");
        let release = root.join("target/release");
        std::fs::create_dir_all(release.join("deps")).unwrap();
        std::fs::create_dir_all(release.join("build")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(release.join("tachi"), "release-binary").unwrap();
        std::fs::write(release.join("deps/libtachi.rlib"), "dep").unwrap();
        std::fs::write(root.join("target/debug/tachi"), "debug-binary").unwrap();

        let mut report = plan_target_clean(Some(&root), true);
        assert!(report.errors.is_empty());
        assert_eq!(
            report
                .candidates
                .iter()
                .filter(|candidate| candidate.exists)
                .count(),
            3
        );

        execute_target_clean(&mut report);
        assert!(report.errors.is_empty());
        assert!(release.join("tachi").exists());
        assert!(!release.join("deps").exists());
        assert!(!release.join("build").exists());
        assert!(!root.join("target/debug").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn target_clean_accepts_target_dir_directly() {
        let root = unique_temp_dir("tachi-clean-target-direct-test");
        let target = root.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();

        let report = plan_target_clean(Some(&target), true);

        assert!(report.errors.is_empty());
        assert_eq!(
            report.target_dir.as_deref(),
            Some(std::fs::canonicalize(&target).unwrap().to_str().unwrap())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
