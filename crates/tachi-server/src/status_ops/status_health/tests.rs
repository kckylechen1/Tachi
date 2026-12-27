use super::*;
use crate::test_support::EnvRestore;
use serde_json::json;
use std::collections::HashSet;
use std::str::FromStr;

fn api_key_row<'a>(rows: &'a [ApiKeyStatus], name: &str) -> &'a ApiKeyStatus {
    rows.iter()
        .find(|row| row.name == name)
        .expect("api key row should exist")
}

#[test]
fn vault_plaintext_duplicate_with_same_value_is_not_drift() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _voyage = EnvRestore::set("VOYAGE_API_KEY", "same-secret");

    let rows = collect_api_key_status_from_sources(
        HashSet::from(["VOYAGE_API_KEY".to_string()]),
        HashMap::from([("VOYAGE_API_KEY".to_string(), "same-secret".to_string())]),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );
    let voyage = api_key_row(&rows, "VOYAGE_API_KEY");

    assert_eq!(voyage.status, "configured");
    assert_eq!(voyage.source, "vault+env(same)");
    assert!(voyage
        .drift_warning
        .as_deref()
        .is_some_and(|warning| warning.starts_with("redundant:")));
}

#[test]
fn vault_plaintext_duplicate_with_different_value_is_drift() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _voyage = EnvRestore::set("VOYAGE_API_KEY", "env-secret");

    let rows = collect_api_key_status_from_sources(
        HashSet::from(["VOYAGE_API_KEY".to_string()]),
        HashMap::from([("VOYAGE_API_KEY".to_string(), "vault-secret".to_string())]),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );
    let voyage = api_key_row(&rows, "VOYAGE_API_KEY");

    assert_eq!(voyage.status, "drift");
    assert_eq!(voyage.source, "vault+env");
    assert!(voyage
        .drift_warning
        .as_deref()
        .is_some_and(|warning| warning.starts_with("drift:")));
}

#[test]
fn vault_plaintext_duplicate_without_decrypted_value_is_unverified_not_drift() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _voyage = EnvRestore::set("VOYAGE_API_KEY", "env-secret");

    let rows = collect_api_key_status_from_sources(
        HashSet::from(["VOYAGE_API_KEY".to_string()]),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );
    let voyage = api_key_row(&rows, "VOYAGE_API_KEY");

    assert_eq!(voyage.status, "configured");
    assert_eq!(voyage.source, "vault+env(unverified)");
    assert!(voyage
        .drift_warning
        .as_deref()
        .is_some_and(|warning| warning.starts_with("duplicate-unverified:")));
}

#[test]
fn deprecated_configured_key_reports_canonical_cleanup_hint() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _minimax = EnvRestore::set("MINIMAX_API_KEY", "legacy-secret");

    let rows = collect_api_key_status_from_sources(
        HashSet::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );
    let minimax = api_key_row(&rows, "MINIMAX_API_KEY");

    assert!(minimax.deprecated);
    assert_eq!(minimax.canonical_name, "DEEPSEEK_API_KEY");
    assert_eq!(minimax.status, "configured");
    assert!(minimax
        .cleanup_hint
        .as_deref()
        .is_some_and(|hint| hint.contains("migrate this secret to DEEPSEEK_API_KEY")));
}

#[test]
fn live_lane_keys_are_not_deprecated_or_remove_migrate_targets() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _reasoning = EnvRestore::set("REASONING_API_KEY", "reasoning-secret");
    let _distill = EnvRestore::set("DISTILL_API_KEY", "distill-secret");

    let rows = collect_api_key_status_from_sources(
        HashSet::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );

    for key in ["REASONING_API_KEY", "DISTILL_API_KEY"] {
        let row = api_key_row(&rows, key);
        assert!(
            !row.deprecated,
            "live resolver input {key} is not deprecated"
        );
        assert_eq!(row.canonical_name, key);
        assert_eq!(row.status, "configured");
        let hint = row.cleanup_hint.as_deref().unwrap_or_default();
        for forbidden in ["deprecated", "migrate", "remove"] {
            assert!(
                !hint.contains(forbidden),
                "live resolver input {key} must not emit {forbidden:?} guidance: {hint}"
            );
        }
    }

    let reasoning = api_key_row(&rows, "REASONING_API_KEY");
    assert!(reasoning
        .cleanup_hint
        .as_deref()
        .is_some_and(|hint| hint.contains("accepted aliases/fallbacks")));
}

