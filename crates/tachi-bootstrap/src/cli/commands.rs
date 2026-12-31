use super::{
    A2aAction, AgentAcpAction, BrokerAction, BuildAction, CardAction, CardsAction, CleanAction,
    DaemonAction, DeleteAction, DistillAction, EnvAction, EvalAction, FoundryAction, GcAction,
    HarnessAction, HostAction, HubAction, InjectionSurfaceAction, ManifestAction, McpAction,
    PokeAction, RepairAction, RescueAction, VaultAction, WatcherAction, WikiAction, WorktreeAction,
};
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct HistoryArgs {
    /// Literal, case-insensitive phrase. All filters must match the same step.
    pub query: Option<String>,
    /// Exact local workspace directory. Defaults to the current directory.
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// Limit to one source. By default search all installed readers.
    #[arg(long, value_parser = ["antigravity", "claude", "codex", "opencode"])]
    pub source: Option<String>,
    /// Search one session from --source using its canonical session ID.
    #[arg(
        long,
        value_name = "ID",
        requires = "source",
        conflicts_with = "expand"
    )]
    pub session_id: Option<String>,
    /// Search older matches in the cited session. Repeat filters from the previous page.
    #[arg(
        long,
        value_name = "REFERENCE",
        conflicts_with_all = ["source", "session_id", "by_session", "expand", "context", "offset"]
    )]
    pub before_in_session: Option<String>,
    #[arg(long, value_parser = ["user", "assistant"])]
    pub speaker: Option<String>,
    /// Inclusive RFC 3339 instant. Antigravity only records conversation activity.
    #[arg(long)]
    pub since: Option<String>,
    /// Exclusive RFC 3339 instant.
    #[arg(long)]
    pub until: Option<String>,
    /// Issue number, owner/repo#N or GitHub issue URL.
    #[arg(long)]
    pub issue: Option<String>,
    /// File name or path mentioned in the discussion.
    #[arg(long)]
    pub file: Option<String>,
    /// Exact identifier or qualified code symbol.
    #[arg(long)]
    pub symbol: Option<String>,
    /// Return only the newest matching step per session, with its match count.
    #[arg(long, conflicts_with = "expand")]
    pub by_session: bool,
    /// Maximum matching steps (or sessions with --by-session) to return (default 10).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=50))]
    pub limit: Option<u8>,
    /// Reopen one local source reference with surrounding visible steps.
    #[arg(long, value_name = "REFERENCE", conflicts_with_all = ["query", "source", "speaker", "since", "until", "issue", "file", "symbol", "limit"])]
    pub expand: Option<String>,
    /// Number of surrounding visible steps on each side (default 2).
    #[arg(long, requires = "expand", value_parser = clap::value_parser!(u8).range(0..=8))]
    pub context: Option<u8>,
    /// Resume a long expanded step at its next_offset character.
    #[arg(long, requires = "expand")]
    pub offset: Option<usize>,
}

