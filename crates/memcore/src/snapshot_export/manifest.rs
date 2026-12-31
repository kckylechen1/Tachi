use super::{ExportSelection, SnapshotError};
use crate::{MemoryStore, PortableImportEntry, PortableImportReceipt, StoreProfile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::Path,
};

mod profile {
    use super::*;
    pub fn serialize<S: serde::Serializer>(value: &StoreProfile, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(value.as_str())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<StoreProfile, D::Error> {
        StoreProfile::from_stamp_token(&String::deserialize(d)?)
            .ok_or_else(|| serde::de::Error::custom("invalid store profile"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportManifest {
    pub format: String,
    pub source_schema: u32,
    #[serde(with = "profile")]
    pub source_profile: StoreProfile,
    #[serde(with = "profile")]
    pub target_profile: StoreProfile,
    pub memory_count: usize,
    pub active_count: usize,
    pub archived_count: usize,
    pub vector_count: usize,
    pub vector_dimensions: Option<usize>,
    /// SQL NULL domains use the empty key.
    pub domain_counts: BTreeMap<String, usize>,
    pub vector_checksum: String,
    pub memory_checksum: String,
    pub selection: ExportSelection,
}

impl ExportManifest {
    pub(super) fn new(
        entries: &[PortableImportEntry],
        source_schema: u32,
        source_profile: StoreProfile,
        has_vectors: bool,
        selection: &ExportSelection,
    ) -> Result<Self, SnapshotError> {
        let mut domain_counts = BTreeMap::new();
        for row in entries {
            *domain_counts
                .entry(row.entry.domain.clone().unwrap_or_default())
                .or_default() += 1;
        }
        let archived_count = entries.iter().filter(|r| r.entry.archived).count();
        Ok(Self {
            format: "tachi.memory-snapshot.v1".into(),
            source_schema,
            source_profile: super::inspect::validate_profile_version(
                source_schema.into(),
                source_profile,
            )?,
            target_profile: StoreProfile::PortableKernel,
            memory_count: entries.len(),
            active_count: entries.len() - archived_count,
            archived_count,
            vector_count: entries.iter().filter(|r| r.entry.vector.is_some()).count(),
            vector_dimensions: (has_vectors && selection.include_vectors).then_some(1024),
            domain_counts,
            vector_checksum: PortableImportReceipt::expected_vector_checksum(entries)?,
            memory_checksum: write_rows(entries, std::io::sink())?,
            selection: selection.clone(),
        })
    }
}

pub trait SnapshotSink {
    fn write(
        &mut self,
        entries: &[PortableImportEntry],
        manifest: &ExportManifest,
    ) -> Result<(), SnapshotError>;
}

// JSONL rows carry a zero-based offset in units of 1024 little-endian floats.
// MemoryEntry deliberately omits the embedding from serde output.
fn write_rows(
    entries: &[PortableImportEntry],
    mut out: impl Write,
) -> Result<String, SnapshotError> {
    let mut hash = Sha256::new();
    let mut indices = 0usize..;
    for row in entries {
        let offset = row.entry.vector.as_ref().and_then(|_| indices.next());
        let mut line =
            serde_json::to_vec(&serde_json::json!({"memory":row,"vector_index":offset}))?;
        line.push(b'\n');
        hash.update(&line);
        out.write_all(&line)?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Writes the four export files, each created new so an existing export is
/// never overwritten. `checksums.json` is written last: its absence marks an
/// interrupted export. Verify the checksums it carries; the file's presence
/// alone does not prove the other writes completed.
pub(super) struct Directory<'a>(pub &'a Path);
impl SnapshotSink for Directory<'_> {
    fn write(
        &mut self,
        entries: &[PortableImportEntry],
        manifest: &ExportManifest,
    ) -> Result<(), SnapshotError> {
        fs::create_dir_all(self.0)?;
        let create = |name: &str| File::create_new(self.0.join(name));
        let memory_hash = write_rows(entries, create("memories.jsonl")?)?;
        let mut vectors = create("vectors.f32")?;
        let mut hash = Sha256::new();
        for v in entries.iter().filter_map(|r| r.entry.vector.as_ref()) {
            let bytes = crate::db::serialize_f32(v);
            hash.update(&bytes);
            vectors.write_all(&bytes)?;
        }
        let json = serde_json::to_vec_pretty(manifest)?;
        create("manifest.json")?.write_all(&json)?;
        serde_json::to_writer_pretty(
            create("checksums.json")?,
            &serde_json::json!({
                "manifest.json":format!("{:x}",Sha256::digest(json)),
                "memories.jsonl":memory_hash,
                "vectors.f32":format!("{:x}",hash.finalize())
            }),
        )?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct SnapshotVerificationReport {
    pub memory_count: usize,
    pub active_count: usize,
    pub archived_count: usize,
    pub domain_counts: BTreeMap<String, usize>,
    pub vector_count: usize,
    pub vector_checksum: String,
}

/// Owner-only migration of trusted snapshots. Reserved metadata is preserved
/// verbatim and checksums cannot authenticate its provenance.
///
/// Requires exclusive use of a fresh Portable destination. Discard it on
/// verification failure, since import_snapshot_batch commits before readback.
pub fn import_and_verify_snapshot(
    dest: &mut MemoryStore,
    entries: &[PortableImportEntry],
    manifest: &ExportManifest,
) -> Result<SnapshotVerificationReport, SnapshotError> {
    use SnapshotError::VerificationMismatch as mismatch;
    if dest.store_profile() != StoreProfile::PortableKernel
        || dest
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM memories)", [], |r| {
                r.get::<_, bool>(0)
            })?
    {
        return Err(mismatch("expected an empty Portable store"));
    }
    manifest.selection.domains.validate()?;
    let expected = ExportManifest::new(
        entries,
        manifest.source_schema,
        manifest.source_profile,
        manifest.vector_dimensions.is_some(),
        &manifest.selection,
    )?;
    if &expected != manifest
        || entries
            .windows(2)
            .any(|pair| pair[0].entry.id >= pair[1].entry.id)
        || manifest.selection.include_typed_records
        || entries.iter().any(|r| {
            !manifest.selection.domains.allows(r.entry.domain.as_deref())
                || r.entry.vector.as_ref().is_some_and(|v| {
                    v.len() != 1024
                        || manifest.vector_dimensions != Some(1024)
                        || !manifest.selection.include_vectors
                })
        })
    {
        return Err(mismatch("entries do not match manifest"));
    }
    let receipt = dest.import_snapshot_batch(entries)?;
    if receipt.vector_checksum != manifest.vector_checksum
        || receipt.vectors_imported != manifest.vector_count
        || receipt.lifecycle_checksum
            != PortableImportReceipt::expected_lifecycle_checksum(entries)?
        || !receipt.dangling_supersessions.is_empty()
    {
        return Err(mismatch("vector or lifecycle receipt"));
    }
    let mut stmt = dest.conn.prepare(
        "SELECT id,timestamp,valid_from,domain,archived FROM memories ORDER BY id COLLATE BINARY",
    )?;
    let mut rows = stmt.query([])?;
    for row in entries {
        let stored = rows.next()?.ok_or(mismatch("missing memory"))?;
        let e = &row.entry;
        if stored.get::<_, String>(0)? != e.id
            || stored.get::<_, String>(1)? != e.timestamp
            || stored.get::<_, String>(2)? != e.valid_from
            || stored.get::<_, Option<String>>(3)? != e.domain
            || stored.get::<_, bool>(4)? != e.archived
        {
            return Err(mismatch("identity, timestamps, domain or archive flag"));
        }
    }
    if rows.next()?.is_some() {
        return Err(mismatch("extra destination memories"));
    }
    Ok(SnapshotVerificationReport {
        memory_count: receipt.rows_imported,
        active_count: expected.active_count,
        archived_count: expected.archived_count,
        domain_counts: expected.domain_counts,
        vector_count: receipt.vectors_imported,
        vector_checksum: receipt.vector_checksum,
    })
}