#[test]
fn unset_live_lane_keys_are_missing_not_deprecated() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _reasoning = EnvRestore::remove("REASONING_API_KEY");
    let _distill = EnvRestore::remove("DISTILL_API_KEY");
    let _zai = EnvRestore::remove("ZAI_API_KEY");
    let _bigmodel = EnvRestore::remove("BIGMODEL_API_KEY");

    let rows = collect_api_key_status_from_sources(
        HashSet::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );

    for key in ["REASONING_API_KEY", "DISTILL_API_KEY"] {
        let row = api_key_row(&rows, key);
        assert!(
            !row.deprecated,
            "live resolver input {key} is not deprecated"
        );
        assert_eq!(row.status, "missing");
        let hint = row.cleanup_hint.as_deref().unwrap_or_default();
        assert!(!hint.contains("deprecated"));
        assert!(!hint.contains("migrate"));
        assert!(!hint.contains("remove"));
    }
}

#[test]
fn rotation_members_configure_their_logical_provider_key() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let _voyage = EnvRestore::remove("VOYAGE_API_KEY");

    let rows = collect_api_key_status_from_sources(
        HashSet::from([
            "VOYAGE_API_KEY_1".to_string(),
            "VOYAGE_API_KEY_2".to_string(),
        ]),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([(
            "VOYAGE_API_KEY".to_string(),
            RotationSourceStatus {
                total_keys: 2,
                current_index: 1,
                strategy: "round_robin".to_string(),
                members: vec![
                    "VOYAGE_API_KEY_1".to_string(),
                    "VOYAGE_API_KEY_2".to_string(),
                ],
            },
        )]),
        &HashMap::new(),
        &HashMap::new(),
        None,
    );
    let voyage = api_key_row(&rows, "VOYAGE_API_KEY");

    assert_eq!(voyage.status, "configured");
    assert_eq!(voyage.source, "vault");
    assert_eq!(
        voyage.rotation.as_ref().map(|rotation| rotation.total_keys),
        Some(2)
    );
    assert_eq!(
        voyage
            .rotation
            .as_ref()
            .map(|rotation| rotation.configured_keys),
        Some(2)
    );
    assert_eq!(
        voyage
            .rotation
            .as_ref()
            .and_then(|rotation| rotation.healthy_keys),
        None
    );
    assert_eq!(
        voyage
            .rotation
            .as_ref()
            .map(|rotation| {
                rotation
                    .members
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        vec!["VOYAGE_API_KEY_1", "VOYAGE_API_KEY_2"]
    );

    let rotation_sources = HashMap::from([(
        "VOYAGE_API_KEY".to_string(),
        RotationSourceStatus {
            total_keys: 2,
            current_index: 1,
            strategy: "round_robin".to_string(),
            members: vec![
                "VOYAGE_API_KEY_1".to_string(),
                "VOYAGE_API_KEY_2".to_string(),
            ],
        },
    )]);
    let probed = ProviderRotationGroupProbe {
        logical_name: "VOYAGE_API_KEY".to_string(),
        total_keys: 2,
        configured_keys: 2,
        healthy_keys: 1,
        rate_limited_keys: 1,
        auth_failed_keys: 0,
        current_index: 1,
        strategy: "round_robin".to_string(),
        next_retry_at: None,
        keys: vec![
            ApiKeyRotationMemberStatus {
                name: "VOYAGE_API_KEY_1".to_string(),
                status: "ok".to_string(),
                message: Some("1024 dims".to_string()),
                last_probe_at: Some("2026-06-08T00:00:00Z".to_string()),
            },
            ApiKeyRotationMemberStatus {
                name: "VOYAGE_API_KEY_2".to_string(),
                status: "rate_limited".to_string(),
                message: Some("429".to_string()),
                last_probe_at: Some("2026-06-08T00:00:00Z".to_string()),
            },
        ],
    };
    let rotation_probes = HashMap::from([("VOYAGE_API_KEY".to_string(), &probed)]);
    let probed_rows = collect_api_key_status_from_sources(
        HashSet::from([
            "VOYAGE_API_KEY_1".to_string(),
            "VOYAGE_API_KEY_2".to_string(),
        ]),
        HashMap::new(),
        HashMap::new(),
        rotation_sources,
        &HashMap::new(),
        &rotation_probes,
        None,
    );
    let probed_voyage = api_key_row(&probed_rows, "VOYAGE_API_KEY");
    let rotation = probed_voyage.rotation.as_ref().expect("rotation");
    assert_eq!(rotation.healthy_keys, Some(1));
    assert_eq!(rotation.rate_limited_keys, 1);
    assert_eq!(rotation.members[1].status, "rate_limited");
}

// tachi#1287 fix 1: the health-probe seam (`probes::run_provider_probe_report`)
// used to discard `MaterializeReport.skipped_aliases` on the `Ok` branch — a
// skip was only visible in tracing output, never in the probe report itself
// (which is what `status doctor`/health snapshots actually read). Assert the
// conversion helper surfaces it as a queryable `ProviderProbeResult`, not just
// a log line.
#[test]
fn skipped_alias_surfaces_as_a_probe_result_not_only_a_log_line() {
    let report = tachi_llm::MaterializeReport {
        skipped_aliases: vec![(
            "OPENAI_API_KEY".to_string(),
            "Config key 'OPENAI_API_KEY' references Vault alias 'MISSING_ALIAS' but the secret is missing or Vault is locked.".to_string(),
        )],
        ..Default::default()
    };

    let probe = super::probes::skipped_alias_probe_result(&report)
        .expect("a non-empty skipped_aliases must surface as a probe result");

    assert_eq!(probe.name, "provider_secret_materialization");
    assert_eq!(probe.status, "degraded");
    let message = probe.message.expect("probe message present");
    assert!(message.contains("OPENAI_API_KEY"));
    assert!(message.contains("no last-known-good provider pool retained"));
    assert!(!message.contains("MISSING_ALIAS"));
    assert!(message.contains("skipped during materialization"));
}

#[test]
fn materialization_failure_surfaces_in_the_persisted_probe_report() {
    let probe =
        super::probes::materialization_probe_result(Err("Vault DB schema is corrupt".to_string()))
            .expect("materialization errors must surface as a probe result");
    assert_eq!(probe.name, "provider_secret_materialization");
    assert_eq!(probe.status, "failed");
    assert!(probe
        .message
        .as_deref()
        .unwrap_or_default()
        .contains("Vault DB schema is corrupt"));
}

#[test]
fn skipped_alias_probe_aggregate_distinguishes_retained_without_raw_reasons() {
    let report = tachi_llm::MaterializeReport {
        skipped_aliases: vec![
            (
                "VOYAGE_API_KEY".to_string(),
                "RAW_ALIAS_TARGET_ONE VALUE_SENTINEL_ONE".to_string(),
            ),
            (
                "OPENAI_API_KEY".to_string(),
                "RAW_ALIAS_TARGET_TWO VALUE_SENTINEL_TWO".to_string(),
            ),
        ],
        retained_from_last_known_good: vec!["VOYAGE_API_KEY".to_string()],
        ..Default::default()
    };

    let probe = super::probes::skipped_alias_probe_result(&report)
        .expect("skipped aliases must produce a degraded aggregate");
    let message = probe.message.expect("probe message present");

    assert!(message.contains("VOYAGE_API_KEY: retained last-known-good provider pool"));
    assert!(message.contains("OPENAI_API_KEY: no last-known-good provider pool retained"));
    for sentinel in [
        "RAW_ALIAS_TARGET_ONE",
        "VALUE_SENTINEL_ONE",
        "RAW_ALIAS_TARGET_TWO",
        "VALUE_SENTINEL_TWO",
    ] {
        assert!(
            !message.contains(sentinel),
            "aggregate leaked {sentinel}: {message}"
        );
    }
}

#[test]
fn skipped_alias_probe_preserves_typed_integrity_class() {
    let mut report = tachi_llm::MaterializeReport {
        skipped_aliases: vec![(
            "SILICONFLOW_API_KEY".to_string(),
            "RAW_ALIAS_TARGET VALUE_SENTINEL".to_string(),
        )],
        ..Default::default()
    };
    report.set_skip_class(
        "SILICONFLOW_API_KEY",
        tachi_llm::AliasSkipClass::ListedUnusableAuthFailed,
    );

    let probe = super::probes::skipped_alias_probe_result(&report)
        .expect("listed integrity skip must produce a degraded probe");
    let message = probe.message.expect("probe message present");

    assert!(message.contains("SILICONFLOW_API_KEY"), "{message}");
    assert!(message.contains("auth_failed"), "{message}");
    assert!(
        !message.contains("absent from a readable Vault"),
        "{message}"
    );
    assert!(!message.contains("RAW_ALIAS_TARGET"), "{message}");
    assert!(!message.contains("VALUE_SENTINEL"), "{message}");
}

#[test]
fn no_skipped_aliases_yields_no_probe_result() {
    let report = tachi_llm::MaterializeReport::default();
    assert!(super::probes::skipped_alias_probe_result(&report).is_none());
}

#[test]
fn provider_probe_cache_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let global_db = dir.path().join("global").join("memory.db");
    let other_global_db = dir.path().join("other").join("memory.db");
    let cache = write_provider_probe_cache_report(
        dir.path(),
        &global_db,
        ProviderProbeReport {
            probes: vec![ProviderProbeResult {
                name: "voyage_embed".to_string(),
                status: "ok".to_string(),
                message: Some("1024 dims".to_string()),
            }],
            rotation_groups: vec![ProviderRotationGroupProbe {
                logical_name: "VOYAGE_API_KEY".to_string(),
                total_keys: 2,
                configured_keys: 2,
                healthy_keys: 1,
                rate_limited_keys: 1,
                auth_failed_keys: 0,
                current_index: 1,
                strategy: "round_robin".to_string(),
                next_retry_at: None,
                keys: vec![
                    ApiKeyRotationMemberStatus {
                        name: "VOYAGE_API_KEY_1".to_string(),
                        status: "ok".to_string(),
                        message: Some("1024 dims".to_string()),
                        last_probe_at: Some("2026-06-08T00:00:00Z".to_string()),
                    },
                    ApiKeyRotationMemberStatus {
                        name: "VOYAGE_API_KEY_2".to_string(),
                        status: "rate_limited".to_string(),
                        message: Some("429".to_string()),
                        last_probe_at: Some("2026-06-08T00:00:00Z".to_string()),
                    },
                ],
            }],
        },
    )
    .expect("write cache");

    assert!(
        read_provider_probe_cache(dir.path(), &other_global_db).is_none(),
        "probe cache must be scoped by global DB"
    );
    let loaded = read_provider_probe_cache(dir.path(), &global_db).expect("read cache");
    assert_eq!(loaded.last_probe_at, cache.last_probe_at);
    assert_eq!(loaded.ttl_seconds, 24 * 60 * 60);
    assert!(!loaded.is_stale());
    assert_eq!(loaded.probes.len(), 1);
    assert_eq!(loaded.probes[0].status, "ok");
    assert_eq!(loaded.rotation_groups.len(), 1);
    assert_eq!(loaded.rotation_groups[0].logical_name, "VOYAGE_API_KEY");
    assert_eq!(loaded.rotation_groups[0].healthy_keys, 1);
    assert_eq!(loaded.rotation_groups[0].rate_limited_keys, 1);
    assert_eq!(loaded.rotation_groups[0].keys[1].status, "rate_limited");
}