#[derive(Args, Debug, Clone)]
pub struct RecallCoverageArgs {
    /// Existing database to inspect. This command never selects a default store.
    #[arg(long, value_name = "PATH")]
    pub db: PathBuf,
    /// Hybrid result width. Omit to use the named recall-coverage default.
    #[arg(long)]
    pub top_k: Option<usize>,
    /// Hybrid candidate width per channel. Omit to use the named recall-coverage default.
    #[arg(long)]
    pub candidates_per_channel: Option<usize>,
    /// Deterministically probe only the first N eligible rows and report incomplete coverage.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Optional reviewed ID-only corpus with schema_version, expected_ids, and equivalences.
    /// No text similarity or model inference is performed.
    #[arg(long, value_name = "PATH")]
    pub equivalence_file: Option<PathBuf>,
    /// Emit a content-free human summary instead of the default JSON report.
    #[arg(long)]
    pub human: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Search local Antigravity, Claude Code, Codex and OpenCode discussions as JSON without opening Tachi stores.
    History(Box<HistoryArgs>),
    /// Start MCP Server (default when no subcommand is provided)
    Serve,
    /// Local mailbox and remote admission administration.
    A2a {
        #[command(subcommand)]
        action: A2aAction,
    },
    /// Operator-authorized ACP capability grant/revoke (#1960).
    AgentAcp {
        #[command(subcommand)]
        action: AgentAcpAction,
    },
    /// Search memories
    Search {
        query: String,
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value_t = 5)]
        top_k: usize,
        /// Optional named project DB.
        #[arg(long)]
        project: Option<String>,
    },
    // Save is now an alias of `remember` — see `Remember` below, which carries
    // `#[command(visible_alias = "save")]` (visible so `tachi remember --help`
    // / `tachi --help` list it, rather than a silent hidden alias).
    //
    // Historically `save` only accepted `--path` / `--importance`. We now
    // route it through the same `remember`-backed handler so the full flag
    // set (tags, scope, project, category, topic, domain, retention-policy,
    // summary, force) is available on both verbs and behavior is identical
    // (daemon-forwarding when a hub is up, in-process otherwise). The legacy
    // 3-flag invocation `tachi save TEXT --path X --importance Y` keeps
    // working unchanged because clap accepts the alias and all extra flags
    // are optional.
    /// Show database statistics
    Stats,
    /// Measure self-query recall coverage for never-search-surfaced rows in one explicit DB.
    RecallCoverage(Box<RecallCoverageArgs>),
    /// Inspect onboarding readiness or run the interactive 5-step setup wizard
    Setup {
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
        /// Force the interactive 5-step onboarding wizard (overrides TTY detection)
        #[arg(long, conflicts_with_all = ["json", "non_interactive"])]
        interactive: bool,
        /// Force report-only mode (no prompts) even when stdout is a TTY
        #[arg(long)]
        non_interactive: bool,
    },
    /// Scan for fragmented memory databases and report consolidation candidates
    Tidy {
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
        /// Execute the conservative apply path for clearly safe actions (legacy alias)
        #[arg(long)]
        apply: bool,
        /// Show the migration plan without making any writes (default behavior)
        #[arg(long)]
        dry_run: bool,
        /// Execute fragment-DB consolidation: migrate rows, archive sources, update manifest
        #[arg(long)]
        execute: bool,
        /// Skip per-DB interactive confirmation prompts (requires --execute)
        #[arg(long)]
        yes: bool,
        /// Override the migration target DB (defaults to ~/.tachi/global/tachi-memory.db)
        #[arg(long, value_name = "PATH")]
        target_db: Option<PathBuf>,
    },
    /// Clean build artifacts, Tachi-managed worktrees, and Tachi runtime leftovers.
    /// Dry-run by default; pass --force on a subcommand to delete.
    Clean {
        #[command(subcommand)]
        action: CleanAction,
    },
    /// Managed worktree lifecycle: open under ~/.cache/tachi/worktrees, close, list (#484).
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Build broker (#894 S2c): submit immutable build tickets and drain them
    /// through this machine's single serialized executor seat.
    Build {
        #[command(subcommand)]
        action: BuildAction,
    },
    /// Doctor v2 — extension-aware DB classification (read-only by default)
    Doctor {
        /// Emit machine-readable JSON instead of the human summary
        #[arg(long)]
        json: bool,
        /// Execute the safe auto-fix pass (placeholder quarantine + WAL copy-aside)
        #[arg(long, alias = "apply")]
        fix: bool,
        /// Legacy no-op alias; doctor is read-only unless --fix is supplied
        #[arg(long, hide = true)]
        scan_only: bool,
        /// Override default scan roots (~/.tachi, ~/.openclaw, ~/.sigil, ~/.gemini/antigravity)
        #[arg(long, value_name = "PATH")]
        roots: Vec<PathBuf>,
        /// Branch #5: also report a foundry job-status histogram per manifest DB
        #[arg(long)]
        jobs: bool,
        /// Probe configured provider keys with live embedding/chat smoke calls
        #[arg(long)]
        probe_keys: bool,
        /// Run the daily pipeline remediation: distill batch + provider key probe
        /// refresh. Unifies the two stale-marker warnings into one verb.
        #[arg(long)]
        run_daily: bool,
    },
    /// Manifest v1 — show/init/refresh ~/.tachi/manifest.json
    Manifest {
        #[command(subcommand)]
        action: ManifestAction,
    },
    /// Enumerate every known memory DB (global, manifest-addressed named
    /// projects resolved to their real backing file, and the current
    /// workspace's `.tachi/tachi-memory.db`) and report each one's schema-version
    /// gap against this binary's `EXPECTED_SCHEMA_VERSION` (kckylechen1/tachi#1223).
    ///
    /// Plan-only (read-only, zero writes) by default. `--apply` authorizes
    /// an in-process migration of exactly the libraries that are behind,
    /// via a typed `MigrationAuthority::Allow` scoped to this invocation
    /// (#1119's call-site-authority pattern — never a process env var, and
    /// never the shared top-level `--allow-schema-migration` flag). A
    /// library currently held by a live daemon is skipped and listed, not
    /// aborted; the rest of the sweep continues. Legacy filename conversion
    /// is a separate, explicitly offline mode and does not upgrade schema.
    Migrate {
        /// Emit machine-readable JSON instead of the human summary table
        #[arg(long)]
        json: bool,
        /// Actually migrate every library reported behind. Default is
        /// plan-only: report the gap, make zero writes. With `--git-identity`,
        /// records repository aliases instead.
        #[arg(long)]
        apply: bool,
        /// Convert old memory.db filenames only; schema migration is a later
        /// separate `migrate --apply` invocation.
        #[arg(long)]
        rename_legacy: bool,
        /// Attest that ALL old/new readers and writers have been stopped and
        /// prevented from restarting. Required for filename conversion apply.
        #[arg(long)]
        offline: bool,
        /// Show the git-repository identity name each repo-local project
        /// library also answers to, and plan its repository short-name alias
        /// (e.g. `Tachi`). Read-only unless `--apply`, which records every
        /// unambiguous alias in the manifest.
        #[arg(long, conflicts_with_all = ["rename_legacy", "offline"])]
        git_identity: bool,
    },
    /// Plan or apply irreversible garbage collection for one exact physical DB.
    Gc {
        #[command(subcommand)]
        action: GcAction,
    },
    /// Plan or apply irreversible deletion of one exact memory id.
    Delete {
        #[command(subcommand)]
        action: DeleteAction,
    },
    /// Hub registry (list/show/bindings/stats/doctor) and capability management
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },
    /// Read or control result tasks through the local MCP daemon.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Audit agent configurations and manage Tachi host instructions
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
    /// Show or set this machine's local execution profile.
    Host {
        #[command(subcommand)]
        action: HostAction,
    },
    /// Cross-harness injection-surface doctor (MCP/plugin/credential/env planes)
    InjectionSurface {
        #[command(subcommand)]
        action: InjectionSurfaceAction,
    },
    /// Inspect static operator profile/admission diagnostics (no DB access).
    Card {
        #[command(subcommand)]
        action: CardAction,
    },
    /// Sync/list plural dispatch-ledger cards (`~/.agents/dispatch-ledger/cards/*.md`)
    /// as read-only `/cards/<seat>` mirror rows in the GLOBAL memory DB. This
    /// ledger surface is distinct from singular `tachi card`, which is a
    /// local operator-only static profile/admission diagnostic and reads no DB.
    Cards {
        #[command(subcommand)]
        action: CardsAction,
    },
    /// Run Poke product-probe smoke suites against isolated local Tachi surfaces.
    Poke {
        #[command(subcommand)]
        action: PokeAction,
    },
    /// Local eval corpus automation.
    Eval {
        #[command(subcommand)]
        action: EvalAction,
    },
    /// Backfill missing vector embeddings using Voyage API
    BackfillVectors {
        /// Target DB path (defaults to global DB)
        #[arg(long, value_name = "PATH", conflicts_with_all = ["project", "all_projects"])]
        db: Option<PathBuf>,
        /// Target named project DB under ~/.tachi/projects/<name>/tachi-memory.db
        #[arg(long, conflicts_with = "all_projects")]
        project: Option<String>,
        /// Run against every manifest-owned writable Tachi DB.
        #[arg(long)]
        all_projects: bool,
        /// Batch size for Voyage API calls (max 128)
        #[arg(long, default_value_t = 64)]
        batch_size: usize,
        /// Only count missing entries, don't embed
        #[arg(long)]
        dry_run: bool,
        /// Include ephemeral recall-rerank cache rows. Defaults to false so
        /// output matches `tachi status` vector-health coverage.
        #[arg(long)]
        include_cache: bool,
    },
    /// Backfill missing summaries using the configured summary LLM
    BackfillSummaries {
        /// Target DB path (defaults to global DB)
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Only count missing entries, don't generate summaries
        #[arg(long)]
        dry_run: bool,
        /// Restrict the sweep to one explicit memory ID in the target DB
        /// (repeatable; duplicates collapse deterministically). Default
        /// without --id stays the missing-only sweep.
        #[arg(long = "id", value_name = "ID")]
        id: Vec<String>,
        /// Schedule at most N selected entries (positive). Applies after the
        /// whole --id set is validated, so a typo'd id still fails the run.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// With explicit --id only: replace existing non-empty summaries.
        /// Only the summary, its receipt, FTS, updated_at, and enrichment
        /// metadata change — raw text, observation timestamps
        /// (timestamp/valid_from/valid_until), identity, and vectors are
        /// untouched. updated_at is write time, not fact freshness.
        #[arg(long, requires = "id")]
        regenerate: bool,
        /// Emit one structured JSON plan (dry-run) or result document
        /// instead of human progress lines. Contains ids, revisions,
        /// statuses and counts only — never memory bodies or key material.
        #[arg(long)]
        json: bool,
    },
    /// Backfill missing recall keywords using the configured extract LLM
    BackfillMetadata {
        /// Target DB path (defaults to global DB)
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Only count missing entries, don't extract metadata
        #[arg(long)]
        dry_run: bool,
    },
    /// Rebuild or backfill FTS5 full-text search index
    BackfillFts {
        /// Target DB path (defaults to global DB)
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        /// Drop and fully rebuild the FTS table (useful after corruption)
        #[arg(long)]
        full: bool,
        /// Only show stats, don't modify
        #[arg(long)]
        dry_run: bool,
    },
    /// Run batch memory distill through the configured API lane. The legacy
    /// backend selector remains accepted but never launches Claude CLI.
    Distill {
        #[command(subcommand)]
        action: DistillAction,
    },
    /// Branch #6 — Rescue: split a multi-project memory.db into per-project Tachi DBs.
    /// Plan-only by default; pass --apply to actually write into target DBs.
    Rescue {
        #[command(subcommand)]
        action: RescueAction,
    },
    /// Quick-capture a memory note. The MCP equivalent is `tachi_memory(action="save")`.
    /// Forwards to a running daemon if one is detected; otherwise runs in-process.
    /// `--project` binds the (one-time) daemon session to that project at
    /// initialize, so the write lands in that project's DB — it is not a
    /// project param on an otherwise-unbound session.
    // Visible (not hidden) alias: `tachi remember --help` and `tachi --help`
    // now list `save` as an alias, so a user who reaches for `save` first can
    // discover it is the same command rather than hitting an unexplained
    // "Usage: tachi remember ..." after typing `tachi save ...`.
    #[command(visible_alias = "save")]
    Remember {
        /// Full text content to remember. Positional form:
        /// `tachi remember "content"`. `--text` below is an accepted
        /// alternative for callers that pass it as a named flag (e.g.
        /// `tachi save --path <PATH> --text "content"`); supply exactly one
        /// of the two, not both.
        #[arg(required_unless_present = "text_flag")]
        text: Option<String>,
        /// Equivalent to the positional TEXT argument above — accepted
        /// because `--text` is what most users try first. Conflicts with
        /// the positional form.
        #[arg(long = "text", value_name = "TEXT", conflicts_with = "text")]
        text_flag: Option<String>,
        /// Optional comma-separated tags (forwarded as keywords). Tags are
        /// predicted search terms, not categories: add wording the text lacks
        /// (aliases, zh/en counterparts). Keyword/entity extraction still runs
        /// and merges after the tags.
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        /// Scope: "user" | "project" | "general". Defaults to "project".
        #[arg(long)]
        scope: Option<String>,
        /// Optional named project DB target (e.g. "hyperion", "wiki"). When
        /// forwarding to a daemon, this binds that one-time session to the
        /// named project at initialize (X-Tachi-Project) rather than sending
        /// an unbound project= arg.
        #[arg(long)]
        project: Option<String>,
        /// Optional path override. Defaults to /notes/YYYY-MM-DD.
        #[arg(long)]
        path: Option<String>,
        /// Importance score 0.0–1.0. Defaults to 0.6.
        #[arg(long)]
        importance: Option<f64>,
        /// Optional category override. Defaults to "fact".
        #[arg(long)]
        category: Option<String>,
        /// Optional topic / subject area.
        #[arg(long)]
        topic: Option<String>,
        /// Optional domain (e.g. "domain-pack", "code-review").
        #[arg(long)]
        domain: Option<String>,
        /// Optional retention policy.
        #[arg(long)]
        retention_policy: Option<String>,
        /// Optional ≤100-char summary.
        #[arg(long)]
        summary: Option<String>,
        /// Bypass noise filter.
        #[arg(long)]
        force: bool,
        /// Comma-separated prior memory ids this remember supersedes (tachi#2126).
        #[arg(long, value_delimiter = ',')]
        supersedes: Vec<String>,
        /// Verified evidence references (`owner/repo#N`, URLs, paths, or `tachi-history://v1/...`).
        #[arg(
            long = "references",
            visible_alias = "reference",
            value_delimiter = ','
        )]
        references: Vec<String>,
    },
    /// Search the wiki bucket. Daemon forwarding uses the owner-only `tachi_wiki(action="search")`.
    WikiSearch {
        /// Search query.
        query: String,
        /// Wiki category filter (e.g. "quant" or "/wiki/engineering").
        #[arg(long)]
        category: Option<String>,
        /// Number of results to return.
        #[arg(long, default_value_t = 10)]
        top_k: usize,
        /// Optional named project DB.
        #[arg(long)]
        project: Option<String>,
    },
    /// Write a wiki entry. Daemon forwarding uses the owner-only `tachi_wiki(action="write")`.
    /// `--project` binds the (one-time) daemon session to that project at
    /// initialize, so the write lands in that project's DB — it is not a
    /// project param on an otherwise-unbound session.
    WikiWrite {
        /// Short title for the wiki entry.
        title: String,
        /// Full wiki entry body.
        text: String,
        /// Optional explicit /wiki path.
        #[arg(long)]
        path: Option<String>,
        /// Optional topic.
        #[arg(long)]
        topic: Option<String>,
        /// Short summary.
        #[arg(long)]
        summary: Option<String>,
        /// Comma-separated keyword tags.
        #[arg(long, value_delimiter = ',')]
        keywords: Vec<String>,
        /// Comma-separated entity names.
        #[arg(long, value_delimiter = ',')]
        entities: Vec<String>,
        /// Importance score (default: 0.85).
        #[arg(long)]
        importance: Option<f64>,
        /// Scope (default: "global" for wiki).
        #[arg(long)]
        scope: Option<String>,
        /// Optional named project DB target (e.g. "hyperion", "wiki"). When
        /// forwarding to a daemon, this binds that one-time session to the
        /// named project at initialize (X-Tachi-Project) rather than sending
        /// an unbound project= arg.
        #[arg(long)]
        project: Option<String>,
        /// Optional domain.
        #[arg(long)]
        domain: Option<String>,
        /// Bypass noise filter.
        #[arg(long)]
        force: bool,
    },
    /// Wiki utilities.
    Wiki {
        #[command(subcommand)]
        action: WikiAction,
    },
    /// List memories under a path prefix. Daemon forwarding uses the owner-only `list_memories` tool.
    List {
        /// Path prefix filter. Defaults to "/".
        #[arg(long, default_value = "/")]
        path_prefix: String,
        /// Maximum number of entries to return.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Include archived entries.
        #[arg(long)]
        include_archived: bool,
    },
    /// Get a single memory by ID. The MCP equivalent is `tachi_memory(action="get")`.
    Get {
        /// Memory entry ID.
        id: String,
        /// Optional named project DB to search first.
        #[arg(long)]
        project: Option<String>,
        /// Include archived entries.
        #[arg(long)]
        include_archived: bool,
    },
    /// List recorded revision history for a memory by ID. The MCP equivalent is `tachi_memory(action="history")`.
    MemoryHistory {
        /// Memory entry ID.
        id: String,
        /// Named project DB target.
        #[arg(long, conflicts_with = "global")]
        project: Option<String>,
        /// Target the global memory DB instead of a project DB.
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Maximum number of revisions to return (1-100).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Pagination offset.
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Restore an archived memory or roll back a memory to a prior revision. The MCP equivalent is `tachi_memory(action="restore")`.
    MemoryRestore {
        /// Memory entry ID.
        id: String,
        /// Required current revision of the memory (optimistic concurrency guard).
        #[arg(long)]
        expected_revision: i64,
        /// Optional prior revision to roll back text to instead of only unarchiving.
        #[arg(long)]
        target_revision: Option<i64>,
        /// Optional audit reason recorded in memory_revisions.
        #[arg(long)]
        reason: Option<String>,
        /// Named project DB target.
        #[arg(long, conflicts_with = "global")]
        project: Option<String>,
        /// Target the global memory DB instead of a project DB.
        #[arg(long, conflicts_with = "project")]
        global: bool,
    },
    /// Extract structured facts from text. The MCP equivalent is `tachi_memory(action="extract_facts")`.
    Extract {
        /// Text to extract facts from.
        text: String,
        /// Source identifier for the extraction.
        #[arg(long, default_value = "cli")]
        source: String,
    },
    /// Show daemon + scheduler + per-DB foundry status.
    ///
    /// Inspects ~/.tachi/daemon.lock + ~/.tachi/manifest.json and queries
    /// each manifest DB for foundry job status. Highlights orphan DBs
    /// (manifest entries the running daemon's scheduler cannot route to)
    /// and stuck in_progress jobs older than the configured threshold.
    Status {
        /// Re-render every 2 seconds (clear screen between frames).
        #[arg(long)]
        watch: bool,
        /// Emit machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
        /// Suppress the per-row `[!] orphan` marker and exclude orphan DBs
        /// from the human-readable Manifest section. Orphans still count
        /// toward the Summary line so the total isn't silently misleading.
        ///
        /// "Orphan" here means: the manifest entry exists, but the running
        /// daemon's scheduler has no route that maps writes to that DB
        /// (typically agent-owned DBs from extensions whose hub plugin is
        /// not installed). It is NOT an error — just noise on hosts that
        /// keep many extension manifests around. `--json` output is
        /// unaffected so machine consumers always see the orphan flag.
        #[arg(long)]
        hide_orphans: bool,
        /// Also run live provider smoke probes. This can make network calls and should not be used in cheap polling loops.
        #[arg(long)]
        probe_keys: bool,
        /// Probe every manifest DB (the full fleet), not just the global DB
        /// and the current project DB. This is the pre-#coldpath-perf-pack
        /// behavior; it opens and queries every registered DB read-only
        /// (job histogram, vector health, namespace counts, continuity
        /// metrics) and is measurably slower on hosts with many registered
        /// DBs. Omit for the fast default (global + current-project only).
        #[arg(long)]
        all_dbs: bool,
    },
    /// Inspect or terminate the running tachi daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Inspect or capture passive agent transcript sources such as Claude JSONL.
    Watcher {
        #[command(subcommand)]
        action: WatcherAction,
    },
    /// Per-DB foundry runtime configuration.
    Foundry {
        #[command(subcommand)]
        action: FoundryAction,
    },
    /// PR-5: data-fix operations across manifest DBs (FTS rebuild, retention
    /// backfill, quarantine resolution, foundry job purge, integrity check,
    /// VACUUM, orphan reference cleanup, opt-in memory hygiene). Default is
    /// dry-run; pass --apply to actually mutate. Per-DB backup auto-taken
    /// before any mutation.
    Repair {
        #[command(subcommand)]
        action: Option<RepairAction>,
        /// Restrict to a single DB by manifest label / scope hint
        /// (e.g. "global", "project:hapi", or an absolute path).
        #[arg(long, value_name = "LABEL", global = true)]
        db: Option<String>,
        /// Comma-separated rule IDs to run, e.g. "R1,R2,R5". Default: all.
        #[arg(long, value_delimiter = ',', global = true)]
        rule: Vec<String>,
        /// Apply repairs (mutate). Without this flag, dry-run only.
        #[arg(long, global = true)]
        apply: bool,
        /// Skip the per-DB backup. DANGEROUS, not the default.
        #[arg(long, global = true)]
        no_backup: bool,
        /// Emit a machine-readable JSON report instead of the human summary.
        #[arg(long, global = true)]
        json: bool,
        /// Also purge `failed` foundry_jobs older than N days during R4
        /// (default cadence excludes them). Useful for clearing legacy
        /// per-capture MemoryDistill failures after the Phase 1 migration.
        #[arg(long, value_name = "DAYS", num_args = 0..=1, default_missing_value = "14", global = true)]
        purge_failed: Option<u64>,
    },
    /// Model-broker alias governance (tachi#1681 D2): show the alias set,
    /// plan a change against it, apply a reviewed plan.
    Broker {
        #[command(subcommand)]
        action: BrokerAction,
    },
    /// Vault secret management (init, unlock, set, get, remove, list, lock, status).
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// Inspect or explicitly use project .tachi/vault.env credential bindings.
    Env {
        #[command(subcommand)]
        action: EnvAction,
        /// Read master password from stdin instead of prompting interactively.
        #[arg(long, global = true)]
        stdin_password: bool,
        /// Read master password from macOS Keychain instead of prompting.
        /// Uses service name "tachi-vault", account "default".
        #[arg(long, global = true)]
        keychain: bool,
        /// Read master password from a local file (first line only).
        /// Useful on Linux/Windows with OS/container secret mounts.
        #[arg(long, value_name = "PATH", global = true)]
        password_file: Option<PathBuf>,
        /// Allow password files readable by group/other (insecure).
        #[arg(long, global = true)]
        insecure_password_file: bool,
    },
}
