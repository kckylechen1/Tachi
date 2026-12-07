//! Encrypted-secret vault + key-rotation methods on [`MemoryStore`].

use crate::db;
use crate::error::MemoryError;
use crate::vault::accounts::{AccountCustody, ProviderAccount, ProviderAccountAlias};
use crate::vault::VaultAccessState;
use crate::vault::{
    api_key_pool_member_index, VaultConfig, VaultEntry, VaultKeyHealth, VaultKeyRotation,
    SECRET_TYPE_API_KEY,
};
use crate::MemoryStore;
use rusqlite::{Connection, Transaction, TransactionBehavior};

mod account_bindings;

/// A single immediate transaction for vault decisions that must observe and
/// update the same database state.  In particular, lane-slot rebind policy
/// must not be evaluated through one connection and written through another.
pub struct VaultTransaction<'conn> {
    transaction: Option<Transaction<'conn>>,
}

/// An owned cross-connection fence used while already-resolved Vault material
/// is published to another runtime state. It intentionally exposes no Vault
/// reads or writes: callers acquire it only after producing a revision digest,
/// recheck that digest while the fence blocks writers, then hold it through
/// publication.
pub struct VaultMutationFence {
    connection: Connection,
    active: bool,
}

impl VaultMutationFence {
    pub fn acquire(db_path: &std::path::Path) -> Result<Self, MemoryError> {
        let connection = Connection::open(db_path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self {
            connection,
            active: true,
        })
    }

    pub fn commit(mut self) -> Result<(), MemoryError> {
        self.connection.execute_batch("COMMIT")?;
        self.active = false;
        Ok(())
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn rollback(mut self) -> Result<(), MemoryError> {
        self.connection.execute_batch("ROLLBACK")?;
        self.active = false;
        Ok(())
    }
}

impl Drop for VaultMutationFence {
    fn drop(&mut self) {
        if self.active {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

impl VaultTransaction<'_> {
    fn connection(&self) -> &Connection {
        self.transaction
            .as_ref()
            .expect("vault transaction is present until commit")
    }

    /// Read and publish MCP auth metadata in the same transaction as its credentials.
    pub fn hub_get(&self, id: &str) -> Result<Option<crate::HubCapability>, MemoryError> {
        db::hub_get(self.connection(), id)
    }

    pub fn hub_replace_definition(
        &self,
        current: &crate::HubCapability,
        definition: &str,
    ) -> Result<bool, MemoryError> {
        db::hub_replace_definition(self.connection(), current, definition)
    }

    pub fn vault_entry_exists(&self, name: &str) -> Result<bool, MemoryError> {
        db::vault_entry_exists(self.connection(), name)
    }

    pub fn vault_access_state(&self) -> Result<VaultAccessState, MemoryError> {
        db::vault_access_state(self.connection())
    }

    pub fn vault_get_config(&self) -> Result<Option<VaultConfig>, MemoryError> {
        db::vault_get_config(self.connection())
    }

    pub fn vault_set_config(&self, config: &VaultConfig) -> Result<(), MemoryError> {
        db::vault_set_config(self.connection(), config)
    }

    pub fn vault_get_entry(&self, name: &str) -> Result<Option<VaultEntry>, MemoryError> {
        db::vault_get_entry(self.connection(), name)
    }

    pub fn vault_list_entries(&self) -> Result<Vec<VaultEntry>, MemoryError> {
        db::vault_list_entries(self.connection())
    }

    pub fn vault_upsert_entry(&self, entry: &VaultEntry) -> Result<(), MemoryError> {
        db::vault_upsert_entry(self.connection(), entry)
    }

    pub fn vault_delete_entry(&self, name: &str) -> Result<bool, MemoryError> {
        db::vault_delete_entry(self.connection(), name)
    }

    pub fn vault_touch_entry(&self, name: &str) -> Result<i64, MemoryError> {
        db::vault_touch_entry(self.connection(), name)
    }

    pub fn vault_set_rotation(&self, rotation: &VaultKeyRotation) -> Result<(), MemoryError> {
        db::vault_set_rotation(self.connection(), rotation)
    }

    pub fn vault_get_rotation(
        &self,
        prefix: &str,
    ) -> Result<Option<VaultKeyRotation>, MemoryError> {
        db::vault_get_rotation(self.connection(), prefix)
    }

    pub fn vault_list_rotations(&self) -> Result<Vec<VaultKeyRotation>, MemoryError> {
        db::vault_list_rotations(self.connection())
    }

    pub fn vault_get_key_health(
        &self,
        logical_name: &str,
        key_id: &str,
    ) -> Result<Option<VaultKeyHealth>, MemoryError> {
        db::vault_get_key_health(self.connection(), logical_name, key_id)
    }

    pub fn vault_list_key_health(
        &self,
        logical_name: Option<&str>,
    ) -> Result<Vec<VaultKeyHealth>, MemoryError> {
        db::vault_list_key_health(self.connection(), logical_name)
    }

    pub fn list_provider_accounts(&self) -> Result<Vec<ProviderAccount>, MemoryError> {
        db::list_provider_accounts(self.connection())
    }

    pub fn get_account_custody(
        &self,
        account_id: &str,
    ) -> Result<Option<AccountCustody>, MemoryError> {
        db::get_account_custody(self.connection(), account_id)
    }

    pub fn list_provider_account_aliases(
        &self,
        account_id: &str,
    ) -> Result<Vec<ProviderAccountAlias>, MemoryError> {
        db::list_provider_account_aliases(self.connection(), account_id)
    }

    pub fn vault_replace_api_key_pool(
        &self,
        prefix: &str,
        entries: &[VaultEntry],
        rotation: &VaultKeyRotation,
    ) -> Result<Vec<String>, MemoryError> {
        replace_api_key_pool(self.connection(), prefix, entries, rotation)
    }

    pub fn commit(mut self) -> Result<(), MemoryError> {
        self.transaction
            .take()
            .expect("vault transaction is present until commit")
            .commit()?;
        Ok(())
    }
}

impl MemoryStore {
    /// Begin an immediate vault transaction so reads used for a policy
    /// decision and the resulting writes share one serialized critical
    /// section, including across independently opened CLI processes.
    pub fn begin_vault_transaction(&mut self) -> Result<VaultTransaction<'_>, MemoryError> {
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(VaultTransaction {
            transaction: Some(transaction),
        })
    }

    /// Begin an immediate Vault transaction through a shared store reference.
    /// This is reserved for legacy read-shaped callers that already perform
    /// Vault writes through `&MemoryStore`; SQLite rejects accidental nesting
    /// at runtime while the transaction still serializes cross-process writes.
    pub fn begin_vault_transaction_shared(&self) -> Result<VaultTransaction<'_>, MemoryError> {
        let transaction =
            rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Ok(VaultTransaction {
            transaction: Some(transaction),
        })
    }