#[test]
fn provider_probe_client_loads_target_db_key_health() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _persist = EnvRestore::set("TACHI_TEST_DISABLE_PROVIDER_KEY_HEALTH_PERSIST", "0");
    let temp = tempfile::tempdir().expect("temp vault db");
    let db_path = temp.path().join("global.db");
    const KEY: &str = "TACHI_TEST_ONLY_API_KEY_PROBE_HEALTH";

    let writer = tachi_llm::LlmClient::new_with_vault_db(Some(&db_path))
        .expect("writer client should initialize");
    writer
        .record_provider_key_result_blocking(
            KEY,
            KEY,
            Some(401),
            None,
            None,
            Some("forced auth failure"),
        )
        .expect("persist fixture health before the probe loads it");

    let probe = super::probes::probe_llm_client_for_tests(&db_path)
        .expect("probe client should initialize");
    probe.set_provider_secret_pool(
        KEY,
        vec![tachi_llm::ProviderSecret {
            key_id: KEY.to_string(),
            value: "secret".to_string(),
        }],
    );

    assert_eq!(
        probe.provider_key_id_for_tests(&[KEY]),
        None,
        "provider probes must honor fresh auth_failed health from the target global DB"
    );
}

#[test]
fn model_lanes_reports_default_voyage_rerank_provider() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _provider = EnvRestore::set(tachi_llm::RERANK_PROVIDER_ENV, "");
    // Empty string is treated as unset by RerankProviderKind::parse → voyage.
    // Also clear any leftover local endpoint so the lane shape stays default.
    let _endpoint = EnvRestore::remove(tachi_llm::RERANK_LOCAL_ENDPOINT_ENV);
    let _rerank_model = EnvRestore::remove(tachi_llm::VOYAGE_RERANK_MODEL_ENV);
    // EnvRestore with empty string still sets the var; remove for true default.
    std::env::remove_var(tachi_llm::RERANK_PROVIDER_ENV);

    let lanes = model_lanes_json();
    assert_eq!(lanes["rerank"]["provider"], json!("voyage"));
    assert_eq!(lanes["rerank"]["model"], json!("rerank-3"));
    assert_eq!(
        lanes["recall_rerank_cache"]["rerank_provider"],
        json!("voyage")
    );

    let _override = EnvRestore::set(tachi_llm::VOYAGE_RERANK_MODEL_ENV, "rerank-3-lite");
    let overridden = model_lanes_json();
    assert_eq!(overridden["rerank"]["model"], json!("rerank-3-lite"));
}

