use super::ApiKeyScanScope;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use memcore::vault::{VaultEntry, VaultKeyHealth, SECRET_TYPE_API_KEY};
use tachi_llm::AliasSkipClass;

fn derive_status_vault_key(
    config: &memcore::vault::VaultConfig,
    password: &str,
) -> Result<
    Option<crate::vault_crypto::DerivedVaultKey>,
    crate::vault_crypto::StoredVaultKeyDerivationError,
> {
    match crate::vault_crypto::derive_verified_key_from_stored_config(config, password) {
        Ok(key) => Ok(Some(key)),
        Err(crate::vault_crypto::StoredVaultKeyDerivationError::WrongPassword) => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) struct KeychainApiKeyScan {
    pub values: Vec<(String, String)>,
    pub slot_accounts: HashMap<String, String>,
    pub lane_config_values: crate::provider_config::LaneConfigValues,
    pub dropped: HashMap<String, AliasSkipClass>,
    pub rotation_prefixes: HashSet<String>,
    pub source_readable: bool,
    pub acl_revision: Option<crate::vault_ops::VaultMaterializationRevision>,
    /// The custody epoch observed in the snapshot that produced these rows.
    pub access_epoch: Option<tachi_llm::ProviderVaultEpoch>,
}

pub(crate) fn load_keychain_vault_api_key_values(
    vault_db_path: &Path,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    Ok(load_keychain_vault_api_key_scan_with_reader(
        vault_db_path,
        &ApiKeyScanScope::All,
        crate::vault_crypto::read_password_from_macos_keychain,
    )?
    .values)
}

/// One Keychain scan for callers that send a scanned credential to a provider.
/// Values without a verified custody epoch are an error: nothing may admit them.
pub(crate) fn load_keychain_vault_probe_material(
    vault_db_path: &Path,
) -> Result<KeychainApiKeyScan, Box<dyn std::error::Error>> {
    let scan = load_keychain_vault_api_key_scan_with_reader(
        vault_db_path,
        &ApiKeyScanScope::All,
        crate::vault_crypto::read_password_from_macos_keychain,
    )?;
    if !scan.values.is_empty() && scan.access_epoch.is_none() {
        return Err("Keychain Vault values were read without a verified custody epoch".into());
    }
    Ok(scan)
}

fn record_keychain_listed_drop(
    dropped: &mut HashMap<String, AliasSkipClass>,
    name: &str,
    class: AliasSkipClass,
) {
    dropped.entry(name.to_string()).or_insert(class);
}

fn empty_keychain_scan() -> KeychainApiKeyScan {
    KeychainApiKeyScan {
        values: Vec::new(),
        slot_accounts: HashMap::new(),
        lane_config_values: crate::provider_config::LaneConfigValues::default(),
        dropped: HashMap::new(),
        rotation_prefixes: HashSet::new(),
        source_readable: false,
        acl_revision: None,
        access_epoch: None,
    }
}

pub(crate) fn load_keychain_vault_api_key_scan(
    vault_db_path: &Path,
) -> Result<KeychainApiKeyScan, Box<dyn std::error::Error>> {
    load_keychain_vault_api_key_scan_with_reader(
        vault_db_path,
        &ApiKeyScanScope::model_runtime(),
        crate::vault_crypto::read_password_from_macos_keychain,
    )
}

pub(crate) fn load_keychain_vault_api_key_scan_with_reader(
    vault_db_path: &Path,
    scope: &ApiKeyScanScope,
    read_password: impl FnOnce() -> Result<String, String>,
) -> Result<KeychainApiKeyScan, Box<dyn std::error::Error>> {
    // An explicit pause applies even if the machine's Keychain is available.
    tachi_llm::ProviderVaultEpoch::active_at(vault_db_path, None)?;
    let mut password = match read_password() {
        Ok(password) => password,
        Err(err)
            if !cfg!(target_os = "macos")
                || err.starts_with("no vault password found in Keychain")
                || err == "Keychain entry for tachi-vault/default is empty" =>
        {
            return Ok(empty_keychain_scan());
        }
        Err(err) => return Err(Box::new(std::io::Error::other(err))),
    };

    let result = load_keychain_vault_api_key_scan_with_password(vault_db_path, &password, scope);
    crate::vault_crypto::zero_string(&mut password);
    result
}

fn load_keychain_vault_api_key_scan_with_password(
    vault_db_path: &Path,
    password: &str,
    scope: &ApiKeyScanScope,
) -> Result<KeychainApiKeyScan, Box<dyn std::error::Error>> {
    if !vault_db_path.exists() {
        return Ok(empty_keychain_scan());
    }
    let vault_db_str = vault_db_path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Vault DB path contains invalid UTF-8: {}",
                vault_db_path.display()
            ),
        )
    })?;
    let store = memcore::MemoryStore::open_read_only(vault_db_str)?;
    let transaction = store.begin_vault_read_transaction_shared()?;
    // One snapshot supplies the rows and the custody epoch they were read under.
    let state = transaction.vault_access_state()?;
    state.ensure_active()?;
    let Some(config) = transaction.vault_get_config()? else {
        return Ok(empty_keychain_scan());
    };

    // tachi#1080: a wrong Keychain password is the sole benign miss. Invalid
    // salt, KDF format/parameters, derivation failure, and verifier corruption
    // are stored-config integrity failures and must stay loud.
    let Some(key) = derive_status_vault_key(&config, password)? else {
        return Ok(empty_keychain_scan());
    };

    let entries = transaction.vault_list_entries()?;
    let rotations = transaction.vault_list_rotations()?;
    let key_health_rows = transaction.vault_list_key_health(None)?;
    let acl_revision = crate::vault_ops::vault_materialization_acl_revision_from_rows(
        &entries,
        &rotations,
        &key_health_rows,
    );
    for rotation in &rotations {
        if crate::vault_ops::is_lane_slot_secret_name(&rotation.prefix)
            || !scope.includes_rotation(&rotation.prefix)
        {
            continue;
        }
        memcore::validate_api_key_rotation(&entries, rotation).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{error}; refusing Keychain Vault provider materialization"),
            )
        })?;
    }
    let rotation_prefixes = rotations
        .into_iter()
        .filter(|rotation| !crate::vault_ops::is_lane_slot_secret_name(&rotation.prefix))
        .map(|rotation| rotation.prefix)
        .collect::<HashSet<_>>();
    let mut scan = scan_keychain_api_key_entries(
        entries,
        &key,
        &rotation_prefixes,
        &key_health_rows,
        jiff::Timestamp::now(),
        scope,
    )?;
    scan.rotation_prefixes = rotation_prefixes;
    scan.acl_revision = Some(acl_revision);
    scan.access_epoch = tachi_llm::ProviderVaultEpoch::observed_active(vault_db_path, &state);
    transaction.commit()?;
    Ok(scan)
}

