use std::process::Command;

#[test]
fn memstatus_is_configured_before_sqlite_init_only_for_opted_in_daemons() {
    let home = tempfile::tempdir().unwrap();
    // A file cannot be a database's parent. Fail startup before serving.
    let blocked = home.path().join("blocked");
    std::fs::write(&blocked, []).unwrap();
    let tachi = env!("CARGO_BIN_EXE_tachi");
    let server = env!("CARGO_BIN_EXE_tachi-server");
    for (bin, value, args, enabled) in [
        (tachi, Some("0"), &["--daemon", "--port", "6919"][..], true),
        (
            server,
            Some("0"),
            &["--port", "6919", "--daemon", "serve"],
            true,
        ),
        (tachi, None, &["--daemon"], false),
        (tachi, Some("00"), &["--daemon"], false),
        (
            tachi,
            Some("0"),
            &["--daemon", "recall-coverage", "--db", "missing.db"],
            false,
        ),
        (tachi, Some("0"), &["serve"], false),
    ] {
        let mut cmd = Command::new(bin);
        cmd.env_clear()
            .env("HOME", home.path())
            .env("TACHI_HOME", home.path())
            .current_dir(home.path())
            .env("MEMORY_DB_PATH", blocked.join("db"))
            .args(args);
        if let Some(value) = value {
            cmd.env("TACHI_DAEMON_SQLITE_MEMSTATUS", value);
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert_eq!(
            stderr.contains("SQLITE_CONFIG_MEMSTATUS=0"),
            enabled,
            "{args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("SQLITE_CONFIG_MEMSTATUS failed"),
            "{stderr}"
        );
    }
}