#[test]
fn model_lanes_reports_configured_local_rerank_provider() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _provider = EnvRestore::set(tachi_llm::RERANK_PROVIDER_ENV, "local");
    let _endpoint = EnvRestore::set(
        tachi_llm::RERANK_LOCAL_ENDPOINT_ENV,
        "http://127.0.0.1:9/rerank",
    );

    let lanes = model_lanes_json();
    assert_eq!(lanes["rerank"]["provider"], json!("local"));
    assert_eq!(
        lanes["rerank"]["local_endpoint"],
        json!("http://127.0.0.1:9/rerank")
    );
    assert_eq!(
        lanes["recall_rerank_cache"]["rerank_provider"],
        json!("local")
    );
    assert!(lanes["rerank"]["model"].is_null());
}

#[test]
fn model_lanes_distinguish_api_only_distill_from_cli_first_reasoning() {
    let lanes = model_lanes_json();

    assert_eq!(
        lanes["distill"]["provider"],
        json!(
            "openai-compatible API only; FOUNDRY_DISTILL_BACKEND=claude_cli is a legacy selector (no Claude subprocess)"
        )
    );
    assert_eq!(
        lanes["reasoning"]["provider"],
        json!("claude-cli-first, openai-compatible fallback")
    );
}

// ─── model lanes are a projection, not a mirror (tachi#1681 D7 PR-B, item 3) ──

