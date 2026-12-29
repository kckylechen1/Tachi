//! The single operator-enrolled ReiClaw Responses route and its Vault authority.

use memcore::catalog::alias_plan::{
    alias_plan_digest, AliasAction, AliasPlanBindings, AliasRevisionBinding, BoundAliasPlan,
    DeploymentRevisionBinding,
};
use memcore::catalog::alias_policy::alias_set_policy_revision;
use memcore::catalog::{
    CatalogSource, DeploymentCapabilities, NewModelDeployment, PricingSnapshot, ProtocolKind,
    ALIAS_STATUS_ACTIVE,
};
use memcore::db::model_catalog::{
    get_model_alias, get_model_deployment, get_pricing_snapshot, list_model_alias_bindings,
    list_model_aliases, upsert_model_deployment, upsert_pricing_snapshot,
};
use memcore::store::model_alias_plan::apply_model_alias_plan_in_transaction;
use memcore::vault::accounts::{AccountClass, AuthMode, CustodyKind, ACCOUNT_STATUS_ACTIVE};
use memcore::MemoryStore;
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};

pub(super) const ALIAS: &str = "openai.default";
pub(super) const ENDPOINT: &str = "https://api.openai.com/v1/responses";
const DEPLOYMENT: &str = "reiclaw:openai-responses";
const DEFAULT_AGENT: &str = "default";
const DEFAULT_PURPOSE: &str = "chat";
const CONSUMER: &str = "reiclaw";
const RECIPIENT: &str = "api.openai.com";
const PROVIDER: &str = "openai";
type ResultBox<T> = Result<T, Box<dyn std::error::Error>>;

fn default_grant_agent() -> String {
    DEFAULT_AGENT.to_string()
}

fn default_grant_purpose() -> String {
    DEFAULT_PURPOSE.to_string()
}

fn deployment_id_for_alias(alias: &str) -> String {
    if alias == ALIAS {
        DEPLOYMENT.to_string()
    } else {
        format!("{DEPLOYMENT}:{alias}")
    }
}

