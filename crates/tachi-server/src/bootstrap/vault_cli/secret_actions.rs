use super::daemon::{call_daemon_vault, detect_matching_daemon, VaultAdminRequest};
use super::keys::read_verified_vault_key;
use super::output::{
    build_key_health_result, lease_api_key_from_store, normalize_rotation_strategy_cli,
    print_lease_output, vault_get_output,
};
use crate::bootstrap::{open_cli_store, open_cli_store_read_only};
use std::io::BufRead;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use tachi_bootstrap::cli::VaultAction;

fn ensure_direct_cli_entry_unrestricted(
    entry: &memcore::vault::VaultEntry,
) -> Result<(), Box<dyn std::error::Error>> {
    if entry
        .allowed_agents
        .as_ref()
        .is_some_and(|agents| !agents.is_empty())
    {
        return Err(format!(
            "Vault secret '{}' is agent-restricted; direct CLI has no agent identity and cannot access or mutate it",
            entry.name
        )
        .into());
    }
    Ok(())
}

pub(super) struct ZeroizingSecretString<'a>(pub(super) &'a mut String);

impl Deref for ZeroizingSecretString<'_> {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl Drop for ZeroizingSecretString<'_> {
    fn drop(&mut self) {
        crate::vault_crypto::zero_string(self.0);
    }
}

pub(super) async fn run_secret_action(
    global_db_path: &PathBuf,
    app_home: &Path,
    action: VaultAction,
) -> Result<(), Box<dyn std::error::Error>> {
    let stdin = std::io::stdin();
    let mut stdin = stdin.lock();
    run_secret_action_with_reader(global_db_path, app_home, action, &mut stdin).await
}

