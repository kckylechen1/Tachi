use super::SnapshotError;
use crate::{db, StoreProfile};
use rusqlite::Connection;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct SchemaCapabilities {
    pub schema_version: u32,
    pub profile: StoreProfile,
    pub has_memories: bool,
    pub has_domain: bool,
    pub has_revision: bool,
    pub has_lifecycle: bool,
    pub has_vectors: bool,
    pub has_typed_records: bool,
    pub has_typed_erasure: bool,
    pub vector_dimensions: Option<usize>,
}

// The ordinary row shape is shared by all three schema goldens.
pub(super) const COLUMNS: &str = concat!(
    "id,path,summary,text,importance,timestamp,valid_from,valid_until,category,topic,",
    "keywords,entities,source,scope,archived,created_at,updated_at,access_count,scored_count,",
    "last_access,last_use_at,revision,metadata,superseded_by,retention_policy,domain,",
    "recall_count,query_diversity,tier"
);

fn require_columns(conn: &Connection, table: &str, required: &str) -> Result<(), SnapshotError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_xinfo({table})"))?;
    let mut missing: HashSet<_> = required.split(',').collect();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get("name")?;
        if !missing.remove(name.as_str()) || table != "memories" {
            continue;
        }
        // A computed domain can disguise the actual authorization boundary.
        let primary_key: i32 = row.get("pk")?;
        let hidden: i32 = row.get("hidden")?;
        let declared: String = row.get("type")?;
        if hidden != 0
            || primary_key != i32::from(name == "id")
            || (matches!(name.as_str(), "id" | "domain") && !declared.eq_ignore_ascii_case("TEXT"))
        {
            return Err(SnapshotError::InvalidSchema(format!(
                "unexpected layout for memories.{name}"
            )));
        }
    }
    if let Some(name) = missing.into_iter().min() {
        return Err(SnapshotError::InvalidSchema(format!(
            "missing {table}.{name}"
        )));
    }
    Ok(())
}

pub(super) fn inspect(conn: &Connection) -> Result<SchemaCapabilities, SnapshotError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type='table'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;
    let stamp = db::store_identity::read_stamp(conn, db::STORE_PROFILE_KEY)?;
    let profile = profile_for_version(version, stamp.as_deref(), &tables)?;
    if let Some(token) = stamp.filter(|token| token != profile.as_str()) {
        return Err(SnapshotError::InvalidSchema(format!(
            "profile {token} conflicts with v{version}"
        )));
    }
    if !tables.contains("memories") {
        return Err(SnapshotError::InvalidSchema(
            "missing memories table".into(),
        ));
    }
    require_columns(conn, "memories", COLUMNS)?;
    let has_vectors = tables.contains("memories_vec");
    if has_vectors {
        let ddl: String = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE name='memories_vec' AND type='table'",
            [],
            |r| r.get(0),
        )?;
        let compact = ddl
            .to_ascii_lowercase()
            .split_whitespace()
            .collect::<String>();
        if !compact.contains("usingvec0(") || !compact.contains("embeddingfloat[1024]") {
            return Err(SnapshotError::InvalidSchema(
                "expected 1024-dimensional memories_vec".into(),
            ));
        }
        require_columns(conn, "memories_vec", "id,embedding")?;
    }
    let has_typed_records = tables.contains("typed_records");
    // v44 added guarded deletes to both tables, not a separate erasure log.
    let has_typed_erasure = version >= 44
        && has_typed_records
        && conn.query_row(
            "SELECT count(*)=2 FROM sqlite_schema WHERE type='trigger'
         AND name IN ('typed_records_no_delete','typed_record_supersessions_no_delete')
         AND instr(sql,'tachi_typed_record_erasure_enabled()')>0",
            [],
            |r| r.get(0),
        )?;
    Ok(SchemaCapabilities {
        schema_version: version as u32,
        profile,
        has_memories: true,
        has_domain: true,
        has_revision: true,
        has_lifecycle: true,
        has_vectors,
        has_typed_records,
        has_typed_erasure,
        vector_dimensions: has_vectors.then_some(1024),
    })
}

pub(super) fn validate_profile_version(
    version: i64,
    profile: StoreProfile,
) -> Result<StoreProfile, SnapshotError> {
    match (version, profile) {
        (41 | 44 | 49, StoreProfile::PortableKernel) => Ok(StoreProfile::PortableKernel),
        (48 | 49, StoreProfile::TachiFull) => Ok(StoreProfile::TachiFull),
        (41 | 44 | 48, _) => Err(SnapshotError::InvalidSchema(format!(
            "profile {} conflicts with v{version}",
            profile.as_str()
        ))),
        _ => Err(SnapshotError::UnsupportedVersion(version)),
    }
}

pub(super) fn profile_for_version(
    version: i64,
    stamp: Option<&str>,
    tables: &HashSet<String>,
) -> Result<StoreProfile, SnapshotError> {
    match version {
        41 | 44 => Ok(StoreProfile::PortableKernel),
        48 => Ok(StoreProfile::TachiFull),
        49 => match stamp {
            Some(token) if token == StoreProfile::PortableKernel.as_str() => {
                Ok(StoreProfile::PortableKernel)
            }
            Some(token) if token == StoreProfile::TachiFull.as_str() => Ok(StoreProfile::TachiFull),
            Some(token) => Err(SnapshotError::InvalidSchema(format!(
                "profile {token} conflicts with v{version}"
            ))),
            None => Ok(if tables.contains("foundry_jobs") {
                StoreProfile::TachiFull
            } else {
                StoreProfile::PortableKernel
            }),
        },
        _ => Err(SnapshotError::UnsupportedVersion(version)),
    }
}