/// The mirror-is-dead discriminator. A hand-maintained JSON copy would keep
/// reporting the compiled-in default no matter what the env chain resolved;
/// the projection cannot.
#[test]
fn model_lanes_report_the_resolved_extract_lane_not_a_hardcoded_literal() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _model = EnvRestore::set("EXTRACT_MODEL", "Qwen/Qwen3.5-480B-status-projection");
    let _base = EnvRestore::set("EXTRACT_BASE_URL", "https://status-projection.test/v1/chat");

    let lanes = model_lanes_json();

    assert_eq!(
        lanes["extract"]["model"],
        json!("Qwen/Qwen3.5-480B-status-projection"),
        "status must report the model the env chain actually resolved"
    );
    assert_eq!(
        lanes["extract"]["endpoint"],
        json!("https://status-projection.test/v1/chat")
    );
    assert_eq!(
        lanes["extract"]["catalog_source"],
        json!("env"),
        "and say where that came from"
    );
    assert_eq!(lanes["extract"]["deployment_id"], json!("env:extract"));
    assert_eq!(
        lanes["extract"]["keys"],
        json!(["EXTRACT_API_KEY", "SILICONFLOW_API_KEY"]),
        "the key precedence chain keeps the shape its consumers read"
    );
}

/// Status and catalog are one derivation, so they cannot disagree — and, per
/// the module doc's "which config" section, that derivation must be the
/// *running client's* config, not a fresh read of ambient env. The prior
/// revision of this test called `ProviderRuntimeConfig::from_env()` for both
/// the catalog import and (transitively, through the env-reading
/// `model_lanes_json()`) the status side, so the two calls could only ever
/// agree tautologically: it would have stayed green even if status had kept
/// reading env after a daemon's client was built from an injected config.
///
/// This version builds the config the way `server_running_injected_config()`
/// does in `provider_config.rs`'s tests — a `ProviderRuntimeConfig` literal,
/// not `from_env()` — and poisons the ambient `EXTRACT_*` env on top of it,
/// mirroring `provider_config`'s
/// `the_import_projects_the_running_client_not_the_ambient_environment`. The
/// import side takes the injected config explicitly (as production does, via
/// `LlmClient::runtime_config()`); the status side goes through
/// `model_lanes_json_for_running_client(&client)`, the same production entry
/// point `status_ops::runtime` calls with `server.llm.runtime_config()`. If
/// status ever regresses to reading env instead, `extract`'s reported model
/// and endpoint would flip to the poisoned ambient values and the divergence
/// assertion below would catch it — proving status follows the running
/// client, not the environment.
#[test]
fn model_lane_status_equals_the_catalog_rows_the_running_client_imports() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _ambient_model = EnvRestore::set("EXTRACT_MODEL", "__ambient-must-not-be-reported");
    let _ambient_base = EnvRestore::set("EXTRACT_BASE_URL", "https://ambient.test/v1");

    let config = tachi_llm::ProviderRuntimeConfig {
        extract: tachi_llm::llm::ChatLaneConfig {
            base_url: "https://injected-extract.test/v1/chat/completions".to_string(),
            model: "injected/extract-model".to_string(),
            api_key_envs: vec!["EXTRACT_API_KEY", "SILICONFLOW_API_KEY"],
        },
        summary: tachi_llm::llm::ChatLaneConfig {
            base_url: "https://injected-summary.test/v1/chat/completions".to_string(),
            model: "injected/summary-model".to_string(),
            api_key_envs: vec!["SUMMARY_API_KEY"],
        },
        reasoning: tachi_llm::llm::ChatLaneConfig {
            base_url: "https://injected-reasoning.test/v1/chat/completions".to_string(),
            model: "injected/reasoning-model".to_string(),
            api_key_envs: vec!["REASONING_API_KEY"],
        },
        distill: tachi_llm::llm::ChatLaneConfig {
            base_url: "https://injected-distill.test/v1/chat/completions".to_string(),
            model: "injected/distill-model".to_string(),
            api_key_envs: vec!["DISTILL_API_KEY"],
        },
        rerank: tachi_llm::RerankConfig {
            provider: tachi_llm::RerankProviderKind::Voyage,
            local_endpoint: None,
        },
    };
    let _embedding_model = EnvRestore::remove(tachi_llm::EMBEDDING_MODEL_ENV);
    let _embedding_dimension = EnvRestore::remove(tachi_llm::EMBEDDING_DIMENSION_ENV);
    let embedding = tachi_llm::EmbeddingConfig::from_env().expect("embedding config resolves");
    let observed_at = memcore::db::now_utc_iso();
    // Open through the real store front door, not a bare `Connection` +
    // `init_schema`: `MemoryStore::open_in_memory` registers the `simple` FTS
    // tokenizer auto-extension before the schema (which creates FTS tables
    // that depend on it) runs. A raw connection skips that registration and
    // panics with "no such tokenizer: simple" the moment schema init tries to
    // create those tables.
    let store = memcore::MemoryStore::open_in_memory().expect("in-memory store");
    let conn = store.connection();
    tachi_llm::import_env_chat_lanes(conn, &config, &observed_at).expect("import succeeds");
    // The embedding lane is imported into the same store and compared the same
    // way. Comparing only the four chat lanes left the embedding half of the
    // projection — the one carrying the dimension declaration the #1681 D3
    // escape hatch turns on — free to drift out of the status surface unseen.
    tachi_llm::import_env_embedding_lane(
        conn,
        &embedding,
        &tachi_llm::voyage_embeddings_endpoint(),
        &observed_at,
    )
    .expect("embedding import succeeds");

    let stored = memcore::db::model_catalog::list_model_deployments_by_source(
        conn,
        memcore::catalog::CatalogSource::Env,
    )
    .expect("rows read");
    assert_eq!(stored.len(), 5, "four chat lanes plus the embedding lane");

    let client = tachi_llm::LlmClient::new_with_config(config.clone(), None).unwrap();
    let lanes = model_lanes_json_for_running_client(&client);
    assert_eq!(
        lanes["extract"]["model"],
        json!("injected/extract-model"),
        "status must report the running client's model, not the poisoned ambient EXTRACT_MODEL"
    );
    assert_eq!(
        lanes["extract"]["endpoint"],
        json!("https://injected-extract.test/v1/chat/completions"),
        "status must report the running client's endpoint, not the poisoned ambient \
         EXTRACT_BASE_URL"
    );
    for lane in ["extract", "summary", "reasoning", "distill"] {
        let row = stored
            .iter()
            .find(|row| row.deployment_id == format!("env:{lane}"))
            .unwrap_or_else(|| panic!("catalog is missing lane {lane}"));

        assert_eq!(
            lanes[lane]["model"],
            json!(row.provider_model_id),
            "lane {lane}: status and catalog must report the same model"
        );
        assert_eq!(
            lanes[lane]["endpoint"],
            json!(row.endpoint_ref),
            "lane {lane}: status and catalog must report the same endpoint"
        );
        assert_eq!(
            lanes[lane]["deployment_id"],
            json!(row.deployment_id),
            "lane {lane}: status must name the catalog row it is projecting"
        );
        assert_eq!(
            lanes[lane]["provider_account_ref"],
            json!(row.provider_account_id),
            "lane {lane}: status and catalog must agree on the account handle"
        );
    }

    let embedding_row = stored
        .iter()
        .find(|row| row.deployment_id == "env:embedding")
        .expect("catalog is missing the embedding lane");
    assert_eq!(
        lanes["embedding"]["model"],
        json!(embedding_row.provider_model_id),
        "the embedding lane's model must be the one the catalog recorded"
    );
    assert_eq!(
        lanes["embedding"]["endpoint"],
        json!(embedding_row.endpoint_ref),
        "and the endpoint a request actually uses"
    );
    assert_eq!(
        lanes["embedding"]["deployment_id"],
        json!(embedding_row.deployment_id)
    );
    assert_eq!(
        lanes["embedding"]["provider_account_ref"],
        json!(embedding_row.provider_account_id)
    );
    assert_eq!(
        lanes["embedding"]["catalog_source"],
        json!(embedding_row.catalog_source.as_str())
    );
    assert_eq!(
        lanes["embedding"]["expected_dimension"],
        json!(
            embedding_row
                .capabilities
                .embeddings
                .as_ref()
                .expect("the embedding row declares a dimension")
                .dimension
        ),
        "the width status reports and the width the catalog declares are one value"
    );
}