pub(crate) async fn run_secret_action_with_reader(
    global_db_path: &PathBuf,
    app_home: &Path,
    action: VaultAction,
    stdin: &mut impl BufRead,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        VaultAction::Set {
            name,
            secret_type,
            description,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
            value_stdin,
            rebind,
        } => {
            crate::vault_crypto::validate_secret_name(&name)?;
            let secret_type = secret_type
                .as_deref()
                .map(memcore::normalize_secret_type)
                .unwrap_or_else(|| memcore::infer_vault_secret_type(&name))
                .to_string();
            crate::vault_ops::validate_lane_slot_secret_type(&name, &secret_type)?;
            memcore::reject_api_key_type_for_lane_config(&name, &secret_type)?;

            let store_ro = open_cli_store_read_only(global_db_path)?;
            let config = store_ro
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            drop(store_ro);

            let key = read_verified_vault_key(
                &config,
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            let mut secret_value = if value_stdin {
                let mut input = String::new();
                if let Err(error) = stdin.read_line(&mut input) {
                    crate::vault_crypto::zero_string(&mut input);
                    return Err(error.into());
                }
                let value = input.trim().to_string();
                crate::vault_crypto::zero_string(&mut input);
                value
            } else {
                rpassword::prompt_password(format!("Value for {name}: "))?
            };
            let secret_value = ZeroizingSecretString(&mut secret_value);
            let trimmed_secret = secret_value.trim();
            if trimmed_secret.is_empty() {
                return Err("Secret value cannot be empty".into());
            }
            if !crate::vault_ops::is_lane_slot_secret_name(&name)
                && (crate::provider_config::parse_vault_alias(trimmed_secret).is_some()
                    || trimmed_secret
                        .get(..6)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("vault:")))
            {
                return Err("Secret value cannot be a recursive 'vault:' pointer".into());
            }
            if crate::vault_ops::is_lane_slot_secret_name(&name) {
                if secret_type != memcore::SECRET_TYPE_API_KEY {
                    return Err(format!(
                        "Lane slot '{name}' must bind as {} (got {secret_type})",
                        memcore::SECRET_TYPE_API_KEY
                    )
                    .into());
                }
                let mut store = open_cli_store(global_db_path)?;
                let (decided, _) = crate::vault_ops::account_bind::write_lane_slot_binding(
                    &mut store,
                    key.bytes(),
                    &name,
                    &secret_value,
                    rebind,
                    description.as_deref().unwrap_or(""),
                    None,
                    None,
                )?;
                let old_fingerprint = decided.old_fingerprint.as_deref().unwrap_or("none");
                println!(
                    "Secret '{name}' bound to {} (old_fingerprint={old_fingerprint}, new_fingerprint={}){}.",
                    decided.account,
                    decided.new_fingerprint,
                    if decided.rebound { " [rebind]" } else { "" }
                );
                return Ok(());
            }
            let now = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
            let mut store = open_cli_store(global_db_path)?;
            let transaction = store
                .begin_vault_transaction()
                .map_err(|e| format!("begin vault transaction: {e}"))?;
            let existing_entry = transaction
                .vault_get_entry(&name)
                .map_err(|e| format!("vault_get_entry: {e}"))?;
            if let Some(existing) = existing_entry.as_ref() {
                ensure_direct_cli_entry_unrestricted(existing)?;
            }
            let is_new = existing_entry.is_none();
            // New or replacing: a lane URL never takes a credential in the
            // endpoint. Leaving one in the Vault only defers the refusal to the
            // next provider refresh.
            if memcore::is_lane_config_url_name(&name) {
                if let Some(leak) =
                    memcore::catalog::endpoint::endpoint_credential_leak(&secret_value)
                {
                    return Err(format!(
                        "Vault name '{name}' value embeds a credential in the endpoint ({leak}); refusing write"
                    ).into());
                }
            }

            let encrypt_result = crate::vault_crypto::encrypt(key.bytes(), secret_value.as_bytes());
            let (encrypted_value, nonce) = encrypt_result?;

            let entry = memcore::vault::VaultEntry {
                name: name.clone(),
                encrypted_value,
                nonce,
                secret_type: secret_type.clone(),
                description: description.unwrap_or_default(),
                allowed_agents: None,
                created_at: if is_new { now.clone() } else { String::new() },
                updated_at: now,
                accessed_at: String::new(),
                access_count: 0,
            };

            transaction
                .vault_upsert_entry(&entry)
                .map_err(|e| format!("vault_upsert_entry: {e}"))?;
            if let Some((prefix, _)) = crate::provider_config::parse_rotation_member_name(&name) {
                if let Some(rotation) = transaction
                    .vault_get_rotation(prefix)
                    .map_err(|e| format!("vault_get_rotation: {e}"))?
                {
                    let entries = transaction
                        .vault_list_entries()
                        .map_err(|e| format!("vault_list_entries: {e}"))?;
                    memcore::validate_api_key_rotation(&entries, &rotation)
                        .map_err(|error| format!("{error}; refusing rotation member update"))?;
                }
            }
            crate::vault_ops::account_events::observe_account_entry(
                &transaction,
                key.bytes(),
                &name,
                &secret_type,
                &secret_value,
                false,
            )?;
            transaction
                .commit()
                .map_err(|e| format!("commit vault transaction: {e}"))?;

            println!("Secret '{name}' saved (type: {secret_type}).");
            Ok(())
        }
        VaultAction::SetPool {
            prefix,
            strategy,
            description,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
            values_stdin,
        } => {
            if !values_stdin {
                return Err("Use --values-stdin and provide one API key per line.".into());
            }
            crate::vault_crypto::validate_secret_name(&prefix)?;
            memcore::reject_api_key_type_for_lane_config(&prefix, memcore::SECRET_TYPE_API_KEY)?;
            crate::vault_ops::account_bind::refuse_lane_slot_pool_prefix(&prefix)?;
            if !crate::utils::is_shell_env_name(&prefix) {
                return Err(format!(
                    "API key pool prefix '{prefix}' must be a shell env name such as OPENAI_API_KEY"
                )
                .into());
            }

            let mut raw_values = crate::vault_crypto::ZeroizingString::new(String::new());
            stdin.read_to_string(raw_values.as_mut_string())?;
            let values = raw_values
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| crate::vault_crypto::ZeroizingString::new(line.to_string()))
                .collect::<Vec<_>>();
            if values.is_empty() {
                return Err("No API key values received on stdin.".into());
            }

            let store_ro = open_cli_store_read_only(global_db_path)?;
            let config = store_ro
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            drop(store_ro);

            let key = read_verified_vault_key(
                &config,
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            let now = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
            let mut entries = Vec::with_capacity(values.len());
            let build_entries = (|| -> Result<(), Box<dyn std::error::Error>> {
                for (idx, value) in values.iter().enumerate() {
                    let name = format!("{}_{}", prefix, idx + 1);
                    let (encrypted_value, nonce) =
                        crate::vault_crypto::encrypt(key.bytes(), value.as_bytes())?;
                    entries.push(memcore::vault::VaultEntry {
                        name,
                        encrypted_value,
                        nonce,
                        secret_type: "api_key".to_string(),
                        description: description.clone().unwrap_or_default(),
                        allowed_agents: None,
                        created_at: now.clone(),
                        updated_at: now.clone(),
                        accessed_at: String::new(),
                        access_count: 0,
                    });
                }
                Ok(())
            })();
            build_entries?;

            let strategy = normalize_rotation_strategy_cli(&strategy);
            let rotation = memcore::vault::VaultKeyRotation {
                prefix: prefix.clone(),
                current_index: 1,
                total_keys: entries.len() as i64,
                rotation_strategy: strategy.clone(),
                created_at: now.clone(),
                updated_at: now,
            };
            let mut store = open_cli_store(global_db_path)?;
            let transaction = store
                .begin_vault_transaction()
                .map_err(|e| format!("begin vault pool transaction: {e}"))?;
            for existing in transaction
                .vault_list_entries()
                .map_err(|e| format!("vault_list_entries: {e}"))?
            {
                if memcore::api_key_pool_member_index(&existing.name, &prefix).is_some()
                    && existing
                        .allowed_agents
                        .as_ref()
                        .is_some_and(|agents| !agents.is_empty())
                {
                    return Err(format!(
                        "Access denied: direct CLI cannot replace agent-restricted pool member '{}'",
                        existing.name
                    )
                    .into());
                }
            }
            let removed_members = transaction
                .vault_replace_api_key_pool(&prefix, &entries, &rotation)
                .map_err(|e| format!("vault_replace_api_key_pool: {e}"))?;
            transaction
                .commit()
                .map_err(|e| format!("commit vault pool transaction: {e}"))?;

            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "stored": true,
                    "logical_name": prefix,
                    "total_keys": entries.len(),
                    "strategy": strategy,
                    "removed_members": removed_members,
                }))?
            );
            Ok(())
        }
        VaultAction::SetupRotation {
            prefix,
            total_keys,
            strategy,
        } => {
            let request = VaultAdminRequest::SetupRotation {
                prefix,
                total_keys,
                strategy,
            };
            let info = detect_matching_daemon(app_home, global_db_path).await.ok_or(
                "Rotation changes require a matching running daemon. Start it for this global DB, then run `tachi vault unlock`.",
            )?;
            let output = call_daemon_vault(&info, &request).await?;
            println!("{output}");
            Ok(())
        }
        VaultAction::Lease {
            name,
            env_name,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
            json,
        } => {
            memcore::reject_api_key_type_for_lane_config(&name, memcore::SECRET_TYPE_API_KEY)?;
            if global_db_path.exists() {
                let store = open_cli_store_read_only(global_db_path)?;
                store.vault_access_state()?.ensure_active()?;
                super::validate_api_key_lease_target(&store, &name)?;
            }
            if let Some(info) = detect_matching_daemon(app_home, global_db_path).await {
                let out =
                    call_daemon_vault(&info, &VaultAdminRequest::Lease { name, env_name }).await?;
                print_lease_output(&out, json)?;
                return Ok(());
            }

            let env_name = env_name.unwrap_or_else(|| name.clone());
            if !crate::utils::is_shell_env_name(&env_name) {
                return Err(format!("env name '{env_name}' is not a valid shell env name").into());
            }
            let store = open_cli_store(global_db_path)?;
            let config = store
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            let key = read_verified_vault_key(
                &config,
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            let (logical_name, key_id, mut value) =
                lease_api_key_from_store(&store, key.bytes(), &name)?;
            let body = serde_json::json!({
                "leased": true,
                "logical_name": logical_name,
                "key_id": key_id,
                "env_name": env_name,
                "env": { env_name: value.clone() },
            });
            let out = serde_json::to_string(&body)?;
            crate::vault_crypto::zero_string(&mut value);
            print_lease_output(&out, json)?;
            Ok(())
        }
        VaultAction::RecordKeyResult {
            logical_name,
            key_id,
            status_code,
            outcome,
            retry_after_secs,
            reason,
            json,
        } => {
            if let Some(info) = detect_matching_daemon(app_home, global_db_path).await {
                let out = call_daemon_vault(
                    &info,
                    &VaultAdminRequest::RecordKeyResult {
                        logical_name,
                        key_id,
                        status_code,
                        outcome,
                        retry_after_secs,
                        reason,
                    },
                )
                .await?;
                let body: serde_json::Value = serde_json::from_str(&out)?;
                let health: memcore::vault::VaultKeyHealth =
                    serde_json::from_value(body["health"].clone())?;
                print_key_health(&health, json)?;
                return Ok(());
            }
            let store = open_cli_store(global_db_path)?;
            store
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            let logical_name =
                crate::vault_ops::canonical_api_key_health_logical_name(&store, &logical_name)?;
            let health = build_key_health_result(
                &store,
                &logical_name,
                &key_id,
                status_code,
                outcome.as_deref(),
                retry_after_secs,
                reason.as_deref(),
            )?;
            store
                .vault_upsert_key_health(&health)
                .map_err(|e| format!("vault_upsert_key_health: {e}"))?;
            print_key_health(&health, json)?;
            Ok(())
        }
        VaultAction::Get {
            name,
            reveal,
            json,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
        } => {
            let mut store = open_cli_store(global_db_path)?;
            let state = store.vault_access_state()?;
            state.ensure_active()?;
            let config = store
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;

            let key = read_verified_vault_key(
                &config,
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            let transaction = store
                .begin_vault_transaction()
                .map_err(|e| format!("begin Vault get transaction: {e}"))?;
            transaction
                .vault_access_state()?
                .ensure_same_active(state.generation)?;
            let entry = transaction
                .vault_get_entry(&name)
                .map_err(|e| format!("vault_get_entry: {e}"))?
                .ok_or(format!("Secret '{name}' not found"))?;
            ensure_direct_cli_entry_unrestricted(&entry)?;
            if let Some((prefix, _)) = crate::provider_config::parse_rotation_member_name(&name) {
                if let Some(rotation) = transaction
                    .vault_get_rotation(prefix)
                    .map_err(|e| format!("vault_get_rotation: {e}"))?
                {
                    let entries = transaction
                        .vault_list_entries()
                        .map_err(|e| format!("vault_list_entries: {e}"))?;
                    memcore::validate_api_key_rotation(&entries, &rotation).map_err(|error| {
                        format!("{error}; refusing configured-member Vault get")
                    })?;
                }
            }

            let decrypted =
                crate::vault_crypto::decrypt(key.bytes(), &entry.encrypted_value, &entry.nonce)?;
            let mut value =
                crate::vault_crypto::decode_utf8_zeroizing(decrypted, "Secret is not valid UTF-8")?;
            transaction
                .commit()
                .map_err(|e| format!("commit Vault get transaction: {e}"))?;

            let output = vault_get_output(&name, &value, reveal, json)?;
            crate::vault_crypto::zero_string(&mut value);
            print!("{output}");
            Ok(())
        }
        VaultAction::Remove {
            name,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
        } => {
            crate::vault_crypto::validate_secret_name(&name)?;

            let store_ro = open_cli_store_read_only(global_db_path)?;
            let config = store_ro
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            drop(store_ro);

            let key = read_verified_vault_key(
                &config,
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            let mut store = open_cli_store(global_db_path)?;
            let transaction = store
                .begin_vault_transaction()
                .map_err(|e| format!("begin vault remove transaction: {e}"))?;
            if let Some(existing) = transaction
                .vault_get_entry(&name)
                .map_err(|e| format!("vault_get_entry: {e}"))?
            {
                ensure_direct_cli_entry_unrestricted(&existing)?;
            }
            if let Some((prefix, _)) = crate::provider_config::parse_rotation_member_name(&name) {
                if transaction
                    .vault_get_rotation(prefix)
                    .map_err(|e| format!("vault_get_rotation: {e}"))?
                    .is_some()
                {
                    return Err(format!(
                        "Vault name '{name}' is a configured rotation member; refusing deletion while rotation '{prefix}' exists"
                    )
                    .into());
                }
            }
            crate::vault_ops::account_events::prepare_entry_removal(
                &transaction,
                key.bytes(),
                &name,
            )?;
            let removed = transaction
                .vault_delete_entry(&name)
                .map_err(|e| format!("vault_delete_entry: {e}"))?;
            transaction
                .commit()
                .map_err(|e| format!("commit vault remove transaction: {e}"))?;

            if removed {
                println!("Secret '{name}' removed.");
            } else {
                println!("Secret '{name}' was not found.");
            }
            Ok(())
        }
        _ => unreachable!("secret action router received non-secret action"),
    }
}

fn print_key_health(
    health: &memcore::vault::VaultKeyHealth,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!("{}", serde_json::to_string_pretty(&health)?);
    } else {
        println!(
            "Recorded key health: {}:{} status={} auth_failed={} cooldown={}",
            health.logical_name,
            health.key_id,
            health.status,
            health.auth_failed,
            health.cooldown_until.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    mod account_removal;

    #[tokio::test]
    async fn cli_setup_rotation_requires_daemon_without_creating_database() {
        let fixture = tempfile::tempdir().expect("fixture");
        let database = fixture.path().join("must-not-be-created.sqlite");
        let error = run_secret_action_with_reader(
            &database,
            fixture.path(),
            VaultAction::SetupRotation {
                prefix: "FIXTURE_API_KEY".into(),
                total_keys: 2,
                strategy: "round_robin".into(),
            },
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("rotation requires a matching daemon")
        .to_string();
        assert!(
            error.contains("running daemon") && error.contains("tachi vault unlock"),
            "{error}"
        );
        assert!(
            !database.exists(),
            "refusal must not initialize a transient server"
        );
    }

    #[tokio::test]
    async fn cli_lease_refuses_lane_config_before_daemon_or_store_access() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("must-not-be-created.sqlite");
        let action = VaultAction::Lease {
            name: "ENABLE_FALLBACK_API_KEY".to_string(),
            env_name: None,
            stdin_password: false,
            keychain: false,
            password_file: None,
            insecure_password_file: false,
            json: true,
        };
        let error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            action,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("lane config must be refused before daemon forwarding")
        .to_string();
        assert!(
            error.contains("lane config") && error.contains("api_key"),
            "{error}"
        );
        assert!(
            !db_path.exists(),
            "preflight refusal must not create or open the Vault DB"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_set_refuses_legacy_lane_type_without_overwrite() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password file permissions");

        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize fixture vault");
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"legacy-family").expect("encrypt fixture");
        let legacy = memcore::vault::VaultEntry {
            name: "EXTRACT_API_KEY".to_string(),
            encrypted_value: encrypted_value.clone(),
            nonce: nonce.clone(),
            secret_type: "other".to_string(),
            description: "legacy lane fixture".to_string(),
            allowed_agents: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            accessed_at: String::new(),
            access_count: 0,
        };
        open_cli_store(&db_path)
            .expect("open fixture store")
            .vault_upsert_entry(&legacy)
            .expect("seed legacy lane");

        let action = VaultAction::Set {
            name: "EXTRACT_API_KEY".to_string(),
            secret_type: Some("api_key".to_string()),
            description: None,
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file),
            insecure_password_file: false,
            value_stdin: true,
            rebind: false,
        };
        let mut input = Cursor::new(b"replacement-family\n".to_vec());
        let error = run_secret_action_with_reader(&db_path, temp.path(), action, &mut input)
            .await
            .expect_err("legacy lane type must fail closed")
            .to_string();
        assert!(error.contains("legacy secret_type 'other'"), "{error}");
        assert!(!error.contains("replacement-family"), "{error}");

        let retained = open_cli_store_read_only(&db_path)
            .expect("open fixture store read-only")
            .vault_get_entry("EXTRACT_API_KEY")
            .expect("read lane")
            .expect("legacy lane remains");
        assert_eq!(retained.secret_type, "other");
        assert_eq!(retained.encrypted_value, encrypted_value);
        assert_eq!(retained.nonce, nonce);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_lane_set_updates_metadata_and_refuses_unbound_targets() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password file permissions");
        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize fixture vault");
        super::super::keys::vault_upsert_secret_with_key(
            &db_path,
            &key,
            "DEEPSEEK_API_KEY",
            "api_key",
            "provider account",
            "direct-original-family".to_string(),
        )
        .expect("seed original provider account");
        super::super::keys::vault_upsert_secret_with_key(
            &db_path,
            &key,
            "SILICONFLOW_API_KEY",
            "api_key",
            "provider account",
            "direct-new-family".to_string(),
        )
        .expect("seed replacement provider account");

        let set_lane = |description: &str| VaultAction::Set {
            name: "EXTRACT_API_KEY".to_string(),
            secret_type: Some("api_key".to_string()),
            description: Some(description.to_string()),
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file.clone()),
            insecure_password_file: false,
            value_stdin: true,
            rebind: false,
        };
        run_secret_action_with_reader(
            &db_path,
            temp.path(),
            set_lane("first metadata"),
            &mut Cursor::new(b"direct-original-family\n".to_vec()),
        )
        .await
        .expect("first direct CLI lane bind");
        run_secret_action_with_reader(
            &db_path,
            temp.path(),
            set_lane("updated metadata"),
            &mut Cursor::new(b"direct-original-family\n".to_vec()),
        )
        .await
        .expect("same-account direct CLI update is a noop bind");

        let stored = open_cli_store_read_only(&db_path)
            .expect("open fixture read-only")
            .vault_get_entry("EXTRACT_API_KEY")
            .expect("read lane slot")
            .expect("lane slot exists");
        assert_eq!(stored.description, "updated metadata");
        let stored_value =
            crate::vault_crypto::decrypt(key.bytes(), &stored.encrypted_value, &stored.nonce)
                .expect("decrypt lane pointer");
        assert_eq!(
            String::from_utf8(stored_value).expect("lane pointer is UTF-8"),
            "vault:DEEPSEEK_API_KEY"
        );

        let error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            set_lane("refused update"),
            &mut Cursor::new(b"direct-new-family\n".to_vec()),
        )
        .await
        .expect_err("changing account without --rebind must fail")
        .to_string();
        assert!(error.contains("old_fingerprint="), "{error}");
        assert!(error.contains("new_fingerprint="), "{error}");
        assert!(error.contains("rebind"), "{error}");
        assert!(!error.contains("direct-original-family"), "{error}");
        assert!(!error.contains("direct-new-family"), "{error}");

        let mut rebind_action = set_lane("explicit rebind");
        if let VaultAction::Set { rebind, .. } = &mut rebind_action {
            *rebind = true;
        }
        run_secret_action_with_reader(
            &db_path,
            temp.path(),
            rebind_action,
            &mut Cursor::new(b"direct-new-family\n".to_vec()),
        )
        .await
        .expect("direct CLI rebind");
        let store = open_cli_store_read_only(&db_path).expect("reopen event ledger");
        let accounts = memcore::db::list_provider_accounts(store.connection()).unwrap();
        assert_eq!(accounts.len(), 2);
        let events = accounts
            .iter()
            .flat_map(|account| {
                memcore::db::list_provider_account_events(store.connection(), &account.account_id)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let event = events
            .iter()
            .find(|event| event.event_kind == "slot_rebind")
            .expect("CLI durable rebind event");
        let evidence: serde_json::Value = serde_json::from_str(&event.evidence).unwrap();
        assert_eq!(evidence["slot"], "EXTRACT_API_KEY");
        assert!(evidence["old_fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("fp1:"));
        assert!(evidence["new_fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("fp1:"));
        assert_ne!(evidence["old_fingerprint"], evidence["new_fingerprint"]);
        assert!(!event.evidence.contains("direct-original-family"));
        assert!(!event.evidence.contains("direct-new-family"));
        drop(store);

        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"restricted-target-family")
                .expect("encrypt restricted target");
        open_cli_store(&db_path)
            .expect("open restricted target fixture")
            .vault_upsert_entry(&memcore::vault::VaultEntry {
                name: "VOYAGE_API_KEY".to_string(),
                encrypted_value,
                nonce,
                secret_type: "api_key".to_string(),
                description: "restricted provider account".to_string(),
                allowed_agents: Some(vec!["agent-a".to_string()]),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                accessed_at: String::new(),
                access_count: 0,
            })
            .expect("seed restricted target");

        let restricted_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            VaultAction::Set {
                name: "SUMMARY_API_KEY".to_string(),
                secret_type: Some("api_key".to_string()),
                description: Some("restricted slot".to_string()),
                stdin_password: false,
                keychain: false,
                password_file: Some(password_file.clone()),
                insecure_password_file: false,
                value_stdin: true,
                rebind: false,
            },
            &mut Cursor::new(b"restricted-target-family\n".to_vec()),
        )
        .await
        .expect_err("direct CLI must reject a restricted account target")
        .to_string();
        assert!(
            restricted_error.contains("restricted"),
            "{restricted_error}"
        );
        assert!(
            !restricted_error.contains("restricted-target-family"),
            "{restricted_error}"
        );
        assert!(
            open_cli_store_read_only(&db_path)
                .expect("reopen fixture")
                .vault_get_entry("SUMMARY_API_KEY")
                .expect("read refused slot")
                .is_none(),
            "restricted target refusal must not create the slot"
        );
    }

    /// A lane URL is refused when it is replaced, not only when it is
    /// created: a credential in the endpoint would otherwise sit in the Vault
    /// until the next provider refresh refused it.
    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_overwriting_a_lane_url_refuses_a_credential_in_the_endpoint() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password file permissions");
        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize fixture vault");
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"https://api.example.test/v1/chat")
                .expect("encrypt existing URL");
        open_cli_store(&db_path)
            .expect("open fixture store")
            .vault_upsert_entry(&memcore::vault::VaultEntry {
                name: "EXTRACT_BASE_URL".to_string(),
                encrypted_value,
                nonce,
                secret_type: "config".to_string(),
                description: "existing lane URL".to_string(),
                allowed_agents: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                accessed_at: String::new(),
                access_count: 0,
            })
            .expect("seed existing URL");

        let action = VaultAction::Set {
            name: "EXTRACT_BASE_URL".to_string(),
            secret_type: Some("config".to_string()),
            description: None,
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file),
            insecure_password_file: false,
            value_stdin: true,
            rebind: false,
        };
        let error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            action,
            &mut Cursor::new(b"https://user:pass@proxy.example.test/v1/chat\n".to_vec()),
        )
        .await
        .expect_err("a lane URL with a credential in its endpoint must be refused")
        .to_string();
        assert!(
            error.contains("embeds a credential in the endpoint")
                && error.contains("refusing write"),
            "{error}"
        );
        assert!(!error.contains("user:pass"), "{error}");

        let retained = open_cli_store_read_only(&db_path)
            .expect("open fixture read-only")
            .vault_get_entry("EXTRACT_BASE_URL")
            .expect("read URL")
            .expect("URL remains");
        let decrypted =
            crate::vault_crypto::decrypt(key.bytes(), &retained.encrypted_value, &retained.nonce)
                .expect("decrypt retained URL");
        assert_eq!(
            String::from_utf8(decrypted).expect("UTF-8 URL"),
            "https://api.example.test/v1/chat"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_cannot_mutate_or_delete_configured_rotation_members() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password file permissions");
        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize fixture vault");
        let now = "2026-01-01T00:00:00Z".to_string();
        let store = open_cli_store(&db_path).expect("open fixture store");
        for idx in 1..=2 {
            let (encrypted_value, nonce) =
                crate::vault_crypto::encrypt(key.bytes(), format!("key-{idx}").as_bytes())
                    .expect("encrypt member");
            store
                .vault_upsert_entry(&memcore::vault::VaultEntry {
                    name: format!("DIRECT_POOL_API_KEY_{idx}"),
                    encrypted_value,
                    nonce,
                    secret_type: "api_key".to_string(),
                    description: "rotation member".to_string(),
                    allowed_agents: None,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    accessed_at: String::new(),
                    access_count: 0,
                })
                .expect("seed member");
        }
        store
            .vault_set_rotation(&memcore::vault::VaultKeyRotation {
                prefix: "DIRECT_POOL_API_KEY".to_string(),
                current_index: 1,
                total_keys: 2,
                rotation_strategy: "round_robin".to_string(),
                created_at: now.clone(),
                updated_at: now,
            })
            .expect("seed rotation");
        drop(store);

        let set_action = VaultAction::Set {
            name: "DIRECT_POOL_API_KEY_1".to_string(),
            secret_type: Some("config".to_string()),
            description: None,
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file.clone()),
            insecure_password_file: false,
            value_stdin: true,
            rebind: false,
        };
        let set_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            set_action,
            &mut Cursor::new(b"downgrade\n".to_vec()),
        )
        .await
        .expect_err("direct CLI must not downgrade a configured member")
        .to_string();
        assert!(
            set_error.contains("config") && set_error.contains("rotation"),
            "{set_error}"
        );

        let append_action = VaultAction::Set {
            name: "DIRECT_POOL_API_KEY_3".to_string(),
            secret_type: Some("api_key".to_string()),
            description: None,
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file.clone()),
            insecure_password_file: false,
            value_stdin: true,
            rebind: false,
        };
        let append_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            append_action,
            &mut Cursor::new(b"key-three\n".to_vec()),
        )
        .await
        .expect_err("direct CLI must not leave total_keys stale after append")
        .to_string();
        assert!(
            append_error.contains("declares 2 keys") && append_error.contains("has 3"),
            "{append_error}"
        );

        let remove_action = VaultAction::Remove {
            name: "DIRECT_POOL_API_KEY_2".to_string(),
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file.clone()),
            insecure_password_file: false,
        };
        let remove_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            remove_action,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("direct CLI must not delete a configured member")
        .to_string();
        assert!(
            remove_error.contains("rotation member") && remove_error.contains("refusing deletion"),
            "{remove_error}"
        );

        let retained = open_cli_store_read_only(&db_path)
            .expect("reopen fixture")
            .vault_get_entry("DIRECT_POOL_API_KEY_1")
            .expect("read retained member")
            .expect("member remains");
        assert_eq!(retained.secret_type, "api_key");
        assert!(open_cli_store_read_only(&db_path)
            .expect("reopen after refused append")
            .vault_get_entry("DIRECT_POOL_API_KEY_3")
            .expect("read refused append")
            .is_none());

        let store = open_cli_store(&db_path).expect("reopen fixture store");
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"poisoned-member")
                .expect("encrypt poisoned member");
        store
            .vault_upsert_entry(&memcore::vault::VaultEntry {
                name: "DIRECT_POOL_API_KEY_3".to_string(),
                encrypted_value,
                nonce,
                secret_type: "config".to_string(),
                description: "poisoned rotation member".to_string(),
                allowed_agents: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                accessed_at: String::new(),
                access_count: 0,
            })
            .expect("seed poisoned member");
        drop(store);

        let get_action = VaultAction::Get {
            name: "DIRECT_POOL_API_KEY_1".to_string(),
            reveal: true,
            json: false,
            stdin_password: false,
            keychain: false,
            password_file: Some(password_file),
            insecure_password_file: false,
        };
        let get_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            get_action,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("direct CLI get must reject a poisoned configured rotation")
        .to_string();
        assert!(
            get_error.contains("DIRECT_POOL_API_KEY_3") && get_error.contains("config"),
            "{get_error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_rejects_get_set_and_remove_for_agent_restricted_secret() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password file permissions");
        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize fixture vault");
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"restricted-original")
                .expect("encrypt restricted fixture");
        open_cli_store(&db_path)
            .expect("open fixture store")
            .vault_upsert_entry(&memcore::vault::VaultEntry {
                name: "RESTRICTED_API_KEY".to_string(),
                encrypted_value,
                nonce,
                secret_type: "api_key".to_string(),
                description: "restricted fixture".to_string(),
                allowed_agents: Some(vec!["agent-a".to_string()]),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                accessed_at: String::new(),
                access_count: 0,
            })
            .expect("seed restricted secret");

        let get_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            VaultAction::Get {
                name: "RESTRICTED_API_KEY".to_string(),
                reveal: true,
                json: false,
                stdin_password: false,
                keychain: false,
                password_file: Some(password_file.clone()),
                insecure_password_file: false,
            },
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("direct CLI get must reject agent-restricted secrets")
        .to_string();
        assert!(get_error.contains("agent-restricted"), "{get_error}");
        assert!(!get_error.contains("restricted-original"), "{get_error}");

        let set_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            VaultAction::Set {
                name: "RESTRICTED_API_KEY".to_string(),
                secret_type: Some("api_key".to_string()),
                description: None,
                stdin_password: false,
                keychain: false,
                password_file: Some(password_file.clone()),
                insecure_password_file: false,
                value_stdin: true,
                rebind: false,
            },
            &mut Cursor::new(b"must-not-overwrite\n".to_vec()),
        )
        .await
        .expect_err("direct CLI set must reject agent-restricted secrets")
        .to_string();
        assert!(set_error.contains("agent-restricted"), "{set_error}");
        assert!(!set_error.contains("must-not-overwrite"), "{set_error}");

        let remove_error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            VaultAction::Remove {
                name: "RESTRICTED_API_KEY".to_string(),
                stdin_password: false,
                keychain: false,
                password_file: Some(password_file),
                insecure_password_file: false,
            },
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .await
        .expect_err("direct CLI remove must reject agent-restricted secrets")
        .to_string();
        assert!(remove_error.contains("agent-restricted"), "{remove_error}");

        let retained = open_cli_store_read_only(&db_path)
            .expect("reopen fixture")
            .vault_get_entry("RESTRICTED_API_KEY")
            .expect("read retained restricted entry")
            .expect("restricted entry remains");
        assert_eq!(retained.allowed_agents, Some(vec!["agent-a".to_string()]));
        let decrypted =
            crate::vault_crypto::decrypt(key.bytes(), &retained.encrypted_value, &retained.nonce)
                .expect("decrypt retained secret");
        assert_eq!(
            String::from_utf8(decrypted).expect("UTF-8 retained secret"),
            "restricted-original"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_cli_set_pool_rejects_agent_restricted_member() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("memory.db");
        let password_file = temp.path().join("vault-password");
        std::fs::write(&password_file, b"direct-cli-password\n").expect("password file");
        std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
            .expect("password permissions");
        let key = super::super::keys::vault_init_with_password(
            &db_path,
            "direct-cli-password".to_string(),
        )
        .expect("initialize vault");
        let (encrypted_value, nonce) =
            crate::vault_crypto::encrypt(key.bytes(), b"restricted-original").expect("encrypt");
        open_cli_store(&db_path)
            .expect("open fixture")
            .vault_upsert_entry(&memcore::vault::VaultEntry {
                name: "RESTRICTED_POOL_API_KEY_1".to_string(),
                encrypted_value,
                nonce,
                secret_type: "api_key".to_string(),
                description: String::new(),
                allowed_agents: Some(vec!["agent-a".to_string()]),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
                accessed_at: String::new(),
                access_count: 0,
            })
            .expect("seed restricted member");

        let error = run_secret_action_with_reader(
            &db_path,
            temp.path(),
            VaultAction::SetPool {
                prefix: "RESTRICTED_POOL_API_KEY".to_string(),
                strategy: "round_robin".to_string(),
                description: None,
                stdin_password: false,
                keychain: false,
                password_file: Some(password_file),
                insecure_password_file: false,
                values_stdin: true,
            },
            &mut Cursor::new(b"replacement\n".to_vec()),
        )
        .await
        .expect_err("identity-less set-pool must reject a restricted member")
        .to_string();
        assert!(error.contains("agent-restricted"), "{error}");
        assert!(!error.contains("replacement"), "{error}");
        let retained = open_cli_store_read_only(&db_path)
            .expect("reopen fixture")
            .vault_get_entry("RESTRICTED_POOL_API_KEY_1")
            .expect("read member")
            .expect("member remains");
        assert_eq!(retained.allowed_agents, Some(vec!["agent-a".to_string()]));
    }
}
