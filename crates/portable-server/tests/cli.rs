use std::process::Command;

#[test]
fn help_and_version_exit_before_configuration_or_database_open() {
    for flag in ["--help", "-h", "--version", "-V"] {
        let result = Command::new(env!("CARGO_BIN_EXE_portable-server"))
            .env("PORTABLE_PORT", "invalid")
            .arg(flag)
            .output()
            .unwrap();
        assert!(result.status.success() && result.stderr.is_empty());
        let stdout = String::from_utf8(result.stdout).unwrap();
        if matches!(flag, "-h" | "--help") {
            assert!(stdout.starts_with("Usage: portable-server"));
            assert_eq!(
                stdout.contains("--backfill-scope"),
                cfg!(feature = "remote-retrieval")
            );
        } else {
            assert_eq!(
                stdout.trim(),
                format!(
                    "portable-server {}+git-{} (built {})",
                    env!("CARGO_PKG_VERSION"),
                    env!("GIT_SHA"),
                    env!("BUILD_TIME")
                )
            );
        }
    }
}

#[test]
fn unknown_argument_prints_one_feature_aware_error() {
    let result = Command::new(env!("CARGO_BIN_EXE_portable-server"))
        .arg("--unknown")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.starts_with("portable-server: unknown argument"));
    assert_eq!(error.lines().count(), 1);
    assert_eq!(
        error.contains("--reembed-mismatched"),
        cfg!(feature = "remote-retrieval")
    );
}
