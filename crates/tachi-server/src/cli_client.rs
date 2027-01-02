//! CLI client glue: forward CLI subcommand invocations to a running Tachi
//! daemon when one is detected, otherwise fall back to a transient in-process
//! `MemoryServer` so we use the same code path as the MCP tool handlers.

use std::path::PathBuf;

use memcore::MigrationAuthority;

use crate::MemoryServer;

mod detect;
#[cfg(test)]
use detect::daemon_is_older_than_current;
mod forward;
mod tool_map;
mod transport;

#[cfg(test)]
use detect::semver_triple;
pub(crate) use detect::{
    daemon_global_db_matches, daemon_matches_requested_dbs, daemon_version_matches, detect_daemon,
    detect_daemon_for_global_db, detect_daemon_worker_url_for_global_db, DaemonInfo,
};
#[cfg(test)]
pub(crate) use forward::maybe_forward_write;
pub(crate) use forward::{maybe_forward_server_read, maybe_forward_server_write};
pub(crate) use transport::{
    call_daemon_tool, call_daemon_tool_with_access, DaemonCallError, DaemonToolAccess,
};
#[cfg(test)]
pub(crate) use transport::{call_daemon_tool_raw, call_daemon_tool_raw_with_access};
#[cfg(test)]
pub(crate) use transport::{
    forward_daemon_task, DaemonTaskRequest, DaemonTaskResponse, ProxyIdentityForward,
    TaskForwardIdentity,
};

#[cfg(test)]
mod concurrency_receipt;

/// These clients use the initialize lifecycle, which ends at the 2025-11-25 revision.
pub(crate) fn legacy_client_config() -> rmcp::model::ClientConfig {
    rmcp::model::ClientConfig::default()
        .with_protocol_version(rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE)
}