fn valid_alias_name(alias: &str) -> bool {
    let Some(suffix) = alias.strip_prefix("openai.") else {
        return false;
    };
    !suffix.is_empty()
        && alias.len() <= 128
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_scope_token(token: &str, allow_wildcard: bool) -> bool {
    if allow_wildcard && token == "*" {
        return true;
    }
    !token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolveError {
    Denied,
    Unavailable(String),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InferenceProfile {
    pub(super) alias: String,
    pub(super) model: String,
    pub(super) context_tokens: u32,
    pub(super) pricing_revision: String,
    pub(super) alias_revision: i64,
    pub(super) deployment_revision: i64,
    pub(super) prompt_micros_per_mtok: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cached_prompt_micros_per_mtok: Option<u64>,
    pub(super) completion_micros_per_mtok: u64,
    account_revision: i64,
    custody_revision: i64,
    #[serde(skip_serializing)]
    grant: Grant,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    consumer: String,
    recipient: String,
    account_id: String,
    auth_ref: String,
    #[serde(default = "default_grant_agent")]
    agent: String,
    #[serde(default = "default_grant_purpose")]
    purpose: String,
}

impl Grant {
    fn permits(&self, agent: &str, purpose: &str) -> bool {
        (self.agent == "*" || self.agent == agent)
            && (self.purpose == "*" || self.purpose == purpose)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitPrices {
    prompt_micros_per_mtok: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_prompt_micros_per_mtok: Option<u64>,
    completion_micros_per_mtok: u64,
}

impl UnitPrices {
    fn validate(&self) -> ResultBox<()> {
        if self.prompt_micros_per_mtok == 0 || self.completion_micros_per_mtok == 0 {
            return Err("Both OpenAI unit prices must be positive".into());
        }
        if self
            .cached_prompt_micros_per_mtok
            .is_some_and(|rate| rate > self.prompt_micros_per_mtok)
        {
            return Err("Cached input price exceeds the prompt price".into());
        }
        Ok(())
    }
}

fn account_authority(
    conn: &Connection,
    account_id: &str,
) -> ResultBox<(
    memcore::vault::accounts::ProviderAccount,
    memcore::vault::accounts::CustodyResolution,
)> {
    let account = memcore::db::get_provider_account(conn, account_id)?
        .ok_or("Provider account is missing")?;
    if account.provider_kind != PROVIDER
        || account.account_class != AccountClass::ModelApi
        || account.auth_mode != AuthMode::ApiKeyPool
        || account.status != ACCOUNT_STATUS_ACTIVE
        || account.credential_policy_ref.is_some()
    {
        return Err("Account is not available for OpenAI API-key inference".into());
    }
    let auth_ref = account
        .auth_ref
        .as_deref()
        .ok_or("Account has no credential reference")?;
    let custody = memcore::db::resolve_auth_ref(conn, auth_ref)?.ok_or("Credential is missing")?;
    let target = &custody.custody_target;
    if custody.account_id != account.account_id
        || crate::provider_config::key_registry::provider_kind_for_env_name(target)
            != Some(PROVIDER)
        || crate::vault_ops::is_lane_slot_secret_name(target)
    {
        return Err("Credential does not belong to the selected OpenAI account".into());
    }
    let rotation = memcore::db::vault_get_rotation(conn, target)?;
    if rotation.is_some() != (custody.custody_kind == CustodyKind::VaultRotationPool) {
        return Err("Credential no longer matches its registered custody kind".into());
    }
    Ok((account, custody))
}

fn pilot_capabilities() -> DeploymentCapabilities {
    DeploymentCapabilities {
        chat: true,
        streaming: true,
        tools: true,
        ..Default::default()
    }
}

fn required_capabilities() -> serde_json::Value {
    serde_json::json!({"chat": true, "streaming": true, "tools": true})
}

fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
fn read_profile(conn: &Connection) -> ResultBox<(InferenceProfile, String)> {
    read_profile_for_alias(conn, ALIAS)
}

fn read_profile_for_alias(
    conn: &Connection,
    alias_name: &str,
) -> ResultBox<(InferenceProfile, String)> {
    if !valid_alias_name(alias_name) {
        return Err("Inference alias is not valid".into());
    }
    let deployment_id = deployment_id_for_alias(alias_name);
    let alias =
        get_model_alias(conn, alias_name)?.ok_or("Inference alias has not been provisioned")?;
    let grant: Grant = serde_json::from_str(&alias.constraints)?;
    if alias.status != ALIAS_STATUS_ACTIVE
        || grant.consumer != CONSUMER
        || grant.recipient != RECIPIENT
        || !valid_scope_token(&grant.agent, true)
        || !valid_scope_token(&grant.purpose, true)
        || serde_json::from_str::<serde_json::Value>(&alias.required_capabilities)?
            != required_capabilities()
    {
        return Err("Inference alias is not authorized".into());
    }
    let bindings = list_model_alias_bindings(conn)?;
    let mut active = bindings
        .iter()
        .filter(|b| b.alias_name == alias_name && !b.retired);
    if active.next().map(|b| b.deployment_id.as_str()) != Some(deployment_id.as_str())
        || active.next().is_some()
    {
        return Err("Inference requires exactly one enrolled deployment".into());
    }
    let deployment = get_model_deployment(conn, &deployment_id)?
        .ok_or("Deployment is missing")?
        .into_authoritative_at(&jiff::Timestamp::now().to_string())
        .map_err(|e| e.to_string())?
        .into_inner();
    if deployment.catalog_source != CatalogSource::Manual
        || deployment.protocol_kind != ProtocolKind::OpenAiResponses
        || deployment.endpoint_ref.as_deref() != Some(ENDPOINT)
        || deployment.provider_account_id != grant.account_id
        || !valid_model(&deployment.provider_model_id)
        || deployment.capabilities != pilot_capabilities()
        || deployment.max_output.is_some()
        || deployment.data_policy.is_some()
        || deployment.region.is_some()
    {
        return Err("Deployment does not match the enrolled Responses profile".into());
    }
    if let Some(health) =
        memcore::db::model_catalog::get_model_deployment_health(conn, &deployment_id)?
    {
        use memcore::catalog::health::{
            DEPLOYMENT_HEALTH_STATE_COOLDOWN, DEPLOYMENT_HEALTH_STATE_OK,
        };
        let available = match health.state.as_str() {
            DEPLOYMENT_HEALTH_STATE_OK => true,
            DEPLOYMENT_HEALTH_STATE_COOLDOWN => health
                .cooldown_until
                .as_deref()
                .and_then(|date| date.parse::<jiff::Timestamp>().ok())
                .is_some_and(|until| until <= jiff::Timestamp::now()),
            _ => false,
        };
        if !available {
            return Err("Deployment is unavailable".into());
        }
    }
    let (account, custody) = account_authority(conn, &grant.account_id)?;
    if account.auth_ref.as_deref() != Some(grant.auth_ref.as_str()) {
        return Err("Enrolled credential reference has changed".into());
    }
    let snapshot = deployment
        .pricing_snapshot_ref
        .as_deref()
        .ok_or("Deployment has no unit prices")?;
    let prices = get_pricing_snapshot(conn, snapshot)?.ok_or("Price snapshot is missing")?;
    if prices.provider_kind() != PROVIDER {
        return Err("Invalid OpenAI price sheet".into());
    }
    let prices: UnitPrices = serde_json::from_value(prices.pricing_data().clone())?;
    prices.validate()?;
    Ok((
        InferenceProfile {
            alias: alias_name.into(),
            model: deployment.provider_model_id,
            context_tokens: deployment
                .context_window
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or("Missing verified model context limit")?,
            pricing_revision: snapshot.into(),
            alias_revision: alias.revision,
            deployment_revision: deployment.revision,
            prompt_micros_per_mtok: prices.prompt_micros_per_mtok,
            cached_prompt_micros_per_mtok: prices.cached_prompt_micros_per_mtok,
            completion_micros_per_mtok: prices.completion_micros_per_mtok,
            account_revision: account.revision,
            custody_revision: custody.revision,
            grant,
        },
        custody.custody_target,
    ))
}

#[cfg(test)]
pub(super) fn resolve(store: &MemoryStore) -> Result<InferenceProfile, String> {
    let snapshot = store
        .connection()
        .unchecked_transaction()
        .map_err(|e| e.to_string())?;
    read_profile(&snapshot)
        .map(|(profile, _)| profile)
        .map_err(|e| e.to_string())
}

pub(super) fn resolve_scoped(
    store: &MemoryStore,
    alias: &str,
    agent: &str,
    purpose: &str,
) -> Result<InferenceProfile, ResolveError> {
    if !valid_alias_name(alias) {
        return Err(ResolveError::Denied);
    }
    let snapshot = store
        .connection()
        .unchecked_transaction()
        .map_err(|e| ResolveError::Unavailable(e.to_string()))?;
    if get_model_alias(&snapshot, alias)
        .map_err(|e| ResolveError::Unavailable(e.to_string()))?
        .is_none()
    {
        return Err(ResolveError::Denied);
    }
    let (profile, _) = read_profile_for_alias(&snapshot, alias)
        .map_err(|e| ResolveError::Unavailable(e.to_string()))?;
    if !profile.grant.permits(agent, purpose) {
        return Err(ResolveError::Denied);
    }
    Ok(profile)
}

pub(super) fn list_routes(store: &MemoryStore) -> Vec<serde_json::Value> {
    let Ok(snapshot) = store.connection().unchecked_transaction() else {
        return Vec::new();
    };
    let Ok(aliases) = list_model_aliases(&snapshot) else {
        return Vec::new();
    };
    let mut routes = Vec::new();
    for alias in aliases {
        if alias.status != ALIAS_STATUS_ACTIVE || !valid_alias_name(&alias.alias_name) {
            continue;
        }
        let Ok(grant) = serde_json::from_str::<Grant>(&alias.constraints) else {
            continue;
        };
        if grant.consumer == CONSUMER
            && grant.recipient == RECIPIENT
            && valid_scope_token(&grant.agent, true)
            && valid_scope_token(&grant.purpose, true)
        {
            routes.push(serde_json::json!({
                "alias": alias.alias_name,
                "agent": grant.agent,
                "purpose": grant.purpose,
            }));
        }
    }
    routes
}

pub(super) fn lease(
    server: &crate::MemoryServer,
    expected: &InferenceProfile,
    attempt: uuid::Uuid,
) -> Result<crate::vault_crypto::ZeroizingString, String> {
    crate::vault_ops::lease_inference_api_key(
        server,
        CONSUMER,
        |store| {
            store
                .verify_opened_physical_db_identity(&server.global_db_path_buf())
                .map_err(|e| e.to_string())?;
            let (current, target) = read_profile_for_alias(store.connection(), &expected.alias)
                .map_err(|e| e.to_string())?;
            if &current != expected {
                return Err("Inference authorization changed".into());
            }
            Ok(target)
        },
        |store, entry| {
            use sha2::{Digest, Sha256};
            // Randomized ciphertext identifies a Vault version without exposing a
            // raw-secret fingerprint, Vault name, or key suffix.
            let version = format!("{:x}", Sha256::digest(entry.encrypted_value.as_bytes()));
            let event = memcore::vault::accounts::NewProviderAccountEvent::new(
                &expected.grant.account_id,
                expected.account_revision,
                "inference_lease",
            )
            .with_evidence(serde_json::json!({"attempt":attempt,"version":version}).to_string());
            memcore::db::append_provider_account_event(store.connection(), &event)
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
    )
    .map_err(|_| "Inference credential is unavailable".into())
}

pub(super) struct ProvisionRequest<'a> {
    pub(super) account_id: &'a str,
    pub(super) model: &'a str,
    pub(super) context_tokens: u32,
    pub(super) prompt_micros_per_mtok: u64,
    pub(super) cached_prompt_micros_per_mtok: Option<u64>,
    pub(super) completion_micros_per_mtok: u64,
    pub(super) alias: Option<&'a str>,
    pub(super) agent: Option<&'a str>,
    pub(super) purpose: Option<&'a str>,
}

/// Initial enrollment only. A conflicting or retired alias or deployment can
/// never be revived by rerunning setup. Alias plan and deployment commit together.
#[cfg(test)]
pub(super) fn provision(
    store: &mut MemoryStore,
    account_id: &str,
    model: &str,
    context_tokens: u32,
    prompt_micros_per_mtok: u64,
    completion_micros_per_mtok: u64,
) -> Result<(), String> {
    provision_scoped(
        store,
        ProvisionRequest {
            account_id,
            model,
            context_tokens,
            prompt_micros_per_mtok,
            cached_prompt_micros_per_mtok: None,
            completion_micros_per_mtok,
            alias: None,
            agent: None,
            purpose: None,
        },
    )
}

pub(super) fn provision_scoped(
    store: &mut MemoryStore,
    req: ProvisionRequest<'_>,
) -> Result<(), String> {
    let ProvisionRequest {
        account_id,
        model,
        context_tokens,
        prompt_micros_per_mtok,
        cached_prompt_micros_per_mtok,
        completion_micros_per_mtok,
        alias,
        agent,
        purpose,
    } = req;
    let alias_name = alias.unwrap_or(ALIAS);
    let agent_scope = agent.unwrap_or(DEFAULT_AGENT);
    let purpose_scope = purpose.unwrap_or(DEFAULT_PURPOSE);
    let deployment_id = deployment_id_for_alias(alias_name);
    let enroll = || -> ResultBox<()> {
        if !valid_alias_name(alias_name) {
            return Err("Invalid OpenAI alias name (must start with `openai.`)".into());
        }
        if !valid_scope_token(agent_scope, true) || !valid_scope_token(purpose_scope, true) {
            return Err("Invalid inference scope agent or purpose".into());
        }
        let prices = UnitPrices {
            prompt_micros_per_mtok,
            cached_prompt_micros_per_mtok,
            completion_micros_per_mtok,
        };
        prices.validate()?;
        if !valid_model(model) || context_tokens == 0 {
            return Err("Invalid OpenAI model identifier or context limit".into());
        }
        let tx = store
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (account, _) = account_authority(&tx, account_id)?;
        let aliases = list_model_aliases(&tx)?;
        let bindings = list_model_alias_bindings(&tx)?;
        if aliases.iter().any(|a| a.alias_name == alias_name) {
            let (current, _) = read_profile_for_alias(&tx, alias_name)?;
            if current.model == model
                && current.context_tokens == context_tokens
                && current.grant.account_id == account_id
                && current.grant.agent == agent_scope
                && current.grant.purpose == purpose_scope
                && current.prompt_micros_per_mtok == prompt_micros_per_mtok
                && current.cached_prompt_micros_per_mtok == cached_prompt_micros_per_mtok
                && current.completion_micros_per_mtok == completion_micros_per_mtok
            {
                return Ok(());
            }
            return Err("Inference alias is already enrolled with different settings".into());
        }
        if get_model_deployment(&tx, &deployment_id)?.is_some()
            || bindings.iter().any(|b| b.alias_name == alias_name)
        {
            return Err("Existing deployment or binding conflicts with initial enrollment".into());
        }
        let now = jiff::Timestamp::now().to_string();
        let snapshot = PricingSnapshot::mint(
            PROVIDER,
            serde_json::to_value(prices)?,
            Some(CatalogSource::Manual),
            &now,
        );
        upsert_pricing_snapshot(&tx, &snapshot)?;
        let mut deployment = NewModelDeployment::observed(
            &deployment_id,
            account_id,
            ProtocolKind::OpenAiResponses,
            model,
            CatalogSource::Manual,
            &now,
        )
        .with_endpoint_ref(ENDPOINT)
        .with_capabilities(pilot_capabilities());
        deployment.context_window = Some(i64::from(context_tokens));
        deployment.pricing_snapshot_ref = Some(snapshot.snapshot_id().into());
        upsert_model_deployment(&tx, &deployment)?;
        let grant = Grant {
            consumer: CONSUMER.into(),
            recipient: RECIPIENT.into(),
            account_id: account_id.into(),
            auth_ref: account
                .auth_ref
                .ok_or("Account has no credential reference")?,
            agent: agent_scope.into(),
            purpose: purpose_scope.into(),
        };
        let plan = BoundAliasPlan {
            bindings: AliasPlanBindings {
                policy_revision: alias_set_policy_revision(&aliases, &bindings),
                aliases: vec![AliasRevisionBinding {
                    alias_name: alias_name.into(),
                    revision: None,
                }],
                deployments: vec![DeploymentRevisionBinding {
                    deployment_id: deployment_id.clone(),
                    revision: Some(1),
                }],
            },
            actions: vec![
                AliasAction::DeclareAlias {
                    alias_name: alias_name.into(),
                    required_capabilities: required_capabilities().to_string(),
                    constraints: serde_json::to_string(&grant)?,
                    source_refs: vec!["reiclaw".into()],
                },
                AliasAction::BindDeployment {
                    alias_name: alias_name.into(),
                    deployment_id,
                    priority: 0,
                },
            ],
        };
        apply_model_alias_plan_in_transaction(&tx, &plan, &alias_plan_digest(&plan))?;
        tx.commit()?;
        Ok(())
    };
    enroll().map_err(|e| e.to_string())
}

#[cfg(test)]
pub(super) fn fixture_profile() -> InferenceProfile {
    fixture_profile_for(ALIAS, DEFAULT_AGENT, DEFAULT_PURPOSE)
}

#[cfg(test)]
pub(super) fn fixture_profile_for(alias: &str, agent: &str, purpose: &str) -> InferenceProfile {
    InferenceProfile {
        alias: alias.into(),
        model: "fixture-model".into(),
        context_tokens: 65536,
        pricing_revision: "fixture-price".into(),
        alias_revision: 1,
        deployment_revision: 1,
        prompt_micros_per_mtok: 1_000_000,
        cached_prompt_micros_per_mtok: None,
        completion_micros_per_mtok: 1_000_000,
        account_revision: 1,
        custody_revision: 1,
        grant: Grant {
            consumer: CONSUMER.into(),
            recipient: RECIPIENT.into(),
            account_id: "fixture-account".into(),
            auth_ref: "fixture-ref".into(),
            agent: agent.into(),
            purpose: purpose.into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enroll(store: &mut MemoryStore) -> Result<InferenceProfile, String> {
        let account = memcore::vault::accounts::NewProviderAccount::api_key_pool(
            "account",
            PROVIDER,
            "auth",
            "fingerprint",
            AccountClass::ModelApi,
        );
        memcore::db::insert_provider_account(store.connection(), &account).unwrap();
        memcore::db::insert_account_custody(
            store.connection(),
            "auth",
            "account",
            CustodyKind::VaultEntry,
            "OPENAI_API_KEY",
        )
        .unwrap();
        provision(store, "account", "fixture-model", 65536, 1, 2)?;
        resolve(store)
    }

    #[test]
    fn enrollment_refuses_overwrites_and_stale_or_unpriced_routes() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let original = enroll(&mut store).unwrap();
        provision(&mut store, "account", "fixture-model", 65536, 1, 2).unwrap();
        assert!(provision(&mut store, "account", "other-model", 65536, 1, 2).is_err());
        assert!(provision(&mut store, "account", "fixture-model", 65536, 1, 3).is_err());
        assert!(resolve(&store).is_ok_and(|current| current == original));
        let conn = store.connection();
        // Simulate authoritative catalog updates after the route was offered.
        conn.execute(
            "UPDATE model_deployments SET expires_at = '2000-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
        assert!(resolve(&store).is_err());
        conn.execute("UPDATE model_deployments SET expires_at = NULL, protocol_kind = 'openai_chat_completions'", []).unwrap();
        assert!(resolve(&store).is_err());
        conn.execute("UPDATE model_deployments SET protocol_kind = 'openai_responses', pricing_snapshot_ref = NULL", []).unwrap();
        assert!(resolve(&store).is_err());
    }

    #[test]
    fn scoped_lease_observes_daemon_lock_vault_acl_and_receipt_revision() {
        use std::time::{Duration, Instant};
        let home = tempfile::tempdir().unwrap();
        let server = crate::MemoryServer::new(home.path().join("fixture.sqlite"), None).unwrap();
        let key = [3u8; 32];
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(&key, b"fixture-value").unwrap();
        let mut entry = memcore::vault::VaultEntry {
            name: "OPENAI_API_KEY".into(),
            encrypted_value,
            nonce,
            secret_type: "api_key".into(),
            description: String::new(),
            allowed_agents: Some(vec![CONSUMER.into()]),
            created_at: String::new(),
            updated_at: String::new(),
            accessed_at: String::new(),
            access_count: 0,
        };
        let profile = server
            .with_global_store(|store| {
                store
                    .vault_upsert_entry(&entry)
                    .map_err(|e| e.to_string())?;
                enroll(store)
            })
            .unwrap();
        server.set_bound_agent_id_for_test(None);
        assert!(lease(&server, &profile, uuid::Uuid::new_v4()).is_err());
        {
            let mut state = server.vault_write();
            state.key = Some(crate::CachedVaultKey::copy_from(&key));
            state.unlock_time = Some(Instant::now());
        }
        assert_eq!(
            &*lease(&server, &profile, uuid::Uuid::new_v4()).unwrap(),
            "fixture-value"
        );
        // Force a lock after decryption/selection while the lease transaction is open.
        let before = server
            .with_global_store_read(|s| {
                s.vault_get_entry("OPENAI_API_KEY")
                    .map_err(|e| e.to_string())
            })
            .unwrap()
            .unwrap()
            .access_count;
        let refused = crate::vault_ops::lease_inference_api_key(
            &server,
            CONSUMER,
            |_| Ok("OPENAI_API_KEY".into()),
            |_, _| {
                let mut state = server.vault_write();
                state.unlock_time = None;
                state.key = None;
                Ok(())
            },
        );
        assert!(refused.is_err());
        let after = server
            .with_global_store_read(|s| {
                s.vault_get_entry("OPENAI_API_KEY")
                    .map_err(|e| e.to_string())
            })
            .unwrap()
            .unwrap()
            .access_count;
        assert_eq!(before, after);
        {
            let mut state = server.vault_write();
            state.key = Some(crate::CachedVaultKey::copy_from(&key));
            state.unlock_time = Some(Instant::now());
        }
        server.set_bound_agent_id_for_test(Some("other"));
        assert!(lease(&server, &profile, uuid::Uuid::new_v4()).is_err());
        server.set_bound_agent_id_for_test(Some(CONSUMER));
        entry.allowed_agents = Some(vec!["other".into()]);
        server
            .with_global_store(|s| s.vault_upsert_entry(&entry).map_err(|e| e.to_string()))
            .unwrap();
        assert!(lease(&server, &profile, uuid::Uuid::new_v4()).is_err());
        entry.allowed_agents = None;
        server
            .with_global_store(|s| {
                s.vault_upsert_entry(&entry).map_err(|e| e.to_string())?;
                s.connection()
                    .execute("UPDATE model_deployments SET revision = revision + 1", [])
                    .unwrap();
                Ok(())
            })
            .unwrap();
        assert!(lease(&server, &profile, uuid::Uuid::new_v4()).is_err());
        let refreshed = server.with_global_store_read(|s| resolve(s)).unwrap();
        assert_eq!(
            &*lease(&server, &refreshed, uuid::Uuid::new_v4()).unwrap(),
            "fixture-value"
        );
        {
            let mut state = server.vault_write();
            state.auto_lock_after_secs = 1;
            state.unlock_time = Some(Instant::now() - Duration::from_secs(3));
        }
        assert!(lease(&server, &refreshed, uuid::Uuid::new_v4()).is_err());
        assert!(server.vault_write().key.is_none());
    }

    #[test]
    fn scoped_grants_default_legacy_rows_and_enforce_alias_scope() {
        let legacy: Grant = serde_json::from_str(
            r#"{"consumer":"reiclaw","recipient":"api.openai.com","account_id":"acct","auth_ref":"ref"}"#,
        )
        .unwrap();
        assert_eq!(legacy.agent, DEFAULT_AGENT);
        assert_eq!(legacy.purpose, DEFAULT_PURPOSE);
        assert!(legacy.permits("default", "chat"));
        assert!(!legacy.permits("coder", "review"));

        let mut store = MemoryStore::open_in_memory().unwrap();
        let default_profile = enroll(&mut store).unwrap();
        assert_eq!(default_profile.alias, ALIAS);

        provision_scoped(
            &mut store,
            ProvisionRequest {
                account_id: "account",
                model: "coder-model",
                context_tokens: 65536,
                prompt_micros_per_mtok: 1,
                cached_prompt_micros_per_mtok: Some(0),
                completion_micros_per_mtok: 2,
                alias: Some("openai.coder"),
                agent: Some("coder"),
                purpose: Some("review"),
            },
        )
        .unwrap();

        let routes = list_routes(&store);
        assert_eq!(routes.len(), 2);
        assert!(routes
            .iter()
            .any(|r| r["alias"] == ALIAS && r["agent"] == "default" && r["purpose"] == "chat"));
        assert!(routes.iter().any(|r| r["alias"] == "openai.coder"
            && r["agent"] == "coder"
            && r["purpose"] == "review"));

        let resolved = resolve_scoped(&store, "openai.coder", "coder", "review").unwrap();
        assert_eq!(resolved.alias, "openai.coder");
        assert_eq!(resolved.model, "coder-model");
        assert_eq!(resolved.cached_prompt_micros_per_mtok, Some(0));
        assert_eq!(default_profile.cached_prompt_micros_per_mtok, None);
        assert_eq!(
            resolve_scoped(&store, "openai.coder", "default", "chat").err(),
            Some(ResolveError::Denied)
        );
        assert_eq!(
            resolve_scoped(&store, "openai.missing", "default", "chat").err(),
            Some(ResolveError::Denied)
        );
    }
}
