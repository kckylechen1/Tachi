use crate::vault_crypto as crypto;
use crate::vault_ops::ctx::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const VAULT_UNLOCK_MAX_FAILED_ATTEMPTS: u32 = 5;
const VAULT_UNLOCK_LOCKOUT_SECS: u64 = 300;

#[derive(Clone, Copy)]
enum ProviderRefreshOwner {
    AutoUnlock,
    Caller,
}

fn remaining_lockout_seconds(until: Instant) -> u64 {
    let remaining = until.saturating_duration_since(Instant::now());
    let secs = remaining.as_secs();
    if remaining.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    }
}

fn clear_cached_vault_state_locked(v: &mut memory_server_runtime::VaultState) {
    let _ = v.key.take();
    v.unlock_time = None;
}

/// Clear ONLY the vault master key and unlock time — NOT provider secrets.
///
/// Provider secrets are materialized from the vault at unlock time and have a
/// lifecycle independent of the master key. Auto-lock is about preventing the
/// master key from residing in memory long-term, NOT about stopping the service
/// from working. Clearing provider secrets on auto-lock breaks headless daemons
/// (e.g. production Linux routers without Keychain) with no recovery path.
pub(super) fn clear_vault_key_only(server: &impl VaultCtx) {
    let mut v = server.vault_write();
    clear_cached_vault_state_locked(&mut v);
}

/// Full clear: vault key + unlock time + provider secrets.
/// Used ONLY by user-initiated `vault lock`, where the user explicitly wants
/// everything purged.
pub(super) fn clear_cached_vault_state(server: &impl VaultCtx) -> Result<(), String> {
    server.llm().clear_provider_secrets_with_custody(|| {
        server.with_global_store(|store| store.vault_pause_access().map_err(|e| e.to_string()))?;
        clear_vault_key_only(server);
        Ok(())
    })
}

pub(super) fn maybe_auto_lock_vault(server: &impl VaultCtx) -> bool {
    let mut v = server.vault_write();
    let expired = v.auto_lock_expired();
    if expired {
        clear_cached_vault_state_locked(&mut v);
    }
    expired
}

/// Attempt a Keychain auto-unlock after a locked-access was observed.
///
/// Returns `Ok(true)` if the vault was auto-unlocked (caller should retry),
/// `Ok(false)` for a benign miss (no keychain entry / vault not initialized /
/// transient keychain failure — indistinguishable from "still locked" is
/// acceptable here), or `Err(_)` for a REAL failure surfaced by
/// `auto_unlock_vault_from_keychain` (e.g. a stored kdf_params format error
/// or "keychain password does not match vault") so the caller can propagate a
/// distinguishable message instead of masking it as "Vault is locked"
/// (tachi#1080). Real failures are logged at `warn!` (not `debug!`) with the
/// full message.
fn try_keychain_auto_unlock_after_locked_access(
    server: &impl VaultCtx,
    reason: &str,
    refresh_owner: ProviderRefreshOwner,
) -> Result<bool, String> {
    let result = match refresh_owner {
        ProviderRefreshOwner::Caller => server.auto_unlock_vault_key_from_keychain(),
        ProviderRefreshOwner::AutoUnlock => server.auto_unlock_vault_from_keychain(),
    };
    match result {
        Ok(true) => Ok(true),
        Ok(false) => Ok(false),
        Err(err) => {
            tracing::warn!(
                "[vault] keychain auto-unlock after locked access FAILED — not a transient miss \
                 ({reason}); surfacing the real error instead of masking it as 'Vault is locked': \
                 {err}"
            );
            Err(err)
        }
    }
}

/// Check if vault is unlocked and run work with a borrowed cached key.
pub(super) fn with_vault_key<T>(
    server: &impl VaultCtx,
    f: impl FnOnce(&[u8; 32]) -> Result<T, String>,
) -> Result<T, String> {
    with_vault_key_inner(server, ProviderRefreshOwner::AutoUnlock, f)
}

/// Borrow the Vault key while an outer provider materialization transaction
/// owns provider refresh. A locked Vault may install its Keychain key, but the
/// outer transaction performs the sole cache refresh after this loader returns.
pub(super) fn with_vault_key_for_provider_refresh<T>(
    server: &impl VaultCtx,
    f: impl FnOnce(&[u8; 32]) -> Result<T, String>,
) -> Result<T, String> {
    with_vault_key_inner(server, ProviderRefreshOwner::Caller, f)
}

/// Inference can only reuse the daemon's current unlock session. The transaction
/// checks the same session again before it commits the selected API credential.
pub(super) fn inference_key_snapshot(
    server: &impl VaultCtx,
    access_generation: u64,
) -> Result<(crate::CachedVaultKey, Instant), String> {
    let mut vault = server.vault_write();
    if vault.access_generation != access_generation {
        return Err("Vault session changed".into());
    }
    let generation = current_unlock(&mut vault)?;
    let key = vault.key.as_ref().ok_or("Vault locked")?;
    Ok((crate::CachedVaultKey::copy_from(key.bytes()), generation))
}

