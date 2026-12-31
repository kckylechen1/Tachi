use super::{
    inspect, ExportManifest, ExportSelection, ReadOnlyPolicy, SchemaCapabilities, SnapshotError,
    SnapshotSink,
};
use crate::{db, MemoryEntry, PortableImportEntry};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct SnapshotReader {
    conn: Connection,
}

impl SnapshotReader {
    pub fn open_strict(source: &Path, policy: ReadOnlyPolicy) -> Result<Self, SnapshotError> {
        let path = fs::canonicalize(source).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => SnapshotError::MissingFile(source.to_owned()),
            _ => SnapshotError::Io(e),
        })?;
        if !path.is_file() {
            return Err(SnapshotError::InvalidSchema(
                "expected a regular database file".into(),
            ));
        }
        db::register_sqlite_vec();
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match policy {
            ReadOnlyPolicy::StrictReadOnly => Connection::open_with_flags(path, flags)?,
            ReadOnlyPolicy::Immutable => {
                refuse_pending_writes(&path)?;
                let mut uri = url::Url::from_file_path(path)
                    .map_err(|_| SnapshotError::InvalidSchema("invalid file URI".into()))?;
                uri.set_query(Some("mode=ro&immutable=1"));
                Connection::open_with_flags(uri.as_str(), flags | OpenFlags::SQLITE_OPEN_URI)?
            }
        };
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
        // Force SQLite to acquire a read lock now, including WAL sidecar checks.
        conn.query_row("PRAGMA user_version", [], |_| Ok(()))?;
        Ok(Self { conn })
    }

    pub fn inspect(&self) -> Result<SchemaCapabilities, SnapshotError> {
        let tx = self.conn.unchecked_transaction()?;
        inspect::inspect(&tx)
    }

    pub fn export_entries(
        &self,
        selection: &ExportSelection,
    ) -> Result<(Vec<PortableImportEntry>, ExportManifest), SnapshotError> {
        selection.domains.validate()?;
        let tx = self.conn.unchecked_transaction()?;
        let schema = inspect::inspect(&tx)?;
        if selection.include_typed_records {
            return Err(SnapshotError::TypedRecords(if schema.has_typed_erasure {
                "v1 supports ordinary memories only"
            } else {
                "missing typed-record erasure support"
            }));
        }
        let mut rows = BTreeMap::new();
        let mut excluded = HashSet::new();
        let mut stmt = tx.prepare(&format!("SELECT {} FROM memories", inspect::COLUMNS))?;
        let mut cursor = stmt.query([])?;
        while let Some(row) = cursor.next()? {
            let id: String = row.get("id")?;
            if rows.contains_key(&id) || excluded.contains(&id) {
                return Err(SnapshotError::InvalidSchema(format!("duplicate id {id}")));
            }
            if selection
                .domains
                .allows(row.get::<_, Option<String>>("domain")?.as_deref())
            {
                rows.insert(id, decode(row)?);
            } else {
                excluded.insert(id);
            }
        }
        let mut entries = selection.select(rows, excluded)?;
        if schema.has_vectors && selection.include_vectors {
            let mut vectors = tx.prepare("SELECT embedding FROM memories_vec WHERE id=?1")?;
            for import in &mut entries {
                let blob: Option<Vec<u8>> = vectors
                    .query_row([&import.entry.id], |r| r.get(0))
                    .optional()?;
                if let Some(bytes) = blob {
                    if bytes.len() != 4096 {
                        return Err(SnapshotError::InvalidSchema(format!(
                            "expected 1024 floats for {}",
                            import.entry.id
                        )));
                    }
                    import.entry.vector = Some(
                        bytes
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .copied()
                            .map(f32::from_le_bytes)
                            .collect(),
                    );
                }
            }
        }
        let manifest = ExportManifest::new(
            &entries,
            schema.schema_version,
            schema.profile,
            schema.has_vectors,
            selection,
        )?;
        Ok((entries, manifest))
    }

    pub fn export(
        &self,
        selection: &ExportSelection,
        sink: &mut dyn SnapshotSink,
    ) -> Result<ExportManifest, SnapshotError> {
        let (entries, manifest) = self.export_entries(selection)?;
        sink.write(&entries, &manifest)?;
        Ok(manifest)
    }

    pub fn export_to_dir(
        &self,
        selection: &ExportSelection,
        path: &Path,
    ) -> Result<ExportManifest, SnapshotError> {
        self.export(selection, &mut super::manifest::Directory(path))
    }
}