fn scan_keychain_api_key_entries(
    entries: Vec<VaultEntry>,
    key: &crate::vault_crypto::DerivedVaultKey,
    rotation_prefixes: &HashSet<String>,
    key_health_rows: &[VaultKeyHealth],
    now: jiff::Timestamp,
    scope: &ApiKeyScanScope,
) -> Result<KeychainApiKeyScan, Box<dyn std::error::Error>> {
    let mut values = Vec::new();
    let mut slot_accounts = HashMap::new();
    let mut lane_config_values = crate::provider_config::LaneConfigValues::default();
    let mut dropped = HashMap::new();
    for entry in &entries {
        if !crate::vault_ops::is_lane_config_name(&entry.name)
            || entry
                .allowed_agents
                .as_ref()
                .is_some_and(|agents| !agents.is_empty())
        {
            continue;
        }
        let decrypted =
            crate::vault_crypto::decrypt(key.bytes(), &entry.encrypted_value, &entry.nonce)?;
        let value = crate::vault_crypto::decode_utf8_zeroizing(
            decrypted,
            crate::vault_ops::VAULT_MATERIALIZATION_INVALID_UTF8,
        )
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if !value.trim().is_empty() {
            lane_config_values.push((entry.name.clone(), value));
        }
    }
    for entry in &entries {
        if crate::provider_config::parse_rotation_member_name(&entry.name)
            .is_some_and(|(prefix, _)| crate::vault_ops::is_lane_slot_secret_name(prefix))
        {
            record_keychain_listed_drop(
                &mut dropped,
                &entry.name,
                AliasSkipClass::ListedInvalidBinding,
            );
            continue;
        }
        if memcore::is_lane_config_secret_name(&entry.name) {
            record_keychain_listed_drop(&mut dropped, &entry.name, AliasSkipClass::ListedWrongType);
            continue;
        }
        if entry.secret_type != SECRET_TYPE_API_KEY {
            record_keychain_listed_drop(&mut dropped, &entry.name, AliasSkipClass::ListedWrongType);
            continue;
        }
        if !crate::provider_config::is_provider_api_key_name(&entry.name) {
            record_keychain_listed_drop(
                &mut dropped,
                &entry.name,
                AliasSkipClass::ListedNotModelProvider,
            );
            continue;
        }
        if entry
            .allowed_agents
            .as_ref()
            .is_some_and(|agents| !agents.is_empty())
        {
            record_keychain_listed_drop(&mut dropped, &entry.name, AliasSkipClass::ListedFenced);
            continue;
        }
        if let Some(class) =
            keychain_unusable_skip_class(&entry.name, rotation_prefixes, key_health_rows, now)
        {
            record_keychain_listed_drop(&mut dropped, &entry.name, class);
            continue;
        }
        if !scope.includes(&entry.name) {
            record_keychain_listed_drop(
                &mut dropped,
                &entry.name,
                AliasSkipClass::ListedNotModelProvider,
            );
            continue;
        }
        let decrypted =
            crate::vault_crypto::decrypt(key.bytes(), &entry.encrypted_value, &entry.nonce)?;
        let mut value = crate::vault_crypto::ZeroizingString::new(
            crate::vault_crypto::decode_utf8_zeroizing(
                decrypted,
                crate::vault_ops::VAULT_MATERIALIZATION_INVALID_UTF8,
            )
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
        );
        if value.trim().is_empty() {
            record_keychain_listed_drop(&mut dropped, &entry.name, AliasSkipClass::ListedEmpty);
            continue;
        }
        let resolved = if crate::vault_ops::is_lane_slot_secret_name(&entry.name) {
            let Some(target) = crate::provider_config::parse_vault_alias(&value) else {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedInvalidBinding,
                );
                continue;
            };
            let Some(account) = entries.iter().find(|candidate| candidate.name == target) else {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedInvalidBinding,
                );
                continue;
            };
            if crate::vault_ops::is_lane_slot_secret_name(&account.name) {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedInvalidBinding,
                );
                continue;
            }
            if memcore::effective_vault_secret_type(&account.name, &account.secret_type)
                != SECRET_TYPE_API_KEY
            {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedWrongType,
                );
                continue;
            }
            if crate::provider_config::key_registry::account_class_for_env_name(&account.name)
                != Some(memcore::AccountClass::ModelApi)
            {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedNotModelProvider,
                );
                continue;
            }
            if account
                .allowed_agents
                .as_ref()
                .is_some_and(|agents| !agents.is_empty())
            {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedFenced,
                );
                continue;
            }
            let slot_health = key_health_rows
                .iter()
                .find(|health| health.logical_name == entry.name && health.key_id == account.name)
                .and_then(|health| crate::vault_ops::unusable_skip_class(health, now));
            if let Some(class) = slot_health.or_else(|| {
                keychain_unusable_skip_class(&account.name, rotation_prefixes, key_health_rows, now)
            }) {
                record_keychain_listed_drop(&mut dropped, &entry.name, class);
                continue;
            }
            let decrypted = crate::vault_crypto::decrypt(
                key.bytes(),
                &account.encrypted_value,
                &account.nonce,
            )?;
            let mut account_value = crate::vault_crypto::ZeroizingString::new(
                crate::vault_crypto::decode_utf8_zeroizing(
                    decrypted,
                    crate::vault_ops::VAULT_MATERIALIZATION_INVALID_UTF8,
                )?,
            );
            if account_value.trim().is_empty() {
                record_keychain_listed_drop(&mut dropped, &entry.name, AliasSkipClass::ListedEmpty);
                continue;
            }
            if crate::provider_config::parse_vault_alias(&account_value).is_some() {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedInvalidBinding,
                );
                continue;
            }
            slot_accounts.insert(entry.name.clone(), account.name.clone());
            std::mem::take(account_value.as_mut_string())
        } else {
            if crate::provider_config::parse_vault_alias(&value).is_some() {
                record_keychain_listed_drop(
                    &mut dropped,
                    &entry.name,
                    AliasSkipClass::ListedInvalidBinding,
                );
                continue;
            }
            std::mem::take(value.as_mut_string())
        };
        values.push((entry.name.clone(), resolved));
    }
    Ok(KeychainApiKeyScan {
        values,
        slot_accounts,
        lane_config_values,
        dropped,
        rotation_prefixes: rotation_prefixes.clone(),
        source_readable: true,
        acl_revision: None,
        access_epoch: None,
    })
}

