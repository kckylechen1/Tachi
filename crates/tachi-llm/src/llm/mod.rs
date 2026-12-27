// llm.rs — LLM, embedding, and provider-health client for Tachi
//
// Uses raw reqwest for OpenAI-compatible chat completions.
// SiliconFlow/Qwen still gets `enable_thinking: false` to avoid empty content.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

mod auth_probe;
/// Env-chain → catalog import. Public because the status projection
/// (tachi-server) consumes the projection; nothing in this crate reads the
/// catalog back to choose a route.
pub mod catalog_import;
mod chat_lanes;
mod circuit_breaker;
mod embedding;
/// tachi#1681 D3: the guarded escape hatch for the embedding model —
/// an override must declare its output dimension, and a declaration that
/// disagrees with the stored index is refused at resolution.
pub mod embedding_config;
mod helpers;
mod provider_health;
mod query_embedding_cache;
mod rerank;

pub use auth_probe::{
    auth_probe_descriptor_for_host, auth_probe_descriptor_for_provider_kind,
    ProviderProbeDescriptor, AUTH_PROBE_DESCRIPTORS, DEEPSEEK_AUTH_PROBE, SILICONFLOW_AUTH_PROBE,
    ZAI_AUTH_PROBE, ZAI_BIGMODEL_AUTH_PROBE,
};
pub use chat_lanes::ReasoningOutcome;
pub(crate) use circuit_breaker::{CircuitBreakerRegistry, LaneOutageTracker};
pub use embedding::voyage_embeddings_endpoint;
pub use provider_health::ProviderSecret;
pub use provider_health::{
    ChatLaneConfig, CompletionStatusV1, DeploymentHealthRecordCounts, Generated, LaneConfigOverlay,
    LaneFallbackConfig, LaneFieldOverlay, ModelEngineKindV1, ModelInvocationLaneV1,
    PersistedModelInvocationReceiptV1, ProviderAuthProbeClass, ProviderAuthProbeFamily,
    ProviderAuthProbeResult, ProviderInvocationFailure, ProviderInvocationFailureClass,
    ProviderInvocationOutcome, ProviderInvocationReceipt, ProviderRuntimeConfig,
    LLM_OUTPUT_TRUNCATED, MODEL_INVOCATION_SCHEMA_V1,
};
use provider_health::{
    ClaudeCliFailure, DeploymentHealthCounters, LaneAuthority, ProviderHealthPersistState,
    ProviderHealthReloadState, ProviderPersistWriter, ProviderState,
};
pub use rerank::{
    voyage_rerank_model, RerankConfig, RerankProviderKind, DEFAULT_VOYAGE_RERANK_MODEL,
    RERANK_LOCAL_ENDPOINT_ENV, RERANK_PROVIDER_ENV, RERANK_VOYAGE_ENDPOINT_ENV,
    VOYAGE_RERANK_MODEL_ENV,
};

/// Stable phase cause for a provider-health write whose own SQLite busy
/// budget expired. Doctor maps this to a terminal timeout receipt only after
/// joining the blocking writer.
pub const PROVIDER_HEALTH_PERSIST_SQLITE_DEADLINE_CAUSE: &str =
    "provider_health_persist_sqlite_deadline";
/// Stable phase cause when Tokio cancels a persistence task before its
/// blocking closure begins. A cancelled task is never permission to advance
/// the next write-capable owner.
pub const PROVIDER_HEALTH_PERSIST_CANCELLED_CAUSE: &str = "provider_health_persist_cancelled";