pub(super) fn current_unlock(
    vault: &mut memory_server_runtime::VaultState,
) -> Result<Instant, String> {
    if vault.auto_lock_expired() {
        clear_cached_vault_state_locked(vault);
    }
    vault
        .unlock_time
        .filter(|_| vault.key.is_some())
        .ok_or_else(|| "Vault locked".into())
}

fn with_vault_key_inner<T>(
    server: &impl VaultCtx,
    refresh_owner: ProviderRefreshOwner,
    f: impl FnOnce(&[u8; 32]) -> Result<T, String>,
) -> Result<T, String> {
    let mut attempted_auto_unlock = false;

    let key_bytes = loop {
        let access = server.with_global_store_read(|store| {
            store.vault_access_state().map_err(|err| err.to_string())
        })?;
        access.ensure_active().map_err(|err| err.to_string())?;
        let key_result: Result<[u8; 32], String> =
            {
                let mut v = server.vault_write();
                if v.access_generation != access.generation {
                    clear_cached_vault_state_locked(&mut v);
                }
                match v.unlock_time {
                    None => Err("Vault is locked. Run `tachi vault unlock` first.".to_string()),
                    Some(_) if v.auto_lock_expired() => {
                        clear_cached_vault_state_locked(&mut v);
                        Err("Vault auto-locked. Run `tachi vault unlock` first.".to_string())
                    }
                    Some(_) => v.key.as_ref().map(|key| *key.bytes()).ok_or_else(|| {
                        "Vault is locked. Run `tachi vault unlock` first.".to_string()
                    }),
                }
            };

        match key_result {
            Ok(key) => break Ok(key),
            Err(reason) if !attempted_auto_unlock => {
                attempted_auto_unlock = true;
                match try_keychain_auto_unlock_after_locked_access(server, &reason, refresh_owner) {
                    Ok(true) => continue,
                    Ok(false) => break Err(reason),
                    // A real auto-unlock failure (e.g. stored kdf_params
                    // format error, or "keychain password does not match
                    // vault") — propagate the distinguishable message instead
                    // of masking it as "Vault is locked" (tachi#1080).
                    Err(auto_err) => break Err(auto_err),
                }
            }
            Err(reason) => {
                break Err(reason);
            }
        }
    };

    let mut key_bytes = key_bytes?;
    let result = f(&key_bytes);
    crypto::zero_key(&mut key_bytes);
    result
}

pub(super) fn ensure_vault_unlocked(server: &impl VaultCtx) -> Result<(), String> {
    with_vault_key(server, |_| Ok(()))
}

/// Check if vault is initialized.
pub(super) fn is_vault_initialized(server: &impl VaultCtx) -> Result<bool, String> {
    server
        .with_global_store_read(|store| store.vault_get_config().map_err(|e| e.to_string()))
        .map(|opt| opt.is_some())
}

/// Unlock attempts take turns. An attempt is admitted, derives its key and
/// records its failure while it holds the turn, so an attempt that queued up
/// just before a lockout engaged meets that lockout instead of running a key
/// derivation the limit no longer allows. The derivation task owns the turn,
/// so a caller that goes away mid-derivation releases nothing early.
pub(super) static UNLOCK_ADMISSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn ensure_vault_unlock_allowed(server: &impl VaultCtx) -> Result<(), String> {
    let v = server.vault_read();
    if let Some(until) = v.failed_attempts.1 {
        if Instant::now() < until {
            return Err(format!(
                "Vault unlock temporarily locked. Try again in {} seconds.",
                remaining_lockout_seconds(until)
            ));
        }
    }
    Ok(())
}

/// Admit the attempt that holds the turn. A lockout that has ended grants
/// nothing: the failed count stays until a password verifies, so the next
/// miss relocks at once instead of handing out the budget again. A refused
/// password was never tested; it is zeroed before it is dropped.
pub(super) fn admit_unlock_turn(
    server: &impl VaultCtx,
    password: &mut String,
) -> Result<(), String> {
    if let Err(err) = ensure_vault_unlock_allowed(server) {
        crypto::zero_string(password);
        return Err(err);
    }
    Ok(())
}

pub(super) fn record_vault_unlock_failure(server: &impl VaultCtx) -> Result<String, String> {
    let mut v = server.vault_write();
    v.failed_attempts.0 = v.failed_attempts.0.saturating_add(1);
    if v.failed_attempts.0 >= VAULT_UNLOCK_MAX_FAILED_ATTEMPTS {
        let until = Instant::now() + Duration::from_secs(VAULT_UNLOCK_LOCKOUT_SECS);
        v.failed_attempts.1 = Some(until);
        return Err(format!(
            "Too many failed vault unlock attempts. Try again in {} seconds.",
            remaining_lockout_seconds(until)
        ));
    }
    Err("Wrong password".to_string())
}

