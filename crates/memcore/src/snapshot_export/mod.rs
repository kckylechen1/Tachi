//! Read-only ordinary-memory snapshots. No store admission or migration on the source.
mod inspect;
mod manifest;
mod reader;
mod selection;

pub use inspect::SchemaCapabilities;
pub use manifest::{
    import_and_verify_snapshot, ExportManifest, SnapshotSink, SnapshotVerificationReport,
};
pub use reader::SnapshotReader;
pub use selection::{ExportSelection, ReferencePolicy};

#[derive(Debug, Clone, Copy)]
pub enum ReadOnlyPolicy {
    /// Follow committed WAL frames using SQLite's normal locking.
    StrictReadOnly,
    /// Caller guarantees a quiescent, standalone database. Beside it, a `-wal`
    /// with frames is refused, checkpointed or not, since an immutable open
    /// cannot tell the two apart; a rollback journal is refused while SQLite
    /// would recover it.
    Immutable,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot file does not exist: {0}")]
    MissingFile(std::path::PathBuf),
    #[error(
        "snapshot has a write-ahead log with frames or a rollback journal to recover beside it: {0}; checkpoint and truncate the log, or let a writable connection recover the journal, before an immutable open"
    )]
    PendingWrites(std::path::PathBuf),
    #[error(
        "unsupported snapshot schema version {0} (expected Portable 41/44/49 or Product 48/49)"
    )]
    UnsupportedVersion(i64),
    #[error("corrupt or incomplete snapshot schema: {0}")]
    InvalidSchema(String),
    #[error("memory {0} references unselected or missing memory {1}")]
    DanglingReference(String, String),
    #[error("reference from {0} crosses authorized domains")]
    UnauthorizedReference(String),
    #[error("typed record export refused: {0}")]
    TypedRecords(&'static str),
    #[error("snapshot verification failed: {0}")]
    VerificationMismatch(&'static str),
    #[error("snapshot I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("snapshot SQLite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("snapshot JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("snapshot store: {0}")]
    Store(#[from] crate::MemoryError),
}

#[cfg(test)]
mod tests;
