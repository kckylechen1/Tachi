use super::cache::ToolDiscovery;
use super::runtime::{AgentRuntime, EnrichmentRuntime, FoundryRuntime};
use super::{DbRuntime, RateLimiter, VaultState};
use crate::memory_search_ops::routing_config::RoutingConfigProvider;
use rmcp::handler::server::tool::ToolRouter;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

#[derive(Clone)]
pub(crate) struct MemoryServer {
    #[cfg(any(unix, windows))]
    pub(crate) task_notifications: Arc<super::task_notifications::Registry>,
    pub(crate) staff_presence: Arc<crate::staffing_ops::presence::Registry>,
    // Daemon-local managed-custom cancellation authority.
    pub(crate) managed_run_controls: Arc<crate::managed_run_control::ManagedRunControlRegistry>,
    #[cfg(any(unix, windows))]
    pub(crate) native_acp_approvals: Arc<crate::dispatch_ops::NativeAcpApprovals>,
    /// Opaque identity of THIS daemon/controller incarnation. Minted fresh
    /// per construction and never persisted as global state; it appears only
    /// in per-run durable identity records and here. A later epoch reads the
    /// durable identity and receipts of runs accepted under an earlier epoch
    /// but does not inherit that epoch's process handle or cancellation
    /// authority.
    pub(crate) controller_epoch: String,
    /// Volatile outcome of the startup reconciliation scan this incarnation
    /// performed. `reconciliation_unavailable` is surfaced from here; the
    /// durable per-run evidence lives in each run's `status.json` spine.
    pub(crate) startup_reconciliation:
        Arc<std::sync::OnceLock<crate::managed_run_epoch::StartupReconciliation>>,
    pub(crate) db: DbRuntime,
    /// The existing CurrentTruth assertion/reduction store, opened against
    /// the same global SQLite file as the product runtime. This is a distinct
    /// typed API/connection, not a second database or shadow authority.
    pub(crate) current_truth:
        Arc<StdMutex<tachi_params::current_truth::store::CurrentTruthSqliteStore>>,
    pub(crate) llm: Arc<tachi_llm::LlmClient>,
    /// Bounded LLM-call recorder for foundry runs. Writes the `prompt.md` /
    /// `result.md` / `status.json` artifact triple per call under
    /// `<tachi_home>/foundry-runs/<label>-<ts>/`. Used by the daily batch
    /// distill, Hub skill register/security-scan, and dispatch V2's
    /// plan stage. Pre-#1261 this was a `ClaudePool` (which combined the
    /// recording concern with a `claude` CLI subprocess spawn path); the
    /// decommission split out the recording as executor-agnostic and deleted
    /// the CLI spawn path — see `tachi_llm::llm_recorder`'s module docs.
    pub(crate) llm_recorder: Arc<tachi_llm::llm_recorder::LlmCallRecorder>,
    pub(crate) pipeline_enabled: bool,
    /// Registered skill tools, the tool-result cache, and the dead-letter queue.
    pub(crate) tool_discovery: Arc<ToolDiscovery>,
    pub(crate) tool_router: ToolRouter<Self>,
    // ─── Phantom Tools (result caching — lock-free counters) ──────────────
    pub(crate) cache_hits: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) cache_misses: Arc<std::sync::atomic::AtomicU64>,
    // ─── Idle reaper clock ────────────────────────────────────────────────────
    /// Unix-millis timestamp of the last MCP tool call. Bumped centrally in
    /// `ServerHandler::call_tool` (so forwarded calls from stdio children count
    /// too). Drives the daemon idle-timeout: a detached daemon with no recent
    /// activity exits itself instead of lingering forever.
    pub(crate) last_activity_ms: Arc<std::sync::atomic::AtomicI64>,
    // ─── Enrichment Batcher ──────────────────────────────────────────────────
    pub(crate) enrichment: EnrichmentRuntime,
    // ─── Foundry Maintenance Worker ──────────────────────────────────────────
    pub(crate) foundry: FoundryRuntime,
    // ─── Vault (Encrypted Secret Storage) ────────────────────────────────────
    pub(crate) vault: Arc<StdRwLock<VaultState>>,
    // ─── Rate Limiter ────────────────────────────────────────────────────────
    pub(crate) rate_limiter: Arc<StdMutex<RateLimiter>>,
    // ─── Agent Runtime ───────────────────────────────────────────────────────
    /// Agent profile, tool profile and session identity grouped together.
    pub(crate) agent_runtime: Arc<StdRwLock<AgentRuntime>>,
    /// Daemon-wide set of active managed native Staff worker root PIDs. Used
    /// on Linux to reject worker-tree self-dispatch attempts aimed at the
    /// daemon's main loopback listener.
    pub(crate) active_managed_worker_pids: Arc<StdMutex<std::collections::HashSet<u32>>>,
    /// Immutable project override on a single HTTP call's server clone.
    pub(crate) request_project: Option<String>,
    /// `request_project` came from this call's own arguments, so the caller's
    /// next call is not bound by it.
    pub(crate) request_project_from_arguments: bool,
    /// Peer socket address of the current HTTP request when served via a TCP
    /// listener (`ConnectInfo<SocketAddr>`). Never populated by caller headers.
    pub(crate) http_peer_addr: Option<std::net::SocketAddr>,
    /// Pre-classified loopback peer attribution recorded synchronously at HTTP
    /// ingress on Linux while managed workers are active (prevents close-after-
    /// POST races against `/proc/net/tcp`).
    #[cfg(any(target_os = "linux", test))]
    pub(crate) http_peer_attribution: Option<crate::server_handler::LinuxPeerAttribution>,
    // ─── Vault ACL Runtime ───────────────────────────────────────────────────
    /// Server-bound vault identity read once from `TACHI_AGENT_ID` at startup.
    pub(crate) bound_agent_id: Arc<StdRwLock<Option<String>>>,
    // ─── Home Identity ───────────────────────────────────────────────────────
    /// Server-bound Tachi home directory, resolved once at startup via
    /// `path_utils::tachi_home()` (env-precedence chain
    /// `TACHI_HOME` → `SIGIL_HOME` → `TACHI_APP_HOME` → workspace fallback →
    /// `~/.tachi`). Immutable for the process lifetime — no lock needed.
    /// Handler/ops code that runs after `MemoryServer::new` should read this
    /// field via `tachi_home_dir()` instead of re-reading env at call time;
    /// outer CLI/bootstrap entry points that run *before* a server exists
    /// still read env directly (see #1096 leaf-2a).
    ///
    /// **Invariant (#1096 leaf-2a round-2, codex checkpoint-1 / B2):** this
    /// frozen value and a live re-read of `path_utils::tachi_home()` are
    /// equal for the entire lifetime of any real process, because no
    /// production path ever mutates `TACHI_HOME`/`SIGIL_HOME`/`TACHI_APP_HOME`
    /// after constructing a server — every poke/CLI/daemon entry point sets
    /// env BEFORE calling `MemoryServer::new`. That invariant is what makes
    /// the mixed frozen-vs-live split safe across this crate: dispatch's
    /// write side (`dedupe.rs`/`start.rs`) and the enumerate side of `search`
    /// still re-derive the home from env at call time, while the predicate
    /// read side and `search`'s open side read this frozen field — under the
    /// invariant, both give the same answer, so there is no correctness gap
    /// to close by moving the live-read call sites onto this field (that
    /// migration was scoped out of this leaf: 6 functions across 5 files).
    /// The only known way to violate the invariant is test code that
    /// mutates env *after* constructing a server — such tests must set env
    /// first, then construct. See
    /// `memory_server_tachi_home_dir_matches_canonical_resolution` in
    /// `server_state/init.rs`'s test module for the equality check.
    pub(crate) home_dir: Arc<std::path::PathBuf>,
    /// Routing configuration belongs to the same immutable home identity as
    /// this server. Clones share its success-only cache.
    pub(crate) routing_config: Arc<RoutingConfigProvider>,
}
