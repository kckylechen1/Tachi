use clap::Subcommand;
use std::path::PathBuf;

/// Operator-only A2A administration.
#[derive(Subcommand, Debug, Clone)]
pub enum A2aAction {
    /// Run or inspect the separately authenticated remote admission gateway.
    Remote {
        #[command(subcommand)]
        action: RemoteA2aAction,
    },
    /// Inventory and retire legacy sticky rows into the A2A envelope model.
    StickyCutover {
        #[command(subcommand)]
        action: StickyCutoverAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemoteA2aAction {
    /// Export a short-lived public mTLS invitation for authenticated transfer.
    PairExport {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long, default_value_t = 300)]
        ttl_secs: u32,
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Enroll an operator-verified invitation without adding task grants.
    PairEnroll {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long, value_name = "PATH")]
        invite: PathBuf,
    },
    /// Pull one advisory signed WorkClaim snapshot from an enrolled gateway.
    Presence {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        /// Enrolled source gateway's agent identity.
        #[arg(long)]
        peer: String,
        /// Local canonical project with an explicit presence_import mapping.
        #[arg(long)]
        project: String,
    },
    /// Freeze an authorized origin job, then make at most three durable attempts.
    Submit {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long, value_name = "PATH")]
        request: PathBuf,
        /// Persist without network I/O; resume later by the returned submission id.
        #[arg(long)]
        prepare_only: bool,
    },
    /// Resume the same frozen submission within its original budget and window.
    Resume {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long)]
        submission: String,
    },
    /// Inspect local submission state or reconcile receipts with the destination.
    Status {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long)]
        submission: String,
        /// Fetch the enrolled destination's receipt over mTLS. For an unknown
        /// submission without a task ID, locate it first via bounded ListTasks.
        #[arg(long)]
        reconcile: bool,
    },
    /// Send an authenticated `CancelTask` request to the enrolled destination and reconcile.
    Cancel {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long)]
        submission: String,
    },
    /// Serve the mTLS task gateway in refusal_only (default), admit_only, or execute mode.
    Serve {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
    },
    /// Verify an enrolled destination before sending any application content.
    Probe {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long)]
        peer: String,
    },
    /// Append a revocation for an mTLS admission, retiring its peer key.
    Revoke {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
        #[arg(long)]
        admission: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum StickyCutoverAction {
    /// Print a read-only, editable cutover plan to stdout.
    Plan,
    /// Apply one frozen plan and durably publish its receipt.
    Apply {
        /// Frozen plan JSON previously emitted by `plan`.
        #[arg(long, value_name = "RECEIPT")]
        plan: PathBuf,
        /// Explicitly confirm the irreversible legacy-row retirement.
        #[arg(long, required = true)]
        confirm: bool,
    },
}