    /// Begin a deferred read snapshot for read-only Vault scanners. All rows
    /// used to derive a publication revision share one SQLite snapshot, while
    /// callers retain compatibility with read-only database files. A later
    /// mutation fence must recheck the derived revision before publication.
    pub fn begin_vault_read_transaction_shared(&self) -> Result<VaultTransaction<'_>, MemoryError> {
        let transaction =
            rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        Ok(VaultTransaction {
            transaction: Some(transaction),
        })
    }

    // ─── Vault Entries ───────────────────────────────────────────────────────

    pub fn vault_access_state(&self) -> Result<VaultAccessState, MemoryError> {
        db::vault_access_state(&self.conn)
    }

    /// Capture the config and generation before owner-password verification.
    pub fn vault_unlock_context(&self) -> Result<(VaultConfig, VaultAccessState), MemoryError> {
        let tx = self.begin_vault_read_transaction_shared()?;
        let config = tx.vault_get_config()?.ok_or_else(|| {
            MemoryError::InvalidArg("Vault not initialized. Run `tachi vault init` first.".into())
        })?;
        let state = tx.vault_access_state()?;
        tx.commit()?;
        Ok((config, state))
    }

    /// Pause this database until a later, verified owner unlock. Each request fences
    /// any unlock that was still deriving its key when the owner pressed lock.
    pub fn vault_pause_access(&self) -> Result<VaultAccessState, MemoryError> {
        self.transition_vault_access(None)
    }

