use clap::{Args, Subcommand, ValueEnum};
use std::path::PathBuf;

pub const DEFAULT_WORKTREE_SWEEP_MAX_AGE_DAYS: u64 = 7;

/// Staleness gate for the orphan build-artifact reaper (#894 S2b). Same 7 days
/// as the worktree sweep: a build target nothing has touched in a week is not
/// part of a live build.
pub const DEFAULT_ORPHAN_REAP_MAX_AGE_DAYS: u64 = 7;

/// Canonical operator-only garbage-collection workflow.
///
/// Planning is read-only. Applying is irreversible and accepts only a saved
/// plan whose exact database identity and candidate set still match.
#[derive(Subcommand, Debug, Clone)]
pub enum GcAction {
    /// Inspect exact IDs and protecting references. A report cannot be applied.
    Candidates {
        /// Exact physical database selected through the manifest.
        #[arg(long, value_name = "PATH")]
        db: PathBuf,
        /// Literal path prefix for discovery, never a deletion filter.
        #[arg(long, default_value = "/")]
        prefix: String,
        /// New body-free report artifact. Existing files are never overwritten.
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    /// Inspect one manifest-authorized Tachi database and write a body-free plan.
    Plan {
        /// Exact physical database selected through the manifest.
        #[arg(long, value_name = "PATH")]
        db: PathBuf,
        /// New plan artifact path. Existing files are never overwritten.
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    /// Irreversibly apply one previously saved plan.
    Apply {
        /// Saved plan artifact to validate and apply.
        #[arg(long, value_name = "PATH")]
        plan: PathBuf,
        /// Acknowledge that garbage collection is irreversible.
        #[arg(long)]
        yes: bool,
    },
}

/// Canonical operator-only exact-memory deletion workflow.
///
/// There is deliberately no query, path, category, bulk, or restore form.
#[derive(Subcommand, Debug, Clone)]
pub enum DeleteAction {
    /// Inspect one exact memory id in one manifest-authorized Tachi database.
    Plan {
        /// Exact physical database selected through the manifest.
        #[arg(long, value_name = "PATH")]
        db: PathBuf,
        /// Exact memory id. Missing ids produce an honest no-op plan.
        #[arg(long)]
        id: String,
        /// New plan artifact path. Existing files are never overwritten.
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
    },
    /// Irreversibly apply one previously saved exact-id plan.
    Apply {
        /// Saved plan artifact to validate and apply.
        #[arg(long, value_name = "PATH")]
        plan: PathBuf,
        /// Acknowledge that deletion is irreversible.
        #[arg(long)]
        yes: bool,
    },
}

/// Machine-local execution profile. This is separate from agent dispatch
/// profiles: it controls the highest side-effect level allowed on this host.
#[derive(Subcommand, Debug, Clone)]
pub enum HostAction {
    /// Show the active host profile and its maximum execution level.
    Show {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Persist a host profile in TACHI_HOME/config.env for future processes.
    Set {
        /// One of: development, home_data, release.
        profile: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

/// The build broker (#894 S2c): this machine runs exactly ONE cargo at a time,
/// in one fixed executor-seat checkout, and never against a target dir whose
/// generation has diverged from the source being built.
#[derive(Subcommand, Debug, Clone)]
pub enum BuildAction {
    /// Submit an immutable build ticket for the serialized executor seat.
    Submit {
        /// Repository root (the repo identity the ticket is scoped to).
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Commit to build. A ref (branch/tag/HEAD) is resolved to its object id
        /// here; the ticket itself only ever carries the object id.
        #[arg(long, value_name = "REF", default_value = "HEAD")]
        head: String,
        /// Base the source claims to branch from (default: same as --head).
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// The exec_env lease this build's result is attributed to.
        #[arg(long, value_name = "ID")]
        env_id: Option<String>,
        /// The dispatch this build belongs to.
        #[arg(long, value_name = "ID")]
        dispatch_id: Option<String>,
        /// Explicit ticket id (default: a fresh uuid). Tickets are immutable —
        /// reusing an id with a different payload is refused.
        #[arg(long, value_name = "ID")]
        ticket_id: Option<String>,
        /// The command to run in the seat, e.g. `-- cargo test -p memcore`.
        /// Defaults to `cargo build --workspace`.
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Drain the ticket queue through the single executor seat (FIFO, strictly
    /// serialized, and only tickets for THIS repo). Exits immediately if
    /// another build holds the slot.
    Run {
        /// Repository root (used to resolve the seat, filter the queue, and
        /// answer lineage questions).
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Run at most this many tickets (default: drain the queue).
        #[arg(long, value_name = "N")]
        max: Option<usize>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the executor slot holder, this repo's pending queue, its dead
    /// letters, and each target dir's generation.
    Status {
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued ticket: it leaves the queue for good (terminal state) and
    /// the executor never picks it up. Refused for a ticket that already has a
    /// receipt, or one whose build is currently holding the executor slot (that
    /// is `build abandon`'s job, and only once its process is actually dead).
    Cancel {
        /// The ticket to cancel.
        #[arg(long, value_name = "ID")]
        ticket_id: String,
        /// Why (recorded on the terminal record).
        #[arg(long, value_name = "REASON", default_value = "cancelled by operator")]
        reason: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Crash recovery: the slot is held by a build that is no longer running.
    /// Quarantines that build's target dir FIRST, then frees the slot. Never
    /// run this while the holder's cargo is actually alive.
    Abandon {
        /// Why the slot is being forced open (recorded on the quarantine).
        #[arg(long, value_name = "REASON")]
        reason: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Flags for `tachi worktree open`.
///
/// A struct rather than inline variant fields because this one variant carries
/// ~260 bytes of options while its siblings carry ~30: as inline fields it made
/// every `WorktreeAction` value (including a bare `List { json }`) pay for the
/// biggest one, which is `clippy::large_enum_variant`. The variant holds it
/// boxed, so the enum is pointer-sized again.
#[derive(Args, Debug, Clone)]
pub struct WorktreeOpenArgs {
    /// Primary repository root (main worktree).
    #[arg(long, value_name = "PATH")]
    pub repo: PathBuf,
    /// Explicit worktree path. Defaults to $TACHI_WORKTREES_ROOT/<repo-slug>/...
    #[arg(long, value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Branch to create (or attach if it already exists and is free).
    #[arg(long)]
    pub branch: Option<String>,
    /// Base ref/SHA for the new branch (default: HEAD of --repo).
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// Task / issue / flow id used in generated names.
    #[arg(long)]
    pub task: Option<String>,
    /// Role label (executor, reviewer, ...).
    #[arg(long)]
    pub role: Option<String>,
    /// Optional dispatch id stored on the registry record.
    #[arg(long, value_name = "ID")]
    pub dispatch_id: Option<String>,
    /// Directory leaf name under the managed root.
    #[arg(long)]
    pub name: Option<String>,
    /// Provisioning class (#894 S2c): edit-only (default; no build target
    /// dir — builds go through the build broker) | build-ticketed (submits
    /// tickets to the machine-unique serialized executor seat; still gets no
    /// target dir of its own) | build-private (rare: a private target dir;
    /// requires --approve-private-target).
    #[arg(long, value_name = "CLASS", default_value = "edit-only")]
    pub env_class: String,
    /// Approval token for --env-class build-private (who approved the disk
    /// reservation). Refused without it.
    #[arg(long, value_name = "APPROVER")]
    pub approve_private_target: Option<String>,
    /// Disk to reserve, in bytes, for a build-private target dir.
    #[arg(long, value_name = "BYTES")]
    pub reserve_bytes: Option<i64>,
    /// Plan only; do not create the worktree.
    #[arg(long)]
    pub dry_run: bool,
    /// Emit machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

/// Managed worktree lifecycle (#484 disk governor open/close).
#[derive(Subcommand, Debug, Clone)]
pub enum WorktreeAction {
    /// Open a linked git worktree under the managed cache root (not Desktop/repo).
    Open(Box<WorktreeOpenArgs>),
    /// Close (remove) a Tachi-managed worktree after safety checks.
    Close {
        /// Worktree path to remove.
        path: PathBuf,
        /// Actually remove. Without this flag, only prints the plan.
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List registered managed worktrees.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CleanAction {
    /// Clean Cargo target artifacts while preserving top-level release binaries.
    Target {
        /// Repository root or target directory. If omitted, check CARGO_TARGET_DIR,
        /// the current checkout and then Tachi's shared target.
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
        /// Delete local intermediates. Configured and shared targets are report-only.
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a Tachi-managed git worktree after safety checks.
    #[command(alias = "wt-remove")]
    Worktree {
        /// Worktree path to remove.
        path: PathBuf,
        /// Actually remove the worktree. Without this flag, only prints the plan.
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sweep stale Tachi-managed worktrees under temp roots.
    Sweep {
        /// Root to scan. Repeatable; defaults to TMPDIR, /private/tmp, and temp_dir.
        #[arg(long, value_name = "PATH")]
        root: Vec<PathBuf>,
        /// Minimum age in days before a marked worktree is considered stale.
        #[arg(long, default_value_t = DEFAULT_WORKTREE_SWEEP_MAX_AGE_DAYS)]
        max_age_days: u64,
        /// Remove candidates with git worktree remove --force.
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Report orphaned build artifacts (cargo targets and cargo homes) and their reclaimable bytes.
    Orphans {
        /// Scan inside an existing parent directory. Repeat --root to select multiple parents.
        ///
        /// Explicit roots replace all defaults (existing directories among TACHI_HOME or ~/.tachi,
        /// ~/.cache/tachi, TACHI_BUILD_SEAT_ROOT and ~/.cache/sigil-targets). Pass --root
        /// /private/tmp (or --root "$TMPDIR") to inspect shared temporary volumes. Success covers
        /// only the selected scope; missing roots or unreadable entries cause a nonzero exit.
        ///
        /// Each scan checks levels 1–3 below its root. It stops at directories whose names end
        /// in -target or _target (excluding bare target) or contain cargo-home or cargo_home,
        /// ignoring ASCII case. Protected build caches and matches containing them stay excluded.
        #[arg(long, value_name = "PATH")]
        root: Vec<PathBuf>,
        /// Minimum age in days before an artifact is considered orphaned.
        #[arg(long, default_value_t = DEFAULT_ORPHAN_REAP_MAX_AGE_DAYS)]
        max_age_days: u64,
        /// Request deletion. Refused pending ext4 certification of the handle-pinned reaper (#1379).
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Clean Tachi self-maintenance artifacts under TACHI_HOME or ~/.tachi.
    #[command(name = "tachi")]
    Tachi {
        /// Tachi home. Defaults to TACHI_HOME or ~/.tachi.
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Also list retained backups, poke runs and stale project entries (report only).
        #[arg(long, conflicts_with = "force")]
        inventory: bool,
        /// Delete planned artifacts. Without this flag, only prints the plan.
        #[arg(long, conflicts_with = "dry_run")]
        force: bool,
        /// Preview only (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum EvalAction {
    /// Run the local /eval recall corpus and publish aggregate-only health.
    Recall {
        /// Optional JSON cases file. Defaults to labeled rows under /eval in the target DB.
        #[arg(long, value_name = "PATH")]
        cases: Option<PathBuf>,
        /// Maximum search results per case.
        #[arg(long, default_value_t = 10)]
        top_k: usize,
        /// Minimum current recall@k required for a passing run.
        #[arg(long, default_value_t = 1.0)]
        min_recall: f64,
        /// Minimum current MRR required for a passing run.
        #[arg(long, default_value_t = 0.0)]
        min_mrr: f64,
        /// Include adaptive rerank in the replay.
        #[arg(long)]
        enable_rerank: bool,
        /// Gate only source-reviewed cases; empty selections or invalid skipped rows are incomplete.
        #[arg(long)]
        reviewed_only: bool,
        /// Write a private, create-only run receipt with case results and input identities.
        #[arg(long, value_name = "PATH")]
        report: Option<PathBuf>,
        /// Compare against a prior receipt; incompatible inputs or rank regressions fail.
        #[arg(long, value_name = "PATH", requires = "report")]
        compare: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DedupeAction {
    /// Plan exact same-path byte-identical duplicates without writing the DB.
    Exact {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        output: std::path::PathBuf,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        path_prefix: Option<String>,
    },
    /// Apply a saved exact-dedupe plan atomically. Writes a durable receipt
    /// (audit + restore input) to `--receipt-out` before reporting success.
    Apply {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        plan: std::path::PathBuf,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_name = "FILE")]
        receipt_out: std::path::PathBuf,
    },
    /// Restore every loser archived by one exact-dedupe apply receipt.
    Restore {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        receipt: std::path::PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum LifecycleConsistencyAction {
    /// Plan safe lifecycle-state normalization and report ambiguous rows.
    Plan {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        output: std::path::PathBuf,
        /// Emit the complete machine-readable plan on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Apply a saved lifecycle-consistency plan atomically.
    Apply {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        plan: std::path::PathBuf,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_name = "FILE")]
        receipt_out: std::path::PathBuf,
    },
    /// Restore every lifecycle mutation recorded by one apply receipt.
    Restore {
        #[arg(long, value_name = "LABEL")]
        db: String,
        #[arg(long)]
        receipt: std::path::PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RepairAction {
    /// Plan or apply deterministic duplicate repair.
    Dedupe {
        #[command(subcommand)]
        action: DedupeAction,
    },
    /// Plan, apply, or restore lifecycle-state consistency repair.
    Lifecycle {
        #[command(subcommand)]
        action: LifecycleConsistencyAction,
    },
    /// Quarantine resolution helpers (PR-3 v4 migration aftermath).
    Quarantine {
        #[command(subcommand)]
        action: QuarantineAction,
    },
    /// VACUUM INTO a temp file then atomically swap. Requires daemon stopped.
    Vacuum {
        /// Manifest label or absolute DB path. Required.
        #[arg(long, value_name = "LABEL")]
        db: String,
        /// Apply (default: dry-run reports planned action only).
        #[arg(long)]
        apply: bool,
    },
    /// Convenience wrapper for R1 (FTS rebuild) on one DB.
    Fts {
        /// Manifest label or absolute DB path. Required.
        #[arg(long, value_name = "LABEL")]
        db: String,
        /// Apply (default: dry-run reports drift only).
        #[arg(long)]
        apply: bool,
    },
    /// Re-emit the most recent dry-run as JSON. Convenience.
    Report {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum QuarantineAction {
    /// List all rows under /_quarantine/cross-db/* across the manifest.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Restore one quarantined row to its original_path within the same DB.
    Restore {
        /// Memory ID to restore.
        #[arg(long)]
        id: String,
        /// Apply (default: dry-run).
        #[arg(long)]
        apply: bool,
    },
    /// Bulk cross-DB move: take all quarantined rows whose
    /// metadata.quarantine.expected_db matches `--to-db` and physically
    /// move them (INSERT into destination DB → verify → DELETE from source).
    RestoreAll {
        /// Destination DB (manifest label or absolute path).
        #[arg(long)]
        to_db: String,
        /// Apply (default: dry-run).
        #[arg(long)]
        apply: bool,
    },
    /// Delete quarantined rows older than N days.
    Purge {
        #[arg(long)]
        older_than: u64,
        /// Apply (default: dry-run).
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DaemonAction {
    /// Show the running daemon's PID, port, started_at, and lock state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Send SIGTERM to the running daemon (no-op if no daemon is alive).
    Kill {
        /// Clear a stale PID record after acquiring its daemon lock.
        /// The stable lock path is retained; a live lock owner is never bypassed.
        #[arg(long)]
        force: bool,
    },
    /// Sweep stale tachi processes machine-wide: orphaned stdio servers (the
    /// launching host died) and daemons whose backing global DB no longer
    /// exists, plus stale daemon discovery receipts. Previews by default; pass
    /// --apply to SIGTERM eligible processes and remove receipts only while
    /// holding their matching daemon locks. Stable lock paths, self, and healthy
    /// live processes are never removed.
    Reap {
        /// Actually terminate eligible processes and remove stale receipts.
        /// Without this it is a dry-run preview.
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum WatcherAction {
    /// Report known passive transcript sources without writing memory.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Capture a concise checkpoint from the latest Claude JSONL transcript.
    CaptureLatest {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum FoundryAction {
    /// Plan a fail-closed archive sweep of expired auto-capture rows.
    CaptureArchivePlan {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "RFC3339")]
        as_of: Option<String>,
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Apply a previously emitted capture archive plan.
    CaptureArchiveApply {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        plan: PathBuf,
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Restore rows archived by one capture archive receipt.
    CaptureArchiveRestore {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        receipt: PathBuf,
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Per-DB runtime config: get current values for one DB.
    ConfigGet {
        /// Absolute path to the target DB. Defaults to the global DB.
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
    },
    /// Per-DB runtime config: set one or more values for one DB.
    /// Unset flags leave the existing value untouched.
    ConfigSet {
        /// Absolute path to the target DB. Defaults to the global DB.
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Foundry execution master switch for this DB.
        #[arg(long)]
        enabled: Option<bool>,
        /// Throttle: maximum jobs the in-process worker may run per minute.
        #[arg(long)]
        max_jobs_per_minute: Option<u32>,
        /// Concurrency cap for `distill` lane jobs in this DB.
        #[arg(long)]
        distill_concurrency: Option<u32>,
        /// Concurrency cap for `enrichment` lane jobs in this DB.
        #[arg(long)]
        enrichment_concurrency: Option<u32>,
        /// Optional LLM provider override (e.g. "openai", "anthropic").
        /// Pass an empty string to clear.
        #[arg(long)]
        llm_provider_override: Option<String>,
    },
    /// Per-DB runtime config: list values for every manifest DB.
    ConfigList {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DistillAction {
    /// Run one daily batch distill pass against the project DB.
    Run {
        /// Project DB path (defaults to `--project-db` when set).
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// #1043 D3 escape hatch: skip the pre-selection consolidate pass
        /// (byte-identical duplicate collapse) and select candidates
        /// straight from the raw, undeduplicated pool — pre-#1043 behavior.
        #[arg(long)]
        no_consolidate: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RescueAction {
    /// Split the legacy antigravity memory.db into per-project Tachi DBs.
    Antigravity {
        /// Source DB path (defaults to ~/.gemini/antigravity/memory.db)
        #[arg(long, value_name = "PATH")]
        source: Option<PathBuf>,
        /// Root directory containing per-project Tachi DBs (defaults to ~/.tachi/projects)
        #[arg(long, value_name = "PATH")]
        targets_root: Option<PathBuf>,
        /// Actually perform the rescue (default: dry-run plan only).
        #[arg(long)]
        apply: bool,
        /// Emit machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ManifestAction {
    /// Show the current manifest (human or --json)
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Create a new manifest by running a doctor scan (idempotent)
    Init,
    /// Re-run doctor scan and update the manifest in place
    Refresh,
    /// Resolve a path or scope hint against the manifest (diagnostic)
    Resolve {
        /// Path or scope hint (e.g. "global", "project:hyperion", "/abs/path/memory.db")
        target: String,
    },
    /// Plan or apply a sweep of unowned placeholder/backup DB files (dry-run by default)
    Sweep {
        /// Actually move files to quarantine (default: dry-run)
        #[arg(long)]
        apply: bool,
        /// Output JSON instead of human text
        #[arg(long)]
        json: bool,
    },
    /// Garbage-collect the manifest in place: drop missing files, drop test
    /// fixtures, dedup symlink aliases by canonical path, fix mis-classified
    /// `schema_kind`. Writes `~/.tachi/manifest.json.bak` before mutating.
    Gc {
        /// Output JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Audit centralized `~/.tachi/projects/*/memory.db` and print a relocation
    /// plan. DRY-RUN by default: classifies each project DB as
    /// {symlink-alias, symlink-broken, real-file-with-owning-repo,
    /// real-file-home-resident, uuid-smoke-test-garbage} and proposes actions
    /// WITHOUT moving or deleting anything. `--apply` is reserved for a future
    /// guarded mutation pass and currently refuses to act.
    AuditProjects {
        /// Output JSON instead of human text.
        #[arg(long)]
        json: bool,
        /// Reserved: actually perform relocations/GC. Currently refuses; the
        /// audit is plan-only by design. (Takes a backup and refuses on
        /// ambiguity once implemented.)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum WikiAction {
    /// Export wiki entries to Markdown files.
    Export {
        /// Export format. Currently only "obsidian" is supported.
        #[arg(long, default_value = "obsidian")]
        format: String,
        /// Output directory.
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        /// Optional named project DB.
        #[arg(long, default_value = "wiki")]
        project: String,
    },
    /// Audit the project, shared Wiki, and legacy global Wiki corpus.
    ///
    /// This is a read-only JSON preview unless `--apply` is supplied together
    /// with the exact confirmation token and an existing backup directory.
    Corpus {
        /// Apply the precomputed, backup-gated migration plan.
        #[arg(long)]
        apply: bool,
        /// Exact confirmation token required for apply.
        #[arg(long, value_name = "TOKEN")]
        confirm: Option<String>,
        /// Existing directory in which deterministic SQLite backups are stored.
        #[arg(long, value_name = "DIR")]
        backup_dir: Option<PathBuf>,
        /// Optional JSON preview plan to apply; source revisions are checked.
        #[arg(long, value_name = "PATH")]
        plan: Option<PathBuf>,
    },
    /// Operator review of a pending Wiki entry: read-only preview, then an
    /// explicit apply that records the advisory approval receipt.
    ///
    /// Preview creates nothing and mutates nothing. Apply requires the
    /// entry revision and review digest the preview reported, a nonempty
    /// approver, and a source manifest whose rows cover exactly the entry's
    /// references. URL/GitHub references map to operator-attested local
    /// snapshot files verified by sha256 — this command never fetches
    /// upstream content.
    Review {
        /// Memory entry id to review.
        #[arg(long)]
        id: String,
        /// Named project whose Wiki store holds the entry.
        #[arg(long, default_value = "wiki")]
        project: String,
        /// Source manifest JSON: `{"sources":[{"ref":...,"snapshot":...,"sha256":...}]}`,
        /// one row per entry reference, exact coverage, no duplicates.
        #[arg(long, value_name = "PATH")]
        source_manifest: PathBuf,
        /// Repository root that owns repo-relative references (`docs/...`,
        /// `skill/...`). Required only when the entry carries such refs:
        /// they must resolve to the actual file under this root (no `..`
        /// escapes, no unrelated snapshot substitution). Absolute-path
        /// refs and URL/GitHub refs do not use this flag.
        #[arg(long, value_name = "PATH")]
        source_root: Option<PathBuf>,
        /// Perform the approved write. Without this flag the command is a
        /// read-only preview. Requires --approver, --expected-revision, and
        /// --review-digest.
        #[arg(
            long,
            requires = "approver",
            requires = "expected_revision",
            requires = "review_digest"
        )]
        apply: bool,
        /// Approver identity recorded on the review receipt (apply only).
        #[arg(long, value_name = "NAME", requires = "apply")]
        approver: Option<String>,
        /// Entry revision the approval was previewed against (apply only).
        #[arg(long, requires = "apply")]
        expected_revision: Option<i64>,
        /// Review digest from the preview receipt (apply only).
        #[arg(long, value_name = "DIGEST", requires = "apply")]
        review_digest: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum HarnessAction {
    /// Inventory local agent configuration as JSON (offline, Python 3.11+)
    Snapshot {
        /// Scan this home directory instead of the current user's home
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Create a new snapshot file instead of writing to stdout
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Compare a snapshot with this machine or a second snapshot (offline, Python 3.11+)
    Compare {
        /// Baseline snapshot file
        baseline: PathBuf,
        /// Second snapshot file. Omit to scan the local machine
        peer: Option<PathBuf>,
        /// Scan this home directory for the local comparison
        #[arg(long, value_name = "PATH", conflicts_with = "peer")]
        home: Option<PathBuf>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Fail on shared differences or incomplete coverage (ignore local preferences and link pins)
        #[arg(long)]
        check: bool,
    },
    /// Read-only inventory of host AgentMD / workflow files managed by Tachi
    Status {
        /// Limit the scan to one or more hosts. Repeat or comma-separate values.
        #[arg(long = "host", value_delimiter = ',')]
        hosts: Vec<String>,
        /// Override home directory for testing or dry-run inventory
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Optional repository-owned instruction-surface manifest to scan.
        #[arg(long, value_name = "PATH")]
        manifest: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
    },
    /// Read-only dry-run preflight of a layered instruction bundle against host targets
    Plan {
        /// Bundle directory containing `bundle.json` (defaults to `<home>/.tachi/instructions`)
        #[arg(long, value_name = "PATH")]
        source_dir: Option<PathBuf>,
        /// Optional host-local markdown overlay (defaults to `<home>/.tachi/machine.local.md` if present)
        #[arg(long, value_name = "PATH")]
        machine_local: Option<PathBuf>,
        /// Limit to one or more hosts (`constitution`, `codex`, `claude`, `gemini`, `antigravity`, `cursor`)
        #[arg(long = "host", value_delimiter = ',')]
        hosts: Vec<String>,
        /// Override target home directory
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
    },
    /// Render and atomically project a layered instruction bundle onto host targets
    Sync {
        /// Bundle directory containing `bundle.json` (defaults to `<home>/.tachi/instructions`)
        #[arg(long, value_name = "PATH")]
        source_dir: Option<PathBuf>,
        /// Optional host-local markdown overlay (defaults to `<home>/.tachi/machine.local.md` if present)
        #[arg(long, value_name = "PATH")]
        machine_local: Option<PathBuf>,
        /// Limit to one or more hosts (`constitution`, `codex`, `claude`, `gemini`, `antigravity`, `cursor`)
        #[arg(long = "host", value_delimiter = ',')]
        hosts: Vec<String>,
        /// Override target home directory
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Back up and adopt unmanaged files, symlinks, or locally edited targets
        #[arg(long)]
        adopt: bool,
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
    },
    /// Read-only cross-workspace external harness activity view (opt-in per harness, metadata only).
    Activity(HarnessActivityArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct HarnessActivityArgs {
    /// Override target home directory (defaults to the current user's home directory).
    #[arg(long, value_name = "PATH")]
    pub home: Option<PathBuf>,
    /// Override Tachi home directory containing `harness_activity.json`.
    #[arg(long, value_name = "PATH")]
    pub tachi_home: Option<PathBuf>,
    /// Limit results to one or more harnesses (`codex`, `claude`, `dsh`, `zcode`).
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["enable", "disable", "enroll_client", "revoke_client"])]
    pub harness: Vec<String>,
    /// Maximum sessions to return (default 20, range 1..=100).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100), conflicts_with_all = ["enable", "disable", "enroll_client", "revoke_client"])]
    pub limit: Option<u8>,
    /// Recency window in seconds for `active_recently` vs `no_recent_activity` (default 300, range 30..=3600).
    #[arg(long, value_parser = clap::value_parser!(u64).range(30..=3600), conflicts_with_all = ["enable", "disable", "enroll_client", "revoke_client"])]
    pub active_window_secs: Option<u64>,
    /// Emit machine-readable JSON (default output format).
    #[arg(long, conflicts_with = "human")]
    pub json: bool,
    /// Emit a compact human-readable table instead of JSON.
    #[arg(long, conflicts_with_all = ["json", "enable", "disable", "enroll_client", "revoke_client"])]
    pub human: bool,
    /// Enable one or more harnesses in owner-local consent config (`codex`, `claude`, `dsh`, `zcode`).
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["enroll_client"])]
    pub enable: Vec<String>,
    /// Disable one or more harnesses in owner-local consent config (`codex`, `claude`, `dsh`, `zcode`).
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["enroll_client"])]
    pub disable: Vec<String>,
    /// Enroll a local client ID and print a one-time bearer token (SHA-256 digest stored locally).
    #[arg(long, value_name = "CLIENT_ID", conflicts_with_all = ["enable", "disable", "revoke_client"])]
    pub enroll_client: Option<String>,
    /// Revoke an enrolled local client ID token.
    #[arg(long, value_name = "CLIENT_ID", conflicts_with_all = ["enroll_client"])]
    pub revoke_client: Option<String>,
}

/// Cross-harness injection-surface doctor (#1307): report-only inventory of
/// MCP / plugin / credential / environment / density planes. Never writes,
/// never chmods, never uninstalls, never prints credential values.
#[derive(Subcommand, Debug, Clone)]
pub enum InjectionSurfaceAction {
    /// Report-only doctor over a local fleet registry of harness injection planes
    Doctor {
        /// Path to the fleet registry JSON (local to this doctor; not #871)
        #[arg(long, value_name = "PATH")]
        registry: PathBuf,
        /// Optional root for resolving relative plane paths in fixtures
        #[arg(long, value_name = "PATH")]
        home: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CardAction {
    /// List static operator profile/admission diagnostics; reads no database.
    List {
        /// Emit machine-readable JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Show one static operator profile/admission diagnostic; reads no database.
    Show {
        /// Static dispatch profile id, e.g. codex_55_review.
        id: String,
        /// Emit machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

/// `tachi cards` (plural) — dispatch-ledger LANE card ingest (tachi#1202
/// Phase-1 / tachi#992). Deliberately a separate enum from `CardAction`
/// above: singular `tachi card` reports local operator-only static
/// profile/admission diagnostics without DB access; plural `tachi cards`
/// mirrors `~/.agents/dispatch-ledger/cards/*.md` into GLOBAL-db
/// `/cards/<seat>` rows.
#[derive(Subcommand, Debug, Clone)]
pub enum CardsAction {
    /// Produce a deterministic, card-write-free draft artifact from JSON.
    Draft {
        #[arg(long, value_name = "FILE")]
        input: PathBuf,
    },
    /// Produce an independent review receipt from JSON.
    Review {
        #[arg(long, value_name = "FILE")]
        input: PathBuf,
    },
    /// Bind accepted draft/review JSON to the current canonical card revision.
    Approve {
        #[arg(long, value_name = "FILE")]
        input: PathBuf,
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
    },
    /// Apply approved bytes using a fresh evidence-state JSON bundle.
    Apply {
        #[arg(long, value_name = "FILE")]
        approval: PathBuf,
        #[arg(long, value_name = "FILE")]
        evidence: PathBuf,
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
    },
    /// Read every `*.md` lane card under `--dir` (default:
    /// `~/.agents/dispatch-ledger/cards`) and create/update/no-op/archive its
    /// `/cards/<seat>` mirror row accordingly. Writes go through the same
    /// daemon-forward-else-in-process channel as `tachi remember`. Never
    /// deletes: a mirror row whose source file disappeared is archived, not
    /// removed.
    Sync {
        /// Override the source directory of `*.md` lane cards.
        #[arg(long, value_name = "PATH")]
        dir: Option<PathBuf>,
        /// Emit machine-readable JSON instead of the human summary table.
        #[arg(long)]
        json: bool,
    },
    /// List current `/cards/<seat>` mirror rows (read-only; no filesystem access).
    List {
        /// Emit machine-readable JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PokeAction {
    /// Run a local Poke probe suite.
    Run {
        /// Probe suite to run. Currently only "smoke" is supported.
        #[arg(long, default_value = "smoke")]
        suite: String,
        /// Emit machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum HubAction {
    /// List capabilities (table by default; pass --json for machine output)
    List {
        /// Filter by type: skill | plugin (historical rows may use retired types)
        #[arg(long, value_name = "TYPE")]
        cap_type: Option<String>,
        /// Show disabled capabilities too
        #[arg(long)]
        all: bool,
        /// Emit JSON instead of the human table
        #[arg(long)]
        json: bool,
    },
    /// Show full detail for a single capability id
    Show {
        /// Capability id, e.g. "skill:code-review"
        id: String,
    },
    /// Inspect historical virtual capability bindings (retired; read-only)
    Bindings,
    Register {
        id: String,
        #[arg(long)]
        cap_type: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        definition: String,
        #[arg(long)]
        description: Option<String>,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    /// Aggregate stats (table by default; pass --json for machine output)
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Lightweight multi-DB schema drift scan (not `tachi doctor` v2)
    Doctor {
        #[arg(long)]
        fix: bool,
    },
}

pub const DEFAULT_MCP_INSTALL_URL: &str = "http://127.0.0.1:6919/mcp";

#[derive(Subcommand, Debug, Clone)]
pub enum McpAction {
    /// Configure a supported agent host to connect to the resident HTTP MCP daemon.
    Install(Box<McpInstallArgs>),
    /// Read or control an existing result task through the local MCP daemon.
    Task(McpTaskArgs),
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpInstallAgent {
    Antigravity,
    ClaudeCode,
    Codex,
    Cursor,
    GeminiCli,
    Zcode,
    All,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpInstallScope {
    Project,
    User,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpInstallTransport {
    Http,
    Stdio,
}

/// Configure a supported MCP host for the resident Streamable HTTP daemon.
#[derive(Args, Debug, Clone)]
pub struct McpInstallArgs {
    /// Target agent host(s). Repeatable; pass `all` to target all supported hosts.
    #[arg(long, required = true, value_enum, value_name = "AGENT")]
    pub agent: Vec<McpInstallAgent>,
    /// Write updates in place with a timestamped backup (default: dry-run preview).
    #[arg(long)]
    pub apply: bool,
    /// MCP transport (HTTP only; `stdio` is retired and rejected).
    #[arg(long, value_enum, default_value_t = McpInstallTransport::Http)]
    pub transport: McpInstallTransport,
    /// Fixed resident daemon Streamable HTTP endpoint.
    #[arg(long, default_value = DEFAULT_MCP_INSTALL_URL, value_name = "URL")]
    pub url: String,
    /// Host config scope (default: project, bound to the current workspace).
    #[arg(long, value_enum, default_value_t = McpInstallScope::Project)]
    pub config_scope: McpInstallScope,
    /// Absolute workspace directory on the daemon host (project scope defaults to enclosing checkout).
    #[arg(long, value_name = "PATH")]
    pub workspace_root: Option<PathBuf>,
    /// Registered HTTP project identity instead of a workspace-root binding.
    #[arg(long, value_name = "PROJECT")]
    pub project: Option<String>,
    /// Optional stable X-Tachi-Agent-Identity header for local multi-workspace HTTP admission.
    #[arg(long, value_name = "ID")]
    pub agent_identity: Option<String>,
    /// Remove an unrelated MCP server key from the host config (repeatable).
    #[arg(long, value_name = "KEY")]
    pub remove_server: Vec<String>,
    /// Retired process-launch option (refused).
    #[arg(long, hide = true)]
    pub command: Option<String>,
    /// Retired process-launch argument (refused).
    #[arg(long = "arg", hide = true)]
    pub retired_args: Vec<String>,
    /// Retired process-local DB option (refused).
    #[arg(long, hide = true)]
    pub memory_db_path: Option<String>,
    /// Retired process environment option (refused).
    #[arg(long, hide = true)]
    pub enable_pipeline: Option<String>,
}

/// Explicit local identity and project for each stateless MCP task request.
#[derive(Args, Debug, Clone)]
pub struct McpTaskArgs {
    /// Canonical named project admitted by the running daemon.
    #[arg(long, value_name = "PROJECT", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub project: String,
    /// Existing admitted AgentIdentity; this command does not register one.
    #[arg(long, value_name = "ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub agent_identity: String,
    /// Existing loopback daemon port. No daemon or worker is started.
    #[arg(long, default_value_t = 6919, value_parser = clap::value_parser!(u16).range(1..))]
    pub port: u16,
    #[command(subcommand)]
    pub action: McpTaskAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum McpTaskAction {
    /// Request the result of an existing run; may return a durable task handle.
    Result {
        #[arg(value_name = "DISPATCH_ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        dispatch_id: String,
    },
    /// Read the current task and any final result without automatic polling.
    Get {
        #[arg(value_name = "TASK_ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        task_id: String,
    },
    /// Request cancellation; an acknowledgement does not prove work stopped.
    Cancel {
        #[arg(value_name = "TASK_ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        task_id: String,
    },
    /// Send keyed input responses; acknowledgement does not establish approval.
    Update {
        #[arg(value_name = "TASK_ID", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        task_id: String,
        /// JSON object keyed by outstanding input-request identifiers.
        #[arg(long, value_name = "JSON")]
        input_responses: String,
    },
}