/// `immutable=1` makes SQLite skip `-wal` frames and rollback journals, so a
/// source with pending writes would export behind its committed state.
///
/// A WAL counts once it holds a frame past its 32-byte header, checkpointed
/// or not: an immutable open cannot tell the two apart. A rollback journal
/// counts while its first byte is non-zero, SQLite's own test for a journal
/// it would recover: the header takes its magic before the database file is
/// written and a clean `journal_mode=PERSIST` commit zeroes it again. An
/// empty journal is not read. A sidecar that is not a regular file, or whose
/// metadata cannot be read, is an error, never "absent".
fn refuse_pending_writes(path: &Path) -> Result<(), SnapshotError> {
    let sidecar = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let wal = sidecar("-wal");
    match fs::metadata(&wal) {
        Ok(meta) if !meta.is_file() => return Err(not_a_regular_file(&wal)),
        Ok(meta) if meta.len() > 32 => return Err(SnapshotError::PendingWrites(wal)),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let journal = sidecar("-journal");
    match fs::metadata(&journal) {
        Ok(meta) if !meta.is_file() => Err(not_a_regular_file(&journal)),
        Ok(meta) if meta.len() == 0 => Ok(()),
        Ok(_) => {
            let mut first = [0u8; 1];
            journal_is_hot(File::open(&journal)?, &mut first)
                .map_err(SnapshotError::from)
                .and_then(|hot| {
                    if hot {
                        Err(SnapshotError::PendingWrites(journal))
                    } else {
                        Ok(())
                    }
                })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn not_a_regular_file(sidecar: &Path) -> SnapshotError {
    std::io::Error::other(format!(
        "snapshot sidecar {} is not a regular file",
        sidecar.display()
    ))
    .into()
}

/// SQLite's test for a rollback journal it would recover: read one byte. A
/// short read means there is nothing to read; any other read error is not an
/// answer and fails the open.
pub(super) fn journal_is_hot(mut reader: impl Read, first: &mut [u8; 1]) -> std::io::Result<bool> {
    match reader.read_exact(first) {
        Ok(()) => Ok(first[0] != 0),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

// Normal store reads backfill empty validity and tolerate malformed JSON.
// Migration must preserve historical values or fail.
fn decode(r: &Row<'_>) -> Result<PortableImportEntry, SnapshotError> {
    Ok(PortableImportEntry {
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        superseded_by: r.get("superseded_by")?,
        entry: MemoryEntry {
            id: r.get("id")?,
            path: r.get("path")?,
            summary: r.get("summary")?,
            text: r.get("text")?,
            importance: r.get("importance")?,
            timestamp: r.get("timestamp")?,
            valid_from: r.get("valid_from")?,
            valid_until: r.get("valid_until")?,
            category: r.get("category")?,
            topic: r.get("topic")?,
            source: r.get("source")?,
            scope: r.get("scope")?,
            archived: r.get("archived")?,
            access_count: r.get("access_count")?,
            scored_count: r.get("scored_count")?,
            last_access: r.get("last_access")?,
            last_use_at: r.get("last_use_at")?,
            revision: r.get("revision")?,
            retention_policy: r.get("retention_policy")?,
            domain: r.get("domain")?,
            recall_count: r.get("recall_count")?,
            query_diversity: r.get("query_diversity")?,
            tier: r.get("tier")?,
            keywords: serde_json::from_str(&r.get::<_, String>("keywords")?)?,
            entities: serde_json::from_str(&r.get::<_, String>("entities")?)?,
            metadata: serde_json::from_str(&r.get::<_, String>("metadata")?)?,
            persons: vec![],
            location: String::new(),
            vector: None,
        },
    })
}