    /// Resume only the config and generation against which the password was verified.
    pub fn vault_resume_after_verification(
        &self,
        config: &VaultConfig,
        generation: u64,
    ) -> Result<VaultAccessState, MemoryError> {
        self.transition_vault_access(Some((config, generation)))
    }

    fn transition_vault_access(
        &self,
        verified: Option<(&VaultConfig, u64)>,
    ) -> Result<VaultAccessState, MemoryError> {
        let tx = self.begin_vault_transaction_shared()?;
        let current = tx.vault_access_state()?;
        if let Some((expected_config, generation)) = verified {
            if generation != current.generation
                || tx.vault_get_config()?.as_ref() != Some(expected_config)
            {
                return Err(MemoryError::InvalidArg(
                    "Vault changed while verifying unlock. Retry explicitly.".into(),
                ));
            }
            if !current.manually_locked {
                tx.commit()?;
                return Ok(current);
            }
        }
        if verified.is_none() && tx.vault_get_config()?.is_none() {
            return Err(MemoryError::InvalidArg(
                "Vault not initialized. Run `tachi vault init` first.".into(),
            ));
        }
        let state = VaultAccessState {
            manually_locked: verified.is_none(),
            generation: current.generation.checked_add(1).ok_or_else(|| {
                MemoryError::InvalidArg("Vault access generation exhausted".into())
            })?,
        };
        {
            let _write = db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
            db::write_vault_access_state(tx.connection(), state)?;
        }
        tx.commit()?;
        Ok(state)
    }

    /// Get vault configuration (returns None if not initialized).
    pub fn vault_get_config(&self) -> Result<Option<VaultConfig>, MemoryError> {
        db::vault_get_config(&self.conn)
    }

    /// Set vault configuration.
    pub fn vault_set_config(&self, config: &VaultConfig) -> Result<(), MemoryError> {
        db::vault_set_config(&self.conn, config)
    }

    /// Store or update an encrypted secret.
    pub fn vault_upsert_entry(&self, entry: &VaultEntry) -> Result<(), MemoryError> {
        db::vault_upsert_entry(&self.conn, entry)
    }

    /// Replace a logical API-key pool and its rotation row in one transaction.
    pub fn vault_replace_api_key_pool(
        &mut self,
        prefix: &str,
        entries: &[VaultEntry],
        rotation: &VaultKeyRotation,
    ) -> Result<Vec<String>, MemoryError> {
        let tx = self.conn.transaction()?;
        let removed = replace_api_key_pool(&tx, prefix, entries, rotation)?;
        tx.commit()?;
        Ok(removed)
    }