#[test]
fn model_lanes_report_a_deliberate_embedding_swap_as_an_override() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _model = EnvRestore::set(tachi_llm::EMBEDDING_MODEL_ENV, "voyage-3-large");
    let stored_width = tachi_llm::STORED_INDEX_DIMENSION.to_string();
    let _dimension = EnvRestore::set(tachi_llm::EMBEDDING_DIMENSION_ENV, &stored_width);

    let lanes = model_lanes_json();
    assert_eq!(lanes["embedding"]["model"], json!("voyage-3-large"));
    assert_eq!(lanes["embedding"]["model_source"], json!("env_override"));
    assert_eq!(
        lanes["embedding"]["expected_dimension"],
        json!(tachi_llm::STORED_INDEX_DIMENSION)
    );
    assert_eq!(
        lanes["embedding"]["deployment_id"],
        json!("env:embedding"),
        "the embedding lane is a catalog row like any other"
    );
    assert!(
        lanes["embedding"]["config_error"].is_null(),
        "a valid same-width swap is not an error"
    );
}

#[test]
fn model_lanes_report_a_refused_embedding_config_instead_of_a_plausible_model() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _model = EnvRestore::set(tachi_llm::EMBEDDING_MODEL_ENV, "some-2048-dim-model");
    let _dimension = EnvRestore::set(tachi_llm::EMBEDDING_DIMENSION_ENV, "2048");

    let lanes = model_lanes_json();
    assert!(
        lanes["embedding"]["config_error"]
            .as_str()
            .is_some_and(|err| err.contains("2048")),
        "a refused embedding configuration must surface as an error: {}",
        lanes["embedding"]
    );
    assert!(
        lanes["embedding"]["model"].is_null(),
        "status must not report a model it refused to configure — that is the mirror's habit \
         this projection exists to end"
    );
}

