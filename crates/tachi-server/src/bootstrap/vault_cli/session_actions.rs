use super::daemon::{
    call_daemon_vault, call_daemon_vault_unlock, detect_matching_daemon, VaultAdminRequest,
};
use super::keys::vault_config_exists_cli;
use super::output::print_vault_list_output;
use super::password::{read_vault_init_password, read_vault_password};
use crate::bootstrap::{open_cli_store, open_cli_store_read_only};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use std::path::{Path, PathBuf};
use tachi_bootstrap::cli::VaultAction;

async fn require_durable_lock_support(
    info: &crate::cli_client::DaemonInfo,
) -> Result<(), Box<dyn std::error::Error>> {
    let body = call_daemon_vault(info, &VaultAdminRequest::Status {}).await?;
    let status: serde_json::Value = serde_json::from_str(&body)?;
    if status["supports_durable_manual_lock"].as_bool() != Some(true) {
        return Err("The running daemon does not support durable Vault lock. Restart it with the current Tachi version.".into());
    }
    Ok(())
}

fn verify_lock_receipt(
    body: &str,
    manually_locked: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let receipt: serde_json::Value = serde_json::from_str(body)?;
    let action = if manually_locked {
        "locked"
    } else {
        "unlocked"
    };
    if receipt[action].as_bool() != Some(true)
        || receipt["manually_locked"].as_bool() != Some(manually_locked)
    {
        return Err("The daemon did not confirm the durable Vault transition. Check Vault status before retrying.".into());
    }
    Ok(())
}

pub(super) async fn run_session_action(
    global_db_path: &PathBuf,
    app_home: &Path,
    action: VaultAction,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        VaultAction::Status => {
            if let Some(info) = detect_matching_daemon(app_home, global_db_path).await {
                let out = call_daemon_vault(&info, &VaultAdminRequest::Status {}).await?;
                println!("{out}");
                return Ok(());
            }

            let store = open_cli_store_read_only(global_db_path)?;
            let initialized = store
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .is_some();
            let entry_count = if initialized {
                store.vault_list_entries().map(|e| e.len()).unwrap_or(0)
            } else {
                0
            };
            println!("Vault status:");
            println!("  initialized: {initialized}");
            println!("  entries: {entry_count}");
            println!(
                "  manually_locked: {}",
                store.vault_access_state()?.manually_locked
            );
            Ok(())
        }
        VaultAction::Init {
            stdin_password,
            keychain,
            password_file,
            confirm_password_file,
            insecure_password_file,
        } => {
            if vault_config_exists_cli(global_db_path)? {
                println!("Vault already initialized.");
                return Ok(());
            }

            let mut password = read_vault_init_password(
                stdin_password,
                keychain,
                password_file.as_deref(),
                confirm_password_file.as_deref(),
                insecure_password_file,
            )?;

            let salt = crate::vault_crypto::generate_salt();
            let key_result = crate::vault_crypto::DerivedVaultKey::derive(&password, &salt);
            crate::vault_crypto::zero_string(&mut password);
            let key = key_result?;
            let verifier = crate::vault_crypto::create_verifier(key.bytes())?;
            let salt_b64 = B64.encode(salt);
            let now = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());

            let store = open_cli_store(global_db_path)?;
            store
                .vault_set_config(&memcore::vault::VaultConfig {
                    salt: salt_b64,
                    verifier,
                    kdf_algorithm: "argon2id".to_string(),
                    kdf_params: crate::vault_crypto::active_kdf_params_json().to_string(),
                    cipher: memcore::vault::VaultCipher::Aes256Gcm,
                    created_at: now.clone(),
                    updated_at: now,
                })
                .map_err(|e| format!("vault_set_config: {e}"))?;

            println!("Vault initialized successfully.");
            Ok(())
        }
        VaultAction::Lock => {
            if let Some(info) = detect_matching_daemon(app_home, global_db_path).await {
                require_durable_lock_support(&info).await?;
                let out = call_daemon_vault(&info, &VaultAdminRequest::Lock {}).await?;
                verify_lock_receipt(&out, true)?;
                println!("{out}");
                return Ok(());
            }

            let store = open_cli_store(global_db_path)?;
            store.vault_pause_access()?;
            println!("Vault manually locked.");
            Ok(())
        }
        VaultAction::Unlock {
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
        } => {
            let daemon = detect_matching_daemon(app_home, global_db_path).await;
            if let Some(info) = &daemon {
                require_durable_lock_support(info).await?;
            }
            let mut password = read_vault_password(
                stdin_password,
                keychain,
                password_file.as_deref(),
                insecure_password_file,
            )?;

            if let Some(info) = daemon {
                let out = call_daemon_vault_unlock(app_home, &info, password).await?;
                verify_lock_receipt(&out, false)?;
                println!("{out}");
                return Ok(());
            }

            let password = crate::vault_crypto::ZeroizingStringRef::new(&mut password);

            let store = open_cli_store(global_db_path)?;
            let (config, access) = store.vault_unlock_context()?;
            let _verified =
                crate::vault_crypto::derive_verified_key_from_stored_config(&config, &password)?;
            store.vault_resume_after_verification(&config, access.generation)?;
            println!("Vault password verified. Unattended access resumed.");
            Ok(())
        }
        VaultAction::List {
            stdin_password: _,
            keychain: _,
            password_file: _,
            insecure_password_file: _,
        } => {
            if let Some(info) = detect_matching_daemon(app_home, global_db_path).await {
                let out = call_daemon_vault(&info, &VaultAdminRequest::List {}).await?;
                print_vault_list_output(&out)?;
                return Ok(());
            }

            let store = open_cli_store_read_only(global_db_path)?;
            store
                .vault_get_config()
                .map_err(|e| format!("vault_get_config: {e}"))?
                .ok_or("Vault not initialized. Run `tachi vault init` first.")?;
            let payload = crate::vault_ops::build_vault_list_payload(
                &store,
                None,
                Default::default(),
                None,
                None,
                Default::default(),
            )?;
            super::output::print_vault_list_output(&payload.to_string())?;
            Ok(())
        }
        _ => unreachable!("session action router received non-session action"),
    }
}