    /// Import a Vault sync bundle atomically.
    ///
    /// A sync bundle spans the singleton config row, encrypted entries, and
    /// rotation rows. Import callers must not leave a target Vault half-initialized
    /// if a later row fails validation or persistence.
    ///
    /// # Unchecked primitive — caller contract
    ///
    /// The `_unchecked` suffix is load-bearing (tachi#1110): this is a
    /// low-level storage primitive that writes `config` verbatim and does
    /// **not** validate `kdf_params`/`kdf_algorithm` for support. This crate
    /// (memcore) is a storage leaf and intentionally has no dependency on
    /// `vault-kit`'s KDF-parameter validation, so that check cannot live
    /// here (Refs kckylechen1/tachi#1106 layering ruling — memcore treats
    /// `kdf_params` as an opaque `String`).
    ///
    /// **Callers must validate the incoming `VaultConfig`'s `kdf_params`/
    /// `kdf_algorithm` via `vault-kit`'s `KdfParams` before calling this
    /// method.** Skipping that step can persist a Vault whose KDF is never
    /// unlockable — a day-one brick with no recovery path.
    ///
    /// This primitive is test-only. Production import is assembled through
    /// `VaultTransaction` by tachi-server's crypto-aware validating wrapper,
    /// so no production caller can accidentally persist an unchecked config.
    #[cfg(test)]
    pub fn vault_import_bundle_unchecked(
        &mut self,
        config: &VaultConfig,
        entries: &[VaultEntry],
        rotations: &[VaultKeyRotation],
    ) -> Result<(), MemoryError> {
        let tx = self.conn.transaction()?;
        db::vault_set_config(&tx, config)?;
        for entry in entries {
            db::vault_upsert_entry(&tx, entry)?;
        }
        for rotation in rotations {
            db::vault_set_rotation(&tx, rotation)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Get a secret by name (returns None if not found).
    pub fn vault_get_entry(&self, name: &str) -> Result<Option<VaultEntry>, MemoryError> {
        db::vault_get_entry(&self.conn, name)
    }

    /// List all secrets.
    pub fn vault_list_entries(&self) -> Result<Vec<VaultEntry>, MemoryError> {
        db::vault_list_entries(&self.conn)
    }

    /// List vault entry names with `updated_at` only (no ciphertext/nonce).
    pub fn vault_list_entry_timestamps(&self) -> Result<Vec<(String, String)>, MemoryError> {
        db::vault_list_entry_timestamps(&self.conn)
    }

    /// List secrets filtered by type.
    pub fn vault_list_entries_by_type(
        &self,
        secret_type: &str,
    ) -> Result<Vec<VaultEntry>, MemoryError> {
        db::vault_list_entries_by_type(&self.conn, secret_type)
    }

    /// Delete a secret by name. Returns true if deleted, false if not found.
    pub fn vault_delete_entry(&self, name: &str) -> Result<bool, MemoryError> {
        db::vault_delete_entry(&self.conn, name)
    }

    /// Touch a secret (update accessed_at and increment access_count). Returns
    /// the post-touch access_count from a single UPDATE...RETURNING so callers
    /// don't race a follow-up SELECT.
    pub fn vault_touch_entry(&self, name: &str) -> Result<i64, MemoryError> {
        db::vault_touch_entry(&self.conn, name)
    }

    /// Touch all named secrets in one atomic SQLite transaction. The bounded
    /// loop deliberately lives inside that single transaction so a missing
    /// entry or database failure rolls back every access-count increment.
    pub fn vault_touch_entries_atomic(&mut self, names: &[String]) -> Result<(), MemoryError> {
        let tx = self.conn.transaction()?;
        for name in names {
            db::vault_touch_entry(&tx, name)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Insert a vault audit record.
    pub fn vault_insert_audit(
        &self,
        timestamp: &str,
        operation: &str,
        secret_name: Option<&str>,
        success: bool,
        detail: Option<&str>,
    ) -> Result<(), MemoryError> {
        db::vault_insert_audit(
            &self.conn,
            timestamp,
            operation,
            secret_name,
            success,
            detail,
        )
    }

    /// Count total number of secrets.
    pub fn vault_count_entries(&self) -> Result<i64, MemoryError> {
        db::vault_count_entries(&self.conn)
    }

    /// Check if a secret exists.
    pub fn vault_entry_exists(&self, name: &str) -> Result<bool, MemoryError> {
        db::vault_entry_exists(&self.conn, name)
    }

    // ─── Key Rotation ────────────────────────────────────────────────────────

    /// Get rotation state for a prefix.
    pub fn vault_get_rotation(
        &self,
        prefix: &str,
    ) -> Result<Option<VaultKeyRotation>, MemoryError> {
        db::vault_get_rotation(&self.conn, prefix)
    }

    /// Set rotation state for a prefix.
    pub fn vault_set_rotation(&self, rotation: &VaultKeyRotation) -> Result<(), MemoryError> {
        db::vault_set_rotation(&self.conn, rotation)
    }

    /// List all rotation configurations.
    pub fn vault_list_rotations(&self) -> Result<Vec<VaultKeyRotation>, MemoryError> {
        db::vault_list_rotations(&self.conn)
    }

    // ─── Key Health Ledger ────────────────────────────────────────────────────

    /// Insert or update one key-health row in the runtime ledger.
    pub fn vault_upsert_key_health(&self, health: &VaultKeyHealth) -> Result<(), MemoryError> {
        db::vault_upsert_key_health(&self.conn, health)
    }

    /// Read one key-health row.
    pub fn vault_get_key_health(
        &self,
        logical_name: &str,
        key_id: &str,
    ) -> Result<Option<VaultKeyHealth>, MemoryError> {
        db::vault_get_key_health(&self.conn, logical_name, key_id)
    }

    /// List key-health rows, optionally scoped by logical key name.
    pub fn vault_list_key_health(
        &self,
        logical_name: Option<&str>,
    ) -> Result<Vec<VaultKeyHealth>, MemoryError> {
        db::vault_list_key_health(&self.conn, logical_name)
    }
}

fn replace_api_key_pool(
    conn: &Connection,
    prefix: &str,
    entries: &[VaultEntry],
    rotation: &VaultKeyRotation,
) -> Result<Vec<String>, MemoryError> {
    let all_existing_entries = db::vault_list_entries(conn)?;
    crate::vault::validate_api_key_rotation_members(&all_existing_entries, prefix)
        .map_err(MemoryError::InvalidArg)?;
    let existing_entries = db::vault_list_entries_by_type(conn, SECRET_TYPE_API_KEY)?;
    let mut surplus_members: Vec<String> = existing_entries
        .iter()
        .filter(|entry| {
            api_key_pool_member_index(&entry.name, prefix).is_some_and(|idx| idx > entries.len())
        })
        .map(|entry| entry.name.clone())
        .collect();
    surplus_members.sort();
    if !surplus_members.is_empty() {
        return Err(MemoryError::InvalidArg(format!(
            "refusing API-key pool shrink for '{prefix}': default replacement would delete surplus members [{}]; archive or remove those named members explicitly",
            surplus_members.join(", ")
        )));
    }

    for entry in entries {
        let mut entry = entry.clone();
        if db::vault_entry_exists(conn, &entry.name)? {
            entry.created_at.clear();
        }
        db::vault_upsert_entry(conn, &entry)?;
    }

    db::vault_set_rotation(conn, rotation)?;
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[path = "vault_failure_injection.rs"]
    mod failure_injection;

    #[test]
    fn owner_pause_fences_verified_unlocks_across_store_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.sqlite");
        let name = path.to_str().unwrap();
        let first = MemoryStore::open(name).unwrap();
        let config = VaultConfig::default();
        first.vault_set_config(&config).unwrap();
        let (_, original) = first.vault_unlock_context().unwrap();
        let paused = first.vault_pause_access().unwrap();
        drop(first);

        let second = MemoryStore::open(name).unwrap();
        assert!(second
            .vault_access_state()
            .unwrap()
            .ensure_active()
            .is_err());
        assert!(second
            .vault_resume_after_verification(&config, original.generation)
            .is_err());
        let later_pause = second.vault_pause_access().unwrap();
        assert!(second
            .vault_resume_after_verification(&config, paused.generation)
            .is_err());

        let different_config = VaultConfig {
            salt: "replaced".into(),
            ..config.clone()
        };
        assert!(second
            .vault_resume_after_verification(&different_config, later_pause.generation)
            .is_err());
        let resumed = second
            .vault_resume_after_verification(&config, later_pause.generation)
            .unwrap();
        assert!(resumed.ensure_same_active(original.generation).is_err());
        assert_eq!(
            MemoryStore::open_read_only(name)
                .unwrap()
                .vault_access_state()
                .unwrap(),
            resumed
        );
        resumed.ensure_active().unwrap();
    }

    #[test]
    fn pause_without_config_is_refused_without_persisting_custody() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.sqlite");
        let name = path.to_str().unwrap();
        let first = MemoryStore::open(name).unwrap();
        let original = first.vault_access_state().unwrap();
        let refused = first.vault_pause_access().unwrap_err();
        assert!(matches!(
            refused,
            MemoryError::InvalidArg(ref message) if message.contains("not initialized")
        ));
        drop(first);

        let second = MemoryStore::open(name).unwrap();
        assert_eq!(second.vault_get_config().unwrap(), None);
        assert_eq!(second.vault_access_state().unwrap(), original);
    }

    #[test]
    fn generic_hard_state_cannot_pause_or_resume_a_vault() {
        let store = MemoryStore::open_in_memory().unwrap();
        store.vault_set_config(&VaultConfig::default()).unwrap();
        let namespace = "vault_local_access";
        assert!(store
            .insert_state_if_absent(namespace, "session", "false")
            .is_err());
        let paused = store.vault_pause_access().unwrap();
        assert!(store.set_state(namespace, "session", "false").is_err());
        assert!(store
            .set_state_if_version(namespace, "session", "false", 1)
            .is_err());
        assert!(store.delete_state(namespace, "session").is_err());
        assert_eq!(store.vault_access_state().unwrap(), paused);
    }

    fn test_entry(name: &str) -> VaultEntry {
        VaultEntry {
            name: name.to_string(),
            encrypted_value: format!("{name}-ciphertext"),
            nonce: format!("{name}-nonce"),
            secret_type: SECRET_TYPE_API_KEY.to_string(),
            description: "test pool member".to_string(),
            allowed_agents: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            accessed_at: String::new(),
            access_count: 0,
        }
    }

    fn test_rotation(prefix: &str, total_keys: i64) -> VaultKeyRotation {
        VaultKeyRotation {
            prefix: prefix.to_string(),
            current_index: 1,
            total_keys,
            rotation_strategy: "round_robin".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn vault_read_snapshot_transaction_works_on_read_only_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("memory.db");
        let writable = MemoryStore::open(path.to_str().expect("UTF-8 path")).expect("open store");
        writable
            .vault_upsert_entry(&test_entry("READ_ONLY_API_KEY"))
            .expect("seed entry");
        drop(writable);

        let read_only = MemoryStore::open_read_only(path.to_str().expect("UTF-8 path"))
            .expect("open read-only store");
        let transaction = read_only
            .begin_vault_read_transaction_shared()
            .expect("begin read snapshot");
        assert!(transaction
            .vault_get_entry("READ_ONLY_API_KEY")
            .expect("read entry")
            .is_some());
        transaction.commit().expect("commit read snapshot");
    }

    /// Metadata-only timestamp listing must not require ciphertext fields and
    /// must preserve the same ordering and timestamps as the full entry list.
    #[test]
    fn vault_list_entry_timestamps_returns_name_and_updated_at_only() {
        let store = MemoryStore::open_in_memory().expect("open test store");
        let mut a = test_entry("ALPHA_KEY");
        a.encrypted_value = "ciphertext-must-not-be-required".to_string();
        a.nonce = "nonce-must-not-be-required".to_string();
        let b = test_entry("BETA_KEY");
        store.vault_upsert_entry(&a).expect("upsert a");
        store.vault_upsert_entry(&b).expect("upsert b");

        let timestamps = store
            .vault_list_entry_timestamps()
            .expect("list timestamps");
        assert_eq!(
            timestamps
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec!["ALPHA_KEY", "BETA_KEY"]
        );
        assert!(
            timestamps
                .iter()
                .all(|(_, updated_at)| !updated_at.is_empty()),
            "updated_at must be populated"
        );

        // Discrimination: narrow listing must agree with full-list metadata
        // without forcing callers to materialize ciphertext fields.
        let full = store.vault_list_entries().expect("full list");
        let from_full: Vec<(String, String)> =
            full.into_iter().map(|e| (e.name, e.updated_at)).collect();
        assert_eq!(timestamps, from_full);
    }

    /// tachi#1110: `vault_import_bundle_unchecked` is a storage-leaf
    /// primitive with no `vault-kit` dependency (the #1106 layering ruling),
    /// so it has no opinion on whether `kdf_params`/`kdf_algorithm` are a
    /// *supported* KDF profile — it persists whatever `VaultConfig` it is
    /// given verbatim. That is the documented contract the `_unchecked`
    /// suffix names; the validating gate lives one layer up, in
    /// `tachi-server`'s `bootstrap::vault_sync::import_validated_vault_bundle`
    /// (which memcore cannot see or depend on).
    ///
    /// Structural-discrimination note: this is a rename, not new persistence
    /// logic — the primitive had this exact no-validation behavior under its
    /// pre-#1110 name `vault_import_bundle` too, so there is no prior
    /// revision of this method that behaved differently to diff against
    /// (behavioral-red-then-green is not applicable to a pure rename). This
    /// test instead pins the contract the new name asserts, so a future
    /// change that quietly adds validation here (which would violate the
    /// #1106 layering ruling by requiring a `vault-kit` dependency) goes red.
    #[test]
    fn vault_import_bundle_unchecked_persists_unsupported_kdf_params_raw() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let config = VaultConfig {
            salt: "salt".to_string(),
            verifier: "verifier".to_string(),
            kdf_algorithm: "not-a-real-algorithm".to_string(),
            kdf_params: r#"{"m":1,"t":1,"p":1}"#.to_string(),
            cipher: crate::vault::VaultCipher::Aes256Gcm,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };

        store
            .vault_import_bundle_unchecked(&config, &[], &[])
            .expect(
                "unchecked primitive must persist an unsupported KDF profile without validating it",
            );

        let stored = store
            .vault_get_config()
            .expect("read back config")
            .expect("config row must exist after import");
        assert_eq!(
            stored.kdf_algorithm, "not-a-real-algorithm",
            "unchecked primitive must write kdf_algorithm verbatim, no validation"
        );
        assert_eq!(
            stored.kdf_params, r#"{"m":1,"t":1,"p":1}"#,
            "unchecked primitive must write kdf_params verbatim, no validation"
        );
    }

    #[test]
    fn vault_replace_api_key_pool_refuses_to_delete_surplus_members() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        store
            .vault_replace_api_key_pool(
                "SHRINK_API_KEY",
                &[
                    test_entry("SHRINK_API_KEY_1"),
                    test_entry("SHRINK_API_KEY_2"),
                ],
                &test_rotation("SHRINK_API_KEY", 2),
            )
            .expect("seed pool");

        let err = store
            .vault_replace_api_key_pool(
                "SHRINK_API_KEY",
                &[test_entry("SHRINK_API_KEY_1")],
                &test_rotation("SHRINK_API_KEY", 1),
            )
            .expect_err("default pool replacement must refuse to delete a surplus member");

        assert!(err.to_string().contains("SHRINK_API_KEY_2"), "{err}");
        assert!(store
            .vault_get_entry("SHRINK_API_KEY_1")
            .expect("read retained member")
            .is_some());
        assert!(store
            .vault_get_entry("SHRINK_API_KEY_2")
            .expect("read protected surplus member")
            .is_some());
        assert_eq!(
            store
                .vault_get_rotation("SHRINK_API_KEY")
                .expect("read rotation")
                .expect("rotation exists")
                .total_keys,
            2,
            "refused shrink must leave the existing rotation untouched"
        );
    }

    /// `vault_touch_entries_atomic` is the batch that #1393 introduced so a
    /// provider-pool load records every member's access in one transaction.
    /// Its whole point is all-or-nothing, so the rollback needs a test that can
    /// actually run: injecting the failure with `CREATE TEMP TRIGGER` cannot,
    /// because `install_reserved_reference_authorizer` denies DDL on these
    /// connections — a fixture built that way fails with `not authorized`
    /// before it ever reaches the code under test.
    ///
    /// A missing name is a deterministic failure with no DDL at all:
    /// `vault_touch_entry` reads its post-touch count via `RETURNING`, so an
    /// UPDATE that matches no row surfaces as `QueryReturnedNoRows`.
    #[test]
    fn vault_touch_entries_atomic_rolls_back_every_touch_when_one_name_is_missing() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        for name in ["TOUCH_ROLLBACK_1", "TOUCH_ROLLBACK_2"] {
            store
                .vault_upsert_entry(&test_entry(name))
                .expect("seed entry");
        }
        store
            .vault_touch_entry("TOUCH_ROLLBACK_1")
            .expect("first touch succeeds");
        let baseline = |store: &MemoryStore, name: &str| {
            store
                .vault_get_entry(name)
                .expect("read entry")
                .expect("entry exists")
                .access_count
        };
        let before_1 = baseline(&store, "TOUCH_ROLLBACK_1");
        let before_2 = baseline(&store, "TOUCH_ROLLBACK_2");
        assert_eq!(before_1, 1, "fixture: first member was touched once");
        assert_eq!(before_2, 0);

        let err = store
            .vault_touch_entries_atomic(&[
                "TOUCH_ROLLBACK_1".to_string(),
                "TOUCH_ROLLBACK_2".to_string(),
                "TOUCH_ROLLBACK_ABSENT".to_string(),
            ])
            .expect_err("a name with no row must fail the batch");
        assert!(
            !err.to_string().is_empty(),
            "the batch must surface the underlying failure"
        );

        assert_eq!(
            baseline(&store, "TOUCH_ROLLBACK_1"),
            before_1,
            "the successful earlier touch in the same batch must roll back"
        );
        assert_eq!(
            baseline(&store, "TOUCH_ROLLBACK_2"),
            before_2,
            "no member may keep a partial increment"
        );
    }
}
