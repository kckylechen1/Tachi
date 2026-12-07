use super::*;

#[tokio::test]
#[allow(clippy::await_holding_lock)] // reason=Keep the process-wide same-name provider override stable across awaited Vault lock and unlock; expires=2027-03-07; owner=kckylechen1
async fn manual_lock_pauses_the_vault_bound_provider_even_with_a_same_named_env_key() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _env = crate::test_support::EnvRestore::set("ZHIPUAI_API_KEY", "env-secret");
    let server = make_server();
    assert_eq!(
        server
            .llm
            .provider_secret_for_tests(&["ZHIPUAI_API_KEY"])
            .as_deref(),
        Some("env-secret"),
        "an independently configured client can use its environment"
    );

    server
        .seed_vault("env-fallback-password")
        .expect("seed unlocked vault");
    server
        .seed_vault_secret(VaultSecretFixture {
            name: "ZHIPUAI_API_KEY".to_string(),
            value: "vault-secret".to_string(),
            secret_type: "api_key".to_string(),
            description: "env fallback test".to_string(),
            allowed_agents: None,
        })
        .expect("seed secret");
    server
        .refresh_llm_provider_secrets_from_vault()
        .expect("publish fixture credential");

    assert_eq!(
        server
            .llm
            .provider_secret_for_tests(&["ZHIPUAI_API_KEY"])
            .as_deref(),
        Some("vault-secret")
    );

    server
        .vault_lock()
        .await
        .expect("vault_lock should succeed");

    assert!(server
        .llm
        .provider_secret_for_tests(&["ZHIPUAI_API_KEY"])
        .is_none());
    server
        .vault_unlock(Parameters(VaultUnlockParams {
            password: "env-fallback-password".to_owned(),
            password_fifo_path: None,
            use_keychain: false,
        }))
        .await
        .expect("explicit unlock resumes provider");
    assert_eq!(
        server
            .llm
            .provider_secret_for_tests(&["ZHIPUAI_API_KEY"])
            .as_deref(),
        Some("vault-secret")
    );
}

/// #1680/D3 default-deny discriminator (positive contract): a synthetic
/// `*_API_KEY` name with no `API_KEY_DEFS` entry under any `KeyClass` must
/// never reach the LLM provider cache via Vault materialization — even
/// though Vault pool loading itself is registry-blind
/// (`vault_ops::access::load_unlocked_api_key_secret_pools` admits any
/// standalone `*_API_KEY` entry). This pins
/// `provider_config::filter_model_provider_pools`'s compile-time allowlist
/// semantics as a permanent, positive guarantee: a future change that
/// quietly widened the seam back to "admit everything" (the exact
/// pre-#1680 behavior `vault_lock_preserves_env_provider_fallback` used to
/// incidentally depend on) fails loudly here instead of only being caught
/// by the absence of a warning.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // serializes process-wide env across async vault setup
async fn vault_set_of_unregistered_synthetic_key_never_materializes_into_provider_cache() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let server = make_server();

    server
        .seed_vault("default-deny-password")
        .expect("seed unlocked vault");
    server
        .seed_vault_secret(VaultSecretFixture {
            name: "TACHI_UNREGISTERED_SYNTHETIC_API_KEY".to_string(),
            value: "should-never-materialize".to_string(),
            secret_type: "api_key".to_string(),
            description: "default-deny discriminator: absent from API_KEY_DEFS".to_string(),
            allowed_agents: None,
        })
        .expect("seed secret");
    server
        .refresh_llm_provider_secrets_from_vault()
        .expect("publish fixture credential");

    assert!(
        server
            .llm
            .provider_secret_for_tests(&["TACHI_UNREGISTERED_SYNTHETIC_API_KEY"])
            .is_none(),
        "an unregistered *_API_KEY name must never reach the LLM provider cache \
         (default-deny: only KeyClass::ModelApi-registered names are admitted)"
    );
}
