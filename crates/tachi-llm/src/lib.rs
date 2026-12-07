pub mod llm;
pub mod llm_recorder;

mod backend_tier;
mod default_prompts;
mod provider_materialization;
pub mod provider_names;
mod runtime_files;

#[cfg(test)]
mod test_support;

pub use llm::catalog_import::{
    env_chat_lane_deployments, env_deployment_id, env_embedding_deployment, import_env_chat_lanes,
    import_env_embedding_lane, CatalogImportError, EnvLaneDeployment, ENV_CATALOG_PREFIX,
    ENV_CHAT_LANES, ENV_EMBEDDING_LANE,
};
pub use llm::embedding_config::{
    EmbeddingConfig, EmbeddingModelSource, DEFAULT_EMBEDDING_DIMENSION, DEFAULT_EMBEDDING_MODEL,
    EMBEDDING_DIMENSION_ENV, EMBEDDING_MODEL_ENV, STORED_INDEX_DIMENSION, VOYAGE_EMBED_MODEL_ENV,
};
pub use llm::voyage_embeddings_endpoint;
pub use llm::{
    auth_probe_descriptor_for_host, auth_probe_descriptor_for_provider_kind, voyage_rerank_model,
    ChatLaneConfig, CompletionStatusV1, DeploymentHealthRecordCounts, Generated, LaneConfigOverlay,
    LaneFieldOverlay, LlmClient, ModelEngineKindV1, ModelInvocationLaneV1,
    PersistedModelInvocationReceiptV1, ProviderAuthProbeClass, ProviderAuthProbeFamily,
    ProviderAuthProbeResult, ProviderInvocationFailure, ProviderInvocationFailureClass,
    ProviderInvocationOutcome, ProviderInvocationReceipt, ProviderProbeDescriptor,
    ProviderRuntimeConfig, ProviderSecret, ReasoningOutcome, RerankConfig, RerankProviderKind,
    AUTH_PROBE_DESCRIPTORS, DEEPSEEK_AUTH_PROBE, DEFAULT_VOYAGE_RERANK_MODEL, LLM_OUTPUT_TRUNCATED,
    MODEL_INVOCATION_SCHEMA_V1, PROVIDER_HEALTH_PERSIST_CANCELLED_CAUSE,
    PROVIDER_HEALTH_PERSIST_SQLITE_DEADLINE_CAUSE, RERANK_LOCAL_ENDPOINT_ENV, RERANK_PROVIDER_ENV,
    RERANK_VOYAGE_ENDPOINT_ENV, SILICONFLOW_AUTH_PROBE, VOYAGE_RERANK_MODEL_ENV, ZAI_AUTH_PROBE,
    ZAI_BIGMODEL_AUTH_PROBE,
};
/// Test-only entry: pre-resolved pools cannot report [`VaultSourceAvailability`],
/// so production materialization must use the durable-source entry above.
#[cfg(any(test, feature = "test-support"))]
pub use provider_materialization::materialize_provider_secrets;
pub use provider_materialization::{
    group_api_key_values_by_configured_rotations, materialize_provider_secrets_from_durable_source,
    materialize_provider_secrets_from_durable_source_with_epoch_and_snapshot,
    materialize_provider_secrets_from_durable_source_with_snapshot, AliasSkipClass,
    DurableVaultLoad, MaterializeReport, ProviderMaterializationSnapshot, ProviderVaultEpoch,
    VaultSourceAvailability,
};
pub use provider_names::{
    is_lane_slot_secret_name, is_vault_alias, parse_rotation_member_name, parse_vault_alias,
    vault_alias_line, LANE_SLOT_SECRET_NAMES, VAULT_ALIAS_PREFIX,
};

// ── TLS crypto provider ──────────────────────────────────────────────────────
//
// reqwest is built with `rustls-no-provider`, so rustls ships WITHOUT a default
// crypto backend. We install `ring` once per process so the first
// HTTPS call doesn't panic with "no process-level CryptoProvider available".
// This replaces the heavier aws-lc-rs backend that reqwest's `rustls` feature
// pulls in by default, removing aws-lc-sys from cold builds.
//
// Idempotent: the `static Once` guarantees the provider is installed at most
// once even when called from multiple entry points (run_cli, tests, daemon).

/// Install the rustls `ring` crypto provider as the process default.
/// Safe to call more than once; only the first call has an effect.
pub fn install_tls_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