/// True when this process is the long-lived HTTP daemon.
pub(crate) fn is_daemon_process() -> bool {
    std::env::var("TACHI_DAEMON")
        .map(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

/// Build a transient in-process `MemoryServer` for one-shot CLI use.
/// Uses the same constructor as the daemon, so capture gate, enrichment,
/// auto-link, etc. all run identically.
#[cfg(test)]
pub(crate) fn build_in_process_server(
    global_db: &PathBuf,
    project_db: Option<&PathBuf>,
) -> Result<MemoryServer, Box<dyn std::error::Error>> {
    build_in_process_server_with_migration_authority(
        global_db,
        project_db,
        MigrationAuthority::Deny,
    )
}

/// Build a transient CLI server with an explicitly approved migration capability.
/// The caller owns the capability decision; ordinary CLI fallbacks stay deny.
pub(crate) fn build_in_process_server_with_migration_authority(
    global_db: &PathBuf,
    project_db: Option<&PathBuf>,
    schema_migration: MigrationAuthority,
) -> Result<MemoryServer, Box<dyn std::error::Error>> {
    let server = MemoryServer::new_with_migration_authority(
        global_db.clone(),
        project_db.cloned(),
        schema_migration,
    )?;
    crate::provider_config::bootstrap_provider_runtime(&server);
    // This process is the caller: no MCP session stands between it and the
    // process-wide project DB, which is therefore its own write target.
    server.set_in_process_caller();
    // #1251: in the CLI in-process dispatch path there is no daemon hop and no
    // HTTP header — this process IS the real caller, so its own
    // ENV_DISPATCH_DEPTH is the authoritative recursion depth (NOT the
    // daemon-env theater the header rail exists to avoid). Stamping it here
    // makes the recursion gate in `handle_tachi_dispatch` structural on this
    // path too: a dispatched worker that shells a raw `tachi task` CLI (daemon
    // unreachable → in-process fallback) still cannot bypass the gate by
    // escaping the header rail. Absent env var → left None ≡ leader depth 0.
    if let Ok(depth) = std::env::var(crate::session_identity::ENV_DISPATCH_DEPTH) {
        let depth = depth.trim();
        if !depth.is_empty() {
            server.set_session_dispatch_depth(Some(depth.to_string()));
        }
    }
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn daemon(global: Option<&Path>, project: Option<&Path>) -> DaemonInfo {
        DaemonInfo {
            url: "http://127.0.0.1:6919/mcp".to_string(),
            global_db: global.map(|path| path.display().to_string()),
            project_db: project.map(|path| path.display().to_string()),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            pid: Some(std::process::id() as i64),
            internal_proxy_token: None,
        }
    }

    #[test]
    fn daemon_scope_matches_same_global_and_project() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let project = Path::new("/tmp/tachi/project/memory.db");
        let info = daemon(Some(global), Some(project));

        assert!(daemon_matches_requested_dbs(&info, global, Some(project)));
    }

    #[test]
    fn daemon_scope_rejects_different_project_db() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let daemon_project = Path::new("/tmp/tachi/sigil/memory.db");
        let requested_project = Path::new("/tmp/tachi/quant/memory.db");
        let info = daemon(Some(global), Some(daemon_project));

        assert!(!daemon_matches_requested_dbs(
            &info,
            global,
            Some(requested_project)
        ));
    }

    #[test]
    fn daemon_scope_rejects_project_daemon_for_no_project_request() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let project = Path::new("/tmp/tachi/sigil/memory.db");
        let info = daemon(Some(global), Some(project));

        assert!(!daemon_matches_requested_dbs(&info, global, None));
    }

    #[test]
    fn daemon_scope_accepts_global_only_when_both_have_no_project() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let info = daemon(Some(global), None);

        assert!(daemon_matches_requested_dbs(&info, global, None));
    }

    #[test]
    fn daemon_scope_rejects_missing_daemon_project_for_project_request() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let requested_project = Path::new("/tmp/tachi/quant/memory.db");
        let info = daemon(Some(global), None);

        assert!(!daemon_matches_requested_dbs(
            &info,
            global,
            Some(requested_project)
        ));
    }

    #[test]
    fn daemon_call_error_fallback_is_only_safe_before_dispatch() {
        assert!(
            DaemonCallError::BeforeDispatch("handshake failed".to_string())
                .allows_in_process_fallback()
        );
        assert!(!DaemonCallError::AfterDispatch("timeout".to_string()).allows_in_process_fallback());
    }

    #[tokio::test]
    async fn daemon_forward_non_object_args_fall_back_in_process() {
        let global = Path::new("/tmp/tachi/global/memory.db");
        let result = maybe_forward_write(global, None, "remember", &vec!["not", "an", "object"])
            .await
            .expect("non-object args should not fail the write path");

        assert!(result.is_none());
    }

    fn daemon_versioned(version: Option<&str>) -> DaemonInfo {
        DaemonInfo {
            url: "http://127.0.0.1:6919/mcp".to_string(),
            global_db: None,
            project_db: None,
            version: version.map(str::to_string),
            pid: Some(1234),
            internal_proxy_token: None,
        }
    }

    #[test]
    fn semver_triple_parses_core_and_ignores_suffix() {
        assert_eq!(semver_triple("1.5.6"), Some((1, 5, 6)));
        assert_eq!(semver_triple("1.5.6-rc.1"), Some((1, 5, 6)));
        assert_eq!(semver_triple("1.5.6+build.9"), Some((1, 5, 6)));
        assert_eq!(semver_triple("1.5"), None); // incomplete -> unknown
        assert_eq!(semver_triple("garbage"), None);
    }

    #[test]
    fn daemon_is_older_only_when_strictly_behind_current() {
        let current = env!("CARGO_PKG_VERSION");
        // The running daemon reporting our exact version is NOT older.
        assert!(!daemon_is_older_than_current(&daemon_versioned(Some(
            current
        ))));
        // A clearly ancient version IS older.
        assert!(daemon_is_older_than_current(&daemon_versioned(Some(
            "0.0.1"
        ))));
        // A clearly future version is NOT older (never replace ahead-of-us).
        assert!(!daemon_is_older_than_current(&daemon_versioned(Some(
            "999.0.0"
        ))));
        // Unknown / unparseable / missing -> never treated as older (safe).
        assert!(!daemon_is_older_than_current(&daemon_versioned(Some(
            "weird"
        ))));
        assert!(!daemon_is_older_than_current(&daemon_versioned(None)));
    }
}
