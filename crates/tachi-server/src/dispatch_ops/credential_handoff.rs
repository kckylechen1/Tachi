//! Bind a credential-bearing dispatch to the unlock generation in which it started.
use crate::MemoryServer;
use std::io;

#[derive(Clone)]
pub(super) struct CredentialHandoff {
    pub(super) server: MemoryServer,
    pub(super) generation: u64,
}

tokio::task_local! {
    // Scope this to the dispatch that owns the env. Managed subprocesses
    // that move to a nested Tokio task explicitly carry the same fence.
    pub(super) static HANDOFF: Option<CredentialHandoff>;
}

/// Serialize just the OS handoff with owner lock, releasing the transaction
/// before waiting for a probe response or a worker to exit.
pub(super) fn admit<T>(handoff: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let guard = HANDOFF.try_with(Clone::clone).ok().flatten();
    let Some(guard) = guard else { return handoff() };
    guard
        .server
        .with_global_store(|store| {
            store
                .verify_opened_physical_db_identity(&guard.server.global_db_path_buf())
                .map_err(|e| e.to_string())?;
            let tx = store.begin_vault_transaction().map_err(|e| e.to_string())?;
            tx.vault_access_state()
                .and_then(|access| access.ensure_same_active(guard.generation))
                .map_err(|e| e.to_string())?;
            // Read-only admission; dropping the immediate transaction releases
            // the writer reservation after the side effect, even on I/O failure.
            let result = handoff();
            drop(tx);
            Ok(result)
        })
        .map_err(io::Error::other)?
}