/// LLM and embedding client using Voyage API for embeddings
/// and lane-specific OpenAI-compatible chat providers.
#[derive(Clone)]
pub struct LlmClient {
    /// Shared pooled HTTP client. Behind an `RwLock` so the recall path can
    /// rebuild it after a run of consecutive timeouts (#926): a poisoned
    /// keep-alive connection to a blackholed provider IP + a stale DNS answer
    /// would otherwise survive indefinitely in the connection pool.
    http: Arc<RwLock<reqwest::Client>>,
    /// Consecutive recall-path (embed/rerank) provider timeouts. Reset on any
    /// success; once it reaches `POOL_TIMEOUT_REBUILD_THRESHOLD` the pooled
    /// client is rebuilt and this resets to zero. Shared across clones.
    http_timeout_streak: Arc<AtomicUsize>,
    /// One startup connection warmup at most, shared across client clones.
    voyage_prewarm_started: Arc<AtomicBool>,
    extract: ChatLaneConfig,
    distill: ChatLaneConfig,
    reasoning: ChatLaneConfig,
    summary: ChatLaneConfig,
    /// Cross-provider fallback config per lane (#1197). `None` = primary-only,
    /// identical to pre-#1197 behavior.
    extract_fallback: Option<ChatLaneConfig>,
    distill_fallback: Option<ChatLaneConfig>,
    reasoning_fallback: Option<ChatLaneConfig>,
    summary_fallback: Option<ChatLaneConfig>,
    /// Frozen at construction: only non-explicit endpoint/model fields may be
    /// rebound after Vault materializes a different logical provider key.
    lane_authority: [LaneAuthority; 4],
    fallback_authority: [Option<LaneAuthority>; 4],
    /// Rerank provider config resolved at construction (eager fail-closed).
    rerank_config: RerankConfig,
    vault_db_path: Option<PathBuf>,
    vault_db_migration: memcore::MigrationAuthority,
    provider_state: Arc<RwLock<ProviderState>>,
    /// Serializes a complete provider materialization transaction across
    /// clones. It is deliberately separate from `provider_state` so refreshes
    /// never hold its read/write lock while consulting env or Vault inputs.
    provider_materialization_lock: Arc<Mutex<()>>,
    provider_health_reload: Arc<RwLock<ProviderHealthReloadState>>,
    provider_health_persist: Arc<RwLock<ProviderHealthPersistState>>,
    /// FIFO ownership for same-client background SQLite write phases.
    /// Model calls enqueue work but never wait on this lock.
    background_persist_lock: Arc<tokio::sync::Mutex<()>>,
    /// The retained vault-DB handle and the pending key-health snapshots
    /// every persistence write of this client (and its clones) goes through
    /// (audit H1). See `provider_health/writer.rs`.
    provider_persist_writer: Arc<ProviderPersistWriter>,
    /// Tracks fire-and-forget usage writes so tests can join the exact
    /// persistence boundary without changing production call latency.
    llm_usage_persist: Arc<RwLock<ProviderHealthPersistState>>,
    /// Counts for the deployment-health seam (#1681 D4, PR-C). Not an
    /// `RwLock`: nothing reads these to decide anything, so atomics are the
    /// whole state — and a health counter must never be able to contend with
    /// the invocation path it hangs off.
    deployment_health: Arc<DeploymentHealthCounters>,
    claude_cli_failure: Arc<RwLock<Option<ClaudeCliFailure>>>,
    pub(crate) circuit_breakers: CircuitBreakerRegistry,
    /// Full-chain (all tiers) outage streak per lane (#1197) — feeds
    /// `provider_health_status().lane_outages`.
    pub(crate) lane_outage: LaneOutageTracker,
    /// Env-derived construction may safely rebind a materialized provider
    /// key to its canonical known host. Directly injected configuration keeps
    /// its env-free contract and fails closed on a known-host mismatch.
    rebind_selected_provider: bool,
    /// Process-local LRU for Voyage query embeddings (#2109). Shared across
    /// clones; document embeds never consult it.
    query_embedding_cache: Arc<query_embedding_cache::QueryEmbeddingCache>,
    /// Test-only: last provider arm entered by `rerank()` (dispatch seam probe).
    #[cfg(test)]
    last_rerank_dispatch: Arc<std::sync::Mutex<Option<RerankProviderKind>>>,
}

impl LlmClient {
    /// Record which rerank arm `rerank()` actually entered (test discrimination).
    #[inline]
    fn note_rerank_dispatch(&self, kind: RerankProviderKind) {
        #[cfg(test)]
        {
            if let Ok(mut slot) = self.last_rerank_dispatch.lock() {
                *slot = Some(kind);
            }
        }
        #[cfg(not(test))]
        {
            let _ = kind;
        }
    }

    /// Last provider arm entered by `rerank()`. Test discrimination only.
    #[cfg(test)]
    pub fn last_rerank_dispatch_for_tests(&self) -> Option<RerankProviderKind> {
        self.last_rerank_dispatch.lock().ok().and_then(|slot| *slot)
    }

    /// Configured rerank provider (resolved at construction).
    pub fn rerank_config(&self) -> &RerankConfig {
        &self.rerank_config
    }

    /// The lane configuration this client is **actually running on**.
    ///
    /// Reassembled from the client's own fields rather than re-read from env,
    /// which is the whole point: a caller that calls
    /// `ProviderRuntimeConfig::from_env()` a second time gets *a* config, not
    /// *this client's* config, and the two differ exactly where it matters —
    /// a client built through [`Self::new_with_config`] (every injected-config
    /// caller, and every test) would be described by somebody else's process
    /// environment. `catalog_import`'s deployment rows are a projection of
    /// this value, so "the catalog equals the env resolution" is a statement
    /// about the running client instead of a tautology about two calls to the
    /// same env reader.
    ///
    /// Cross-provider fallbacks (#1197) are deliberately not included:
    /// `ProviderRuntimeConfig` does not model them, and a fallback lane is a
    /// separate deployment question that #1681 D2's alias governance owns.
    pub fn runtime_config(&self) -> ProviderRuntimeConfig {
        let state = self
            .provider_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.runtime_config_from_overlay(&state.lane_config_overlay)
    }

    /// Whether this client bypasses Claude CLI and pins all chat lanes to Luna.
    pub fn pins_luna(&self) -> bool {
        self.lane_authority[provider_health::ChatLane::Reasoning.index()].pins_luna()
    }

    /// Configured secondary lanes, for diagnostics that must account for the
    /// running client's credentials rather than re-reading ambient selectors.
    pub fn runtime_fallback_config(&self) -> LaneFallbackConfig {
        LaneFallbackConfig {
            extract: self.extract_fallback.clone(),
            summary: self.summary_fallback.clone(),
            distill: self.distill_fallback.clone(),
            reasoning: self.reasoning_fallback.clone(),
        }
    }