#[cfg(unix)]
pub(super) fn read_unlock_password_fifo(home: &Path, path: &str) -> Result<String, String> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let path = PathBuf::from(path);
    let unlock_dir = home.join("runtime").join("vault-unlock");
    let expected_parent = unlock_dir
        .canonicalize()
        .map_err(|e| format!("unlock FIFO directory is not available: {e}"))?;
    let actual_parent = path
        .parent()
        .ok_or_else(|| "unlock FIFO path has no parent".to_string())?
        .canonicalize()
        .map_err(|e| format!("unlock FIFO parent is not available: {e}"))?;
    if actual_parent != expected_parent {
        return Err("unlock FIFO path is outside the Tachi runtime unlock directory".to_string());
    }
    let parent_meta = std::fs::metadata(&actual_parent)
        .map_err(|e| format!("unlock FIFO parent metadata failed: {e}"))?;
    if parent_meta.permissions().mode() & 0o077 != 0 {
        return Err(
            "unlock FIFO directory permissions must not allow group/other access".to_string(),
        );
    }

    let mut should_remove_fifo = false;
    let result = (|| {
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| format!("unlock FIFO path contains interior NUL: {e}"))?;
        // SAFETY: `c_path` is a valid NUL-terminated CString that outlives the
        // call. `open` only reads the path string and returns an integer fd; it
        // hands no pointers back into Rust memory. The parent directory's mode
        // was checked above (0o700, owner-only) so the path is not a symlink
        // follow hazard (O_NOFOLLOW is also set).
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Err(format!(
                "open unlock FIFO failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is a valid open descriptor (checked ≥ 0 above).
        // `stat.as_mut_ptr()` is a valid, exclusive `*mut MaybeUninit<stat>`;
        // fstat writes a fully-initialized `stat` into it. No aliasing: the
        // MaybeUninit is local and not referenced elsewhere.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: `fd` is a valid open descriptor owned only by this scope;
            // closing it here releases the kernel resource. After this we
            // neither read nor close `fd` again on this path.
            unsafe {
                libc::close(fd);
            }
            return Err(format!("unlock FIFO fstat failed: {err}"));
        }
        // SAFETY: fstat returned 0 above, so `stat` is fully initialized.
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFIFO {
            // SAFETY: same as the fstat-failure branch — valid, exclusively-owned fd.
            unsafe {
                libc::close(fd);
            }
            return Err("unlock password path must be a FIFO".to_string());
        }
        if stat.st_mode & 0o077 != 0 {
            // SAFETY: same as the fstat-failure branch — valid, exclusively-owned fd.
            unsafe {
                libc::close(fd);
            }
            return Err("unlock FIFO permissions must not allow group/other access".to_string());
        }
        should_remove_fifo = true;

        // SAFETY: `fd` is a valid, exclusively-owned open descriptor (opened
        // and validated above, not yet wrapped in any `File`). `from_raw_fd`
        // takes single ownership: after this the descriptor is managed by
        // `file`, which will close it on drop — so there is no double-close
        // hazard on this path.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 512];
        let read_result = loop {
            match file.read(&mut buffer) {
                Ok(0) if !bytes.is_empty() => break Ok(()),
                Ok(0) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(0) => break Err("timed out waiting for unlock FIFO password".to_string()),
                Ok(n) => {
                    bytes.extend_from_slice(&buffer[..n]);
                    if bytes.len() > 4096 {
                        break Err("unlock FIFO password exceeded maximum length".to_string());
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::Interrupted =>
                {
                    if std::time::Instant::now() >= deadline {
                        break Err("timed out waiting for unlock FIFO password".to_string());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => break Err(format!("read unlock FIFO failed: {err}")),
            }
        };
        crypto::zero_bytes(&mut buffer);
        if let Err(err) = read_result {
            crypto::zero_bytes(&mut bytes);
            return Err(err);
        }
        crypto::decode_utf8_zeroizing(bytes, "unlock FIFO password is not valid UTF-8")
    })();
    if should_remove_fifo {
        let _ = std::fs::remove_file(&path);
    }
    let password = result?;
    if password.is_empty() {
        return Err("unlock FIFO did not contain a password".to_string());
    }
    Ok(password)
}

#[cfg(not(unix))]
pub(super) fn read_unlock_password_fifo(_home: &Path, _path: &str) -> Result<String, String> {
    Err("unlock password FIFO transport is only supported on Unix".to_string())
}