#[test]
fn model_lanes_report_the_embedding_default_against_the_stored_index_width() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _model = EnvRestore::remove(tachi_llm::EMBEDDING_MODEL_ENV);
    let _dimension = EnvRestore::remove(tachi_llm::EMBEDDING_DIMENSION_ENV);

    let lanes = model_lanes_json();
    assert_eq!(lanes["embedding"]["model"], json!("voyage-4"));
    assert_eq!(lanes["embedding"]["model_source"], json!("default"));
    assert_eq!(
        lanes["embedding"]["expected_dimension"], lanes["embedding"]["stored_index_dimension"],
        "an operator has to be able to see both numbers and that they agree"
    );
}

#[test]
fn rotation_status_honors_a_far_future_cooldown_outside_jiffs_range() {
    // astra round 3, finding 1: a persisted deadline like 9999-12-31 cannot
    // become a jiff instant; reading it through an instant conversion would
    // silently report the key healthy. The civil ordering key must classify
    // it as rate_limited, agreeing with provider doctor on the same row.
    use super::rotation::{build_rotation_status, RotationSourceStatus};
    use memcore::vault::VaultKeyHealth;
    use std::collections::HashMap;

    let source = RotationSourceStatus {
        total_keys: 1,
        current_index: 0,
        strategy: "round_robin".to_string(),
        members: vec!["PROVIDER_API_KEY_1".to_string()],
    };
    let health = HashMap::from([(
        "PROVIDER_API_KEY_1".to_string(),
        VaultKeyHealth {
            status: "rate_limited".to_string(),
            cooldown_until: Some("9999-12-31T23:59:59Z".to_string()),
            ..VaultKeyHealth::default()
        },
    )]);
    let status = build_rotation_status(
        &source,
        None,
        Some(&health),
        jiff::Timestamp::from_str("2026-11-18T00:00:00Z").unwrap(),
    );
    assert_eq!(status.rate_limited_keys, 1, "status: {status:?}");
    assert_eq!(status.healthy_keys, Some(0), "status: {status:?}");
}