    // A slot alias can outlive a URL change. Check the account against
    // the narrowed chain both before publication and at point of use
    // (including pools retained from a previous generation).
    fn permits_lane_account(
        &self,
        lane: provider_health::ChatLane,
        overlay: &LaneConfigOverlay,
        keys: &[&str],
        account: &str,
    ) -> bool {
        use provider_health::ChatLane;
        let pinned = self.lane_authority[lane.index()].pins_luna()
            || match lane {
                ChatLane::Reasoning => overlay.reasoning.base_url.is_some(),
                ChatLane::Distill => overlay.distill.base_url.is_some(),
                _ => false,
            };
        !self.rebind_selected_provider
            || !pinned
            || keys.contains(&account)
            || keys.iter().any(|key| {
                !crate::provider_names::is_lane_slot_secret_name(key)
                    && memcore::vault::api_key_pool_member_index(account, key).is_some()
            })
    }

    pub(crate) fn validated_runtime_config_with_lane_config_overlay(
        &self,
        overlay: &LaneConfigOverlay,
        pools: &HashMap<String, Vec<ProviderSecret>>,
    ) -> Result<ProviderRuntimeConfig, String> {
        let bind_lane = |lane| {
            let (cfg, authority) = self.lane_with_overlay_and_authority(lane, overlay);
            let fields = match lane {
                provider_health::ChatLane::Extract => &overlay.extract,
                provider_health::ChatLane::Summary => &overlay.summary,
                provider_health::ChatLane::Reasoning => &overlay.reasoning,
                provider_health::ChatLane::Distill => &overlay.distill,
            };
            if fields.is_empty() && !authority.pins_luna() {
                return Ok(cfg);
            }
            // Selector provenance is authority, not a property of a currently
            // available key. A readable Vault snapshot must not publish a
            // downgraded selected-provider endpoint merely because its
            // canonical pool is empty at this refresh.
            authority.validate_selected_frontline_endpoint(lane, &cfg.base_url)?;
            for logical_name in cfg
                .api_key_envs
                .iter()
                .copied()
                .filter(|name| pools.contains_key(*name))
            {
                if pools[logical_name].iter().any(|member| {
                    !self.permits_lane_account(lane, overlay, &cfg.api_key_envs, &member.key_id)
                }) {
                    return Err(format!("Vault account does not match pinned '{}' endpoint; refusing snapshot publication", lane.as_str()));
                }
                let bound = provider_health::bind_lane_config_to_selected_key(
                    lane,
                    &cfg,
                    authority,
                    logical_name,
                    self.rebind_selected_provider,
                )?;
                if bound != cfg {
                    return Err(format!(
                        "Vault lane config for '{}' would be rebound after selecting logical provider key '{}'; refusing snapshot publication",
                        lane.as_str(),
                        logical_name,
                    ));
                }
            }
            Ok(cfg)
        };

        Ok(ProviderRuntimeConfig {
            extract: bind_lane(provider_health::ChatLane::Extract)?,
            summary: bind_lane(provider_health::ChatLane::Summary)?,
            reasoning: bind_lane(provider_health::ChatLane::Reasoning)?,
            distill: bind_lane(provider_health::ChatLane::Distill)?,
            rerank: self.rerank_config.clone(),
        })
    }

    fn runtime_config_from_overlay(&self, overlay: &LaneConfigOverlay) -> ProviderRuntimeConfig {
        ProviderRuntimeConfig {
            extract: self.lane_with_overlay(provider_health::ChatLane::Extract, overlay),
            summary: self.lane_with_overlay(provider_health::ChatLane::Summary, overlay),
            reasoning: self.lane_with_overlay(provider_health::ChatLane::Reasoning, overlay),
            distill: self.lane_with_overlay(provider_health::ChatLane::Distill, overlay),
            rerank: self.rerank_config.clone(),
        }
    }

    pub(crate) fn provider_materialization_guard(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.provider_materialization_lock
            .lock()
            .map_err(|_| {
                "Provider materialization transaction lock is poisoned; refusing provider cache mutation"
                    .to_string()
            })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn provider_materialization_lock_is_held_for_tests(&self) -> bool {
        self.provider_materialization_lock.try_lock().is_err()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn poison_provider_materialization_lock_for_tests(&self) {
        let lock = Arc::clone(&self.provider_materialization_lock);
        let result = std::thread::spawn(move || {
            let _guard = lock.lock().expect("materialization lock starts healthy");
            panic!("poison provider materialization lock for discrimination");
        })
        .join();
        assert!(result.is_err(), "poisoning thread must panic");
    }

    #[cfg(test)]
    pub(in crate::llm) async fn await_llm_usage_persistence_for_tests(&self) -> Result<(), String> {
        let tracker = self
            .llm_usage_persist
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tracker();
        tracker.wait_until_terminal().await
    }
}

#[cfg(test)]
mod tests;
