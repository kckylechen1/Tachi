//! Exercise the standalone entrypoint without changing the test process's HOME.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixture(prefix: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&path).unwrap();
    path.canonicalize().unwrap()
}

#[test]
fn target_discovery_previews_shared_artifacts_without_redirecting_deletion() {
    let root = fixture("clean-target");
    let shared = root.join(".cache/sigil-shared-target");
    let configured = root.join("other-output");
    let run = |args: &[&str], env: Option<&str>, success| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tachi-clean"));
        command
            .current_dir(&root)
            .env("HOME", &root)
            .env_remove("TACHI_SHARED_CARGO_TARGET_DIR")
            .env_remove("CARGO_TARGET_DIR")
            .args(["target", "--json"])
            .args(args);
        if let Some(path) = env {
            command.env("CARGO_TARGET_DIR", path);
        }
        let result = command.output().unwrap();
        assert_eq!(result.status.success(), success, "{result:?}");
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    for missing in [&[][..], &[shared.to_str().unwrap()]] {
        let report = run(missing, None, true);
        assert!(report["candidates"].as_array().unwrap().is_empty());
        assert!(report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("nothing to clean"));
    }
    for dir in [&shared, &configured] {
        fs::create_dir_all(dir.join("debug")).unwrap();
        fs::write(dir.join("debug/active"), b"build").unwrap();
    }
    let report = run(&[], None, true);
    assert_eq!(report["target_dir"], shared.to_str().unwrap());
    assert_eq!(report["candidates"][0]["bytes"], 5);
    run(&["--force"], None, false);
    run(&[shared.to_str().unwrap(), "--force"], None, false);
    let report = run(&[], Some("other-output"), true);
    assert_eq!(report["target_dir"], configured.to_str().unwrap());
    run(&["--force"], Some("other-output"), false);

    fs::create_dir_all(root.join("target/debug")).unwrap();
    let report = run(&[], Some("other-output"), true);
    assert_eq!(report["target_dir"], configured.to_str().unwrap());
    run(&[".", "--force"], Some("target"), false);
    let nested = root.join("target/debug/shared/debug");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("active"), b"build").unwrap();
    run(&[".", "--force"], Some("target/debug/shared"), false);
    assert_eq!(fs::read(nested.join("active")).unwrap(), b"build");
    fs::rename(root.join("target/debug/shared"), root.join("saved")).unwrap();
    run(&[".", "--force"], Some("other-output"), true);
    assert!(!root.join("target/debug").exists());
    #[cfg(unix)]
    {
        fs::create_dir_all(shared.join("deps")).unwrap();
        std::os::unix::fs::symlink(&shared, root.join("target/release")).unwrap();
        run(&[".", "--force"], None, false);
        assert!(shared.join("deps").exists());
        fs::create_dir_all(root.join("outside/target/debug")).unwrap();
        fs::create_dir(root.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/target"), root.join("linked/target"))
            .unwrap();
        run(&["linked/target", "--force"], None, false);
        run(&["linked/target/", "--force"], None, false);
        assert!(root.join("outside/target/debug").exists());

        // Non-"target" symlink names pointing to an external target or repo root,
        // relative paths traversing a symlinked ancestor, and symlinked build
        // subdirectories must all stay report-only.
        std::os::unix::fs::symlink(
            root.join("outside/target"),
            root.join("linked/custom-target"),
        )
        .unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("linked-repo")).unwrap();
        run(&["linked/custom-target", "--force"], None, false);
        run(&["linked-repo", "--force"], None, false);
        run(&["linked-repo/target", "--force"], None, false);
        run(
            &[root.join("linked-repo/target").to_str().unwrap(), "--force"],
            None,
            false,
        );
        assert!(root.join("outside/target/debug").exists());

        fs::create_dir_all(root.join("sub-linked/target/release")).unwrap();
        std::os::unix::fs::symlink(
            root.join("outside/target/debug"),
            root.join("sub-linked/target/debug"),
        )
        .unwrap();
        run(&["sub-linked", "--force"], None, false);
        assert!(root.join("sub-linked/target/debug").is_symlink());
        assert!(root.join("outside/target/debug").exists());
    }
    for dir in [&shared, &configured] {
        assert_eq!(fs::read(dir.join("debug/active")).unwrap(), b"build");
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn inventory_without_logs_distinguishes_retained_evidence_from_deletion_candidates() {
    use std::os::unix::fs::symlink;
    let root = fixture("inventory");
    let home = root.join("home");
    for file in [
        "tachi-memory.db.migration-bak.20261130",
        "global/memory.db.migration-bak.20261130",
        "projects/local/tachi-memory.db.migration-bak.20261130",
        "runs/poke_example/data",
        "pre-recall-20261130/data",
        "pre-v48-backup-20261130/data",
        "runs/owned/receipt",
        "global/tachi-memory.db",
        "global/tachi-memory.db.connections.json",
    ] {
        let path = home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"evidence").unwrap();
    }
    fs::create_dir(home.join("projects/empty")).unwrap();
    symlink(root.join("missing"), home.join("projects/broken")).unwrap();
    symlink(home.join("global"), home.join("projects/linked")).unwrap();
    symlink(home.join("global"), home.join("pre-recall-20261130/linked")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tachi-clean"));
    command
        .args(["tachi", "--inventory", "--json", "--home"])
        .arg(&home);
    let result = command.output().unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert!(report["candidates"].as_array().unwrap().is_empty());
    let entries = report["retained"].as_array().unwrap();
    assert_eq!(entries.len(), 8, "{entries:?}");
    for (kind, count) in [
        ("migration-backup", 3),
        ("snapshot", 2),
        ("poke-run", 1),
        ("broken-project-link", 1),
        ("empty-project", 1),
    ] {
        assert_eq!(entries.iter().filter(|e| e["kind"] == kind).count(), count);
    }
    assert_eq!(
        entries
            .iter()
            .map(|e| e["observed_bytes"].as_u64().unwrap())
            .sum::<u64>(),
        48
    );
    let forced = command.arg("--force").output().unwrap();
    assert!(!forced.status.success());
    assert!(!command.arg("--dry-run").output().unwrap().status.success());
    assert!(home.join("projects/broken").is_symlink());
    assert!(home.join("runs/poke_example/data").is_file());
    fs::remove_dir_all(root).unwrap();
}
