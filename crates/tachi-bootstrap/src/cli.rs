use clap::{CommandFactory, Parser};
use std::path::PathBuf;

// ─── CLI Arguments ────────────────────────────────────────────────────────────

// clap 4.x: when `long_version` is set, `--version` emits the long form
// (semver + "+git-" + full SHA + build time). There is no separate
// short-form output on `--version`. Scripts extracting the bare semver
// must split on the `+` boundary.
//
// `concat!` + `env!` evaluate at compile time, so this is a `&'static str`
// as clap's attribute requires. The `GIT_SHA` / `BUILD_TIME` env values are
// injected by `build.rs`.
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "+git-",
    env!("GIT_SHA"),
    " (built ",
    env!("BUILD_TIME"),
    ")"
);

#[derive(Parser, Debug)]
#[command(
    name = "tachi",
    version,
    long_version = LONG_VERSION,
    about = "Tachi — memory + Hub MCP server"
)]
pub struct Cli {
    /// Start the resident HTTP MCP daemon (required for serve; stdio is retired)
    #[arg(long)]
    pub daemon: bool,

    /// Enable the owner-local ReiClaw inference socket (Unix daemons only).
    #[arg(long, requires = "daemon")]
    pub inference_broker: bool,

    /// Port for HTTP daemon (default: 6919)
    #[arg(long, default_value_t = 6919)]
    pub port: u16,

    /// Override global memory DB path (equivalent to MEMORY_DB_PATH)
    #[arg(long, value_name = "PATH")]
    pub global_db: Option<PathBuf>,

    /// Override project memory DB path
    #[arg(long, value_name = "PATH")]
    pub project_db: Option<PathBuf>,

    /// Disable project DB entirely (force single-DB mode)
    #[arg(long)]
    pub no_project_db: bool,

    /// Explicitly opt in to migrating an EXISTING older-schema DB forward in
    /// place (#1119). Default is refuse-and-report: opening a live DB stamped
    /// below this binary's schema version without this flag is a hard error
    /// naming both versions and how to opt in, instead of silently upgrading
    /// it (which would brick any other deployed daemon still on the old
    /// schema). Only the deploy ritual's launchd/brew invocation should pass
    /// this — `tachi_server::bootstrap::serve` turns it into a typed
    /// `memcore::MigrationAuthority::Allow` threaded down every DB-open call
    /// (NOT a process env var; the reverted first attempt used
    /// `TACHI_ALLOW_SCHEMA_MIGRATION`, which serve now defensively clears
    /// once at startup). A dev/test/agent-lane binary that never passes this
    /// flag carries `Deny` by construction and hits the refusal by default.
    #[arg(long)]
    pub allow_schema_migration: bool,

    /// Legacy restrictive selector; ordinary agents use the default entry
    #[arg(long, hide = true)]
    pub profile: Option<String>,

    /// Enable/disable background database GC (overrides MEMORY_GC_ENABLED)
    #[arg(long)]
    pub gc_enabled: Option<bool>,

    /// Delay before first background GC run in seconds (overrides MEMORY_GC_INITIAL_DELAY_SECS)
    #[arg(long)]
    pub gc_initial_delay_secs: Option<u64>,

    /// Interval between background GC runs in seconds (overrides MEMORY_GC_INTERVAL_SECS)
    #[arg(long)]
    pub gc_interval_secs: Option<u64>,

    /// CLI command (prints help when omitted unless `--daemon` is passed)
    #[command(subcommand)]
    pub command: Option<Commands>,
}

impl Cli {
    /// Returns true when this invocation starts the resident HTTP daemon
    /// (`tachi --daemon`, `tachi --daemon serve`, `tachi serve --daemon`,
    /// `tachi daemon start`, or `tachi daemon restart`).
    pub fn is_daemon_start(&self) -> bool {
        match self.command.as_ref() {
            None => self.daemon,
            Some(Commands::Serve { daemon, .. }) => self.daemon || *daemon,
            Some(Commands::Daemon {
                action: DaemonAction::Start { .. } | DaemonAction::Restart { .. },
            }) => true,
            _ => false,
        }
    }

    /// Returns the effective HTTP daemon port, preferring a subcommand `--port`
    /// override over the top-level `--port` flag.
    pub fn effective_daemon_port(&self) -> u16 {
        match self.command.as_ref() {
            Some(Commands::Serve { port: Some(p), .. })
            | Some(Commands::Daemon {
                action: DaemonAction::Start { port: Some(p) },
            })
            | Some(Commands::Daemon {
                action: DaemonAction::Restart { port: Some(p), .. },
            }) => *p,
            _ => self.port,
        }
    }

    /// Print top-level CLI help to stdout.
    pub fn print_help() -> std::io::Result<()> {
        Self::command().print_help()
    }
}

mod a2a_actions;
mod agent_acp_actions;
mod broker_actions;
mod commands;
mod maintenance_actions;
mod vault_actions;

pub use a2a_actions::{A2aAction, RemoteA2aAction, StickyCutoverAction};
pub use agent_acp_actions::AgentAcpAction;
pub use broker_actions::BrokerAction;
pub use commands::{Commands, HistoryArgs, RecallCoverageArgs};
pub use maintenance_actions::{
    BuildAction, CardAction, CardsAction, CleanAction, DaemonAction, DedupeAction, DeleteAction,
    DistillAction, EvalAction, FoundryAction, GcAction, HarnessAction, HarnessActivityArgs,
    HostAction, HubAction, InjectionSurfaceAction, LifecycleConsistencyAction, ManifestAction,
    McpAction, McpTaskAction, McpTaskArgs, PokeAction, QuarantineAction, RepairAction,
    RescueAction, WatcherAction, WikiAction, WorktreeAction, WorktreeOpenArgs,
    DEFAULT_ORPHAN_REAP_MAX_AGE_DAYS, DEFAULT_WORKTREE_SWEEP_MAX_AGE_DAYS,
};
pub use vault_actions::{
    ConnectionAction, EnvAction, VaultAction, VaultIntakeAction, VaultReconcileAction,
};

#[cfg(test)]
mod tests;
