//! Product v48: bounded review output, retained with the remote envelope body.
use super::*;

pub(super) const TABLE: &str = r#"
CREATE TABLE a2a_remote_review_results (
    envelope_id TEXT PRIMARY KEY NOT NULL,
    output TEXT NOT NULL CHECK (length(CAST(output AS BLOB)) <= 65536),
    FOREIGN KEY (envelope_id) REFERENCES a2a_envelopes(envelope_id)
)
"#;

pub(crate) fn migrate_v48_remote_review_results(conn: &Connection) -> Result<(), MemoryError> {
    remote_runs::validate(conn)?;
    execute_batch_retry(conn, TABLE)?;
    validate(conn)
}

pub(super) fn validate(conn: &Connection) -> Result<(), MemoryError> {
    remote_runs::validate(conn)?;
    let actual: Option<String> = conn.query_row(
        "SELECT sql FROM main.sqlite_schema WHERE type='table' AND name='a2a_remote_review_results'",
        [], |row| row.get(0),
    ).optional()?;
    if actual.is_none_or(|sql| normalize_schema_sql(&sql) != normalize_schema_sql(TABLE)) {
        return Err(MemoryError::InvalidArg(
            "incomplete current schema v48: a2a_remote_review_results is missing or non-canonical"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::catalogue::test_support::with_prefix;
    use crate::db::{DbOpenContext, MigrationAuthority, StoreProfile};
    use crate::MemoryStore;

    #[test]
    fn v48_upgrade_preserves_v47_and_portable_stays_v44() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.db");
        let before = with_prefix(47, || {
            let store = MemoryStore::open_with_context(
                path.to_str().unwrap(),
                &DbOpenContext::create_fresh(),
            )
            .unwrap();
            let conn = store.connection();
            conn.execute("INSERT INTO agent_identities(agent_identity_id,created_at) VALUES ('existing-peer','2026-01-01T00:00:00Z')", []).unwrap();
            conn.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='a2a_envelopes'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        });
        let store = with_prefix(48, || {
            MemoryStore::open_with_context(
                path.to_str().unwrap(),
                &DbOpenContext::open_existing_allow("v48 review migration"),
            )
        })
        .unwrap();
        let conn = store.connection();
        assert_eq!(
            crate::db::migrations::read_schema_version(conn).unwrap(),
            48
        );
        assert_eq!(
            conn.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='a2a_envelopes'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            before
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM agent_identities WHERE agent_identity_id='existing-peer'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM a2a_remote_review_results", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        drop(store);
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch("DROP TABLE a2a_remote_review_results")
            .unwrap();
        drop(raw);
        let mut context = DbOpenContext::open_existing_allow("current corrupt review table");
        context.migration = MigrationAuthority::Deny;
        assert!(with_prefix(48, || MemoryStore::open_with_context(
            path.to_str().unwrap(),
            &context
        ))
        .is_err());
        let raw = Connection::open(&path).unwrap();
        assert_eq!(
            raw.query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name='a2a_remote_review_results'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );

        let portable_path = dir.path().join("portable.db");
        let mut context = DbOpenContext::create_fresh();
        context.required_profile =
            crate::db::ProfileRequirement::Exact(StoreProfile::PortableKernel);
        let portable =
            MemoryStore::open_with_context(portable_path.to_str().unwrap(), &context).unwrap();
        assert_eq!(
            crate::db::migrations::read_schema_version(portable.connection()).unwrap(),
            44
        );
        assert_eq!(
            portable
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE name='a2a_remote_review_results'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}
