//! Exercise the standalone entrypoint without changing the test process's HOME.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixture(prefix: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&path).unwrap();
    path.canonicalize().unwrap()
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
    assert!(home.join("projects/broken").is_symlink());
    assert!(home.join("runs/poke_example/data").is_file());
    fs::remove_dir_all(root).unwrap();
}