/// Resolve health under the same identity used by unlocked pool admission:
/// configured rotation members belong to the prefix pool, while standalone
/// entries use their own name as both logical name and key id. The rows and
/// `now` come from one scan so the returned drop class cannot be rewritten by
/// a later health read.
fn keychain_unusable_skip_class(
    entry_name: &str,
    rotation_prefixes: &HashSet<String>,
    key_health_rows: &[VaultKeyHealth],
    now: jiff::Timestamp,
) -> Option<AliasSkipClass> {
    let logical_name = crate::provider_config::parse_rotation_member_name(entry_name)
        .and_then(|(prefix, _)| rotation_prefixes.contains(prefix).then_some(prefix))
        .unwrap_or(entry_name);
    key_health_rows
        .iter()
        .find(|health| health.logical_name == logical_name && health.key_id == entry_name)
        .and_then(|health| crate::vault_ops::unusable_skip_class(health, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use memcore::vault::{VaultCipher, VaultConfig};

    fn stored_config(password: &str) -> VaultConfig {
        let salt = crate::vault_crypto::generate_salt();
        let key = crate::vault_crypto::DerivedVaultKey::derive(password, &salt).expect("derive");
        let verifier = crate::vault_crypto::create_verifier(key.bytes()).expect("verifier");
        VaultConfig {
            salt: B64.encode(salt),
            verifier,
            kdf_algorithm: "argon2id".to_string(),
            kdf_params: crate::vault_crypto::active_kdf_params_json().to_string(),
            cipher: VaultCipher::Aes256Gcm,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn test_key() -> crate::vault_crypto::DerivedVaultKey {
        crate::vault_crypto::derive_cheap("keychain-scan-test", &[7_u8; 32])
            .expect("derive test key")
    }

    fn encrypted_entry(
        name: &str,
        value: &str,
        key: &crate::vault_crypto::DerivedVaultKey,
    ) -> VaultEntry {
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), value.as_bytes()).expect("encrypt entry");
        VaultEntry {
            name: name.to_string(),
            encrypted_value,
            nonce,
            secret_type: SECRET_TYPE_API_KEY.to_string(),
            ..VaultEntry::default()
        }
    }

    fn health_row(
        logical_name: &str,
        key_id: &str,
        status: &str,
        now: jiff::Timestamp,
    ) -> VaultKeyHealth {
        VaultKeyHealth {
            logical_name: logical_name.to_string(),
            key_id: key_id.to_string(),
            status: status.to_string(),
            updated_at: memcore::time_compat::rfc3339_compat(now),
            ..VaultKeyHealth::default()
        }
    }

    #[test]
    fn keychain_scan_drops_persisted_unusable_health() {
        let key = test_key();
        let now = jiff::Timestamp::now();
        let entries = [
            "AUTH_FAILED_API_KEY",
            "DISABLED_API_KEY",
            "EXHAUSTED_API_KEY",
            "COOLING_API_KEY",
            "EXPIRED_COOLDOWN_API_KEY",
            "HEALTHY_API_KEY",
        ]
        .into_iter()
        .map(|name| encrypted_entry(name, "fixture-value", &key))
        .collect();

        let mut auth_failed = health_row(
            "AUTH_FAILED_API_KEY",
            "AUTH_FAILED_API_KEY",
            "auth_failed",
            now,
        );
        auth_failed.auth_failed = true;
        let mut disabled = health_row("DISABLED_API_KEY", "DISABLED_API_KEY", "ok", now);
        disabled.disabled = true;
        let exhausted = health_row("EXHAUSTED_API_KEY", "EXHAUSTED_API_KEY", "exhausted", now);
        let mut cooling = health_row("COOLING_API_KEY", "COOLING_API_KEY", "rate_limited", now);
        cooling.cooldown_until = Some(memcore::time_compat::rfc3339_compat(
            now + jiff::SignedDuration::from_secs(5 * 60),
        ));
        let mut expired = health_row(
            "EXPIRED_COOLDOWN_API_KEY",
            "EXPIRED_COOLDOWN_API_KEY",
            "rate_limited",
            now,
        );
        expired.cooldown_until = Some(memcore::time_compat::rfc3339_compat(
            now - jiff::SignedDuration::from_secs(5 * 60),
        ));

        let scan = scan_keychain_api_key_entries(
            entries,
            &key,
            &HashSet::new(),
            &[auth_failed, disabled, exhausted, cooling, expired],
            now,
            &ApiKeyScanScope::All,
        )
        .expect("scan");

        let admitted = scan
            .values
            .into_iter()
            .map(|(name, _)| name)
            .collect::<HashSet<_>>();
        assert_eq!(
            admitted,
            HashSet::from([
                "EXPIRED_COOLDOWN_API_KEY".to_string(),
                "HEALTHY_API_KEY".to_string(),
            ])
        );
        assert_eq!(
            scan.dropped.get("AUTH_FAILED_API_KEY"),
            Some(&AliasSkipClass::ListedUnusableAuthFailed)
        );
        assert_eq!(
            scan.dropped.get("DISABLED_API_KEY"),
            Some(&AliasSkipClass::ListedUnusableDisabled)
        );
        assert_eq!(
            scan.dropped.get("EXHAUSTED_API_KEY"),
            Some(&AliasSkipClass::ListedUnusableExhausted)
        );
        assert_eq!(
            scan.dropped.get("COOLING_API_KEY"),
            Some(&AliasSkipClass::ListedUnusableCooldown)
        );
    }

    #[test]
    fn keychain_scan_classifies_wrong_type_before_provider_name_shape() {
        let key = test_key();
        let mut entry = encrypted_entry("NOT_A_PROVIDER_SECRET", "fixture-value", &key);
        entry.secret_type = "other".to_string();

        let scan = scan_keychain_api_key_entries(
            vec![entry],
            &key,
            &HashSet::new(),
            &[],
            jiff::Timestamp::now(),
            &ApiKeyScanScope::All,
        )
        .expect("scan");

        assert_eq!(
            scan.dropped.get("NOT_A_PROVIDER_SECRET"),
            Some(&AliasSkipClass::ListedWrongType),
            "Keychain and unlocked scans must classify a wrong-type secret identically"
        );
    }

    #[test]
    fn keychain_scan_drops_all_unusable_configured_rotation_members() {
        let key = test_key();
        let now = jiff::Timestamp::now();
        let prefix = "ROTATION_API_KEY";
        let entries = vec![
            encrypted_entry("ROTATION_API_KEY_1", "fixture-one", &key),
            encrypted_entry("ROTATION_API_KEY_2", "fixture-two", &key),
        ];
        let mut member_one = health_row(prefix, "ROTATION_API_KEY_1", "auth_failed", now);
        member_one.auth_failed = true;
        let mut member_two = health_row(prefix, "ROTATION_API_KEY_2", "ok", now);
        member_two.disabled = true;

        let scan = scan_keychain_api_key_entries(
            entries,
            &key,
            &HashSet::from([prefix.to_string()]),
            &[member_one, member_two],
            now,
            &ApiKeyScanScope::All,
        )
        .expect("scan");

        assert!(
            scan.values.is_empty(),
            "unusable rotation members must not enter a pool"
        );
        assert_eq!(
            scan.dropped.get("ROTATION_API_KEY_1"),
            Some(&AliasSkipClass::ListedUnusableAuthFailed)
        );
        assert_eq!(
            scan.dropped.get("ROTATION_API_KEY_2"),
            Some(&AliasSkipClass::ListedUnusableDisabled)
        );
    }

    #[test]
    fn status_wrong_keychain_password_is_a_benign_miss() {
        let config = stored_config("correct-pw");
        let result = derive_status_vault_key(&config, "wrong-pw")
            .expect("wrong Keychain password must not fail status health");
        assert!(result.is_none(), "wrong password must map to empty status");
    }

    #[test]
    fn status_invalid_stored_salt_stays_loud() {
        let mut config = stored_config("correct-pw");
        config.salt = "not base64!".to_string();
        let err = derive_status_vault_key(&config, "correct-pw")
            .expect_err("invalid stored salt must fail status health");
        assert!(
            matches!(
                err,
                crate::vault_crypto::StoredVaultKeyDerivationError::InvalidSalt(_)
            ),
            "invalid salt must not degrade to empty status"
        );
    }

    #[test]
    fn status_corrupt_stored_verifier_stays_loud() {
        let mut config = stored_config("correct-pw");
        config.verifier = "not-a-verifier".to_string();
        let err = derive_status_vault_key(&config, "correct-pw")
            .expect_err("corrupt stored verifier must fail status health");
        assert!(
            matches!(
                err,
                crate::vault_crypto::StoredVaultKeyDerivationError::CorruptVerifier(_)
            ),
            "corrupt verifier must not degrade to empty status"
        );
    }

    #[test]
    fn keychain_health_store_failure_stays_loud() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("memory.db");
        let password = "keychain-health-failure";
        {
            let store = memcore::MemoryStore::open(db.to_str().expect("UTF-8 db path"))
                .expect("create store");
            store
                .vault_set_config(&stored_config(password))
                .expect("seed vault config");
        }

        // MemoryStore connections deny trigger DDL. Use the unrestricted
        // second connection required by the repository failure-injection rule.
        let raw = rusqlite::Connection::open(&db).expect("open unrestricted connection");
        raw.execute_batch("DROP TABLE vault_key_health;")
            .expect("remove health table");

        let err = match load_keychain_vault_api_key_scan_with_password(
            &db,
            password,
            &ApiKeyScanScope::All,
        ) {
            Ok(_) => panic!("health-store failure must not become a locked miss"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("vault_key_health"), "{err}");
    }

    #[test]
    fn keychain_materialization_rejects_a_legacy_mixed_rotation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("memory.db");
        let password = "keychain-mixed-rotation";
        let config = stored_config(password);
        let key = derive_status_vault_key(&config, password)
            .expect("derive fixture key")
            .expect("matching password");
        let store =
            memcore::MemoryStore::open(db.to_str().expect("UTF-8 db path")).expect("create store");
        store.vault_set_config(&config).expect("seed config");
        let first = encrypted_entry("MIXED_API_KEY_1", "key-one", &key);
        let mut second = encrypted_entry("MIXED_API_KEY_2", "not-a-key", &key);
        second.secret_type = "config".to_string();
        store.vault_upsert_entry(&first).expect("seed first member");
        store
            .vault_upsert_entry(&second)
            .expect("seed legacy wrong-type member");
        store
            .vault_set_rotation(&memcore::vault::VaultKeyRotation {
                prefix: "MIXED_API_KEY".to_string(),
                current_index: 1,
                total_keys: 2,
                rotation_strategy: "round_robin".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .expect("seed rotation");
        drop(store);

        let error = match load_keychain_vault_api_key_scan_with_password(
            &db,
            password,
            &ApiKeyScanScope::All,
        ) {
            Ok(_) => panic!("Keychain materialization must not publish a surviving mixed-pool key"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("MIXED_API_KEY_2") && error.contains("config"),
            "{error}"
        );
    }

    #[test]
    fn keychain_password_with_missing_database_is_a_benign_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("missing.db");

        let scan = load_keychain_vault_api_key_scan_with_password(
            &db,
            "unused-password",
            &ApiKeyScanScope::All,
        )
        .expect("missing DB must allow the caller's fallback path");

        assert!(scan.values.is_empty());
        assert!(scan.dropped.is_empty());
        assert!(scan.rotation_prefixes.is_empty());
    }

    #[test]
    fn keychain_slot_binding_keeps_drop_reasons_and_model_account_boundary() {
        let key = test_key();
        let entries = vec![
            encrypted_entry("DEEPSEEK_API_KEY", "allowed-secret", &key),
            encrypted_entry("SUMMARY_API_KEY", "vault:DEEPSEEK_API_KEY", &key),
            encrypted_entry("EXTRACT_API_KEY", "orphan-secret", &key),
            encrypted_entry("DISTILL_API_KEY", "vault:MISSING_API_KEY", &key),
            encrypted_entry("TAVILY_API_KEY", "search-secret", &key),
            encrypted_entry("REASONING_API_KEY", "vault:TAVILY_API_KEY", &key),
        ];
        let scan = scan_keychain_api_key_entries(
            entries,
            &key,
            &HashSet::new(),
            &[],
            jiff::Timestamp::now(),
            &ApiKeyScanScope::All,
        )
        .expect("scan");
        assert!(scan
            .values
            .contains(&("SUMMARY_API_KEY".into(), "allowed-secret".into())));
        assert_eq!(
            scan.slot_accounts
                .get("SUMMARY_API_KEY")
                .map(String::as_str),
            Some("DEEPSEEK_API_KEY")
        );
        for name in ["EXTRACT_API_KEY", "DISTILL_API_KEY", "REASONING_API_KEY"] {
            assert!(
                !scan.values.iter().any(|(candidate, _)| candidate == name),
                "invalid slot {name} admitted"
            );
            assert!(scan
                .dropped
                .get(name)
                .expect("listed slot drop reason")
                .is_listed_integrity());
        }
        assert_eq!(
            scan.dropped.get("REASONING_API_KEY"),
            Some(&AliasSkipClass::ListedNotModelProvider)
        );
    }

    #[test]
    fn keychain_slot_target_acl_is_attributed_to_the_slot() {
        let key = test_key();
        let mut account = encrypted_entry("DEEPSEEK_API_KEY", "restricted-secret", &key);
        account.allowed_agents = Some(vec!["owner".into()]);
        let scan = scan_keychain_api_key_entries(
            vec![
                account,
                encrypted_entry("EXTRACT_API_KEY", "vault:DEEPSEEK_API_KEY", &key),
            ],
            &key,
            &HashSet::new(),
            &[],
            jiff::Timestamp::now(),
            &ApiKeyScanScope::All,
        )
        .expect("scan");
        assert!(scan.values.is_empty());
        assert_eq!(
            scan.dropped.get("EXTRACT_API_KEY"),
            Some(&AliasSkipClass::ListedFenced)
        );
    }
}
