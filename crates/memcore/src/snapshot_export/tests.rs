use super::*;
use crate::{DbOpenContext, DomainFilter, MemoryStore, StoreProfile};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};

fn fresh(path: &Path) -> MemoryStore {
    MemoryStore::open_with_context(
        path.to_str().unwrap(),
        &DbOpenContext::create_fresh()
            .with_exact_profile(StoreProfile::PortableKernel)
            .with_exact_role("snapshot-test"),
    )
    .unwrap()
}

fn files(path: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
    fs::read_dir(path)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name(),
                Sha256::digest(fs::read(e.path()).unwrap()).to_vec(),
            )
        })
        .collect()
}

fn entry(id: &str, path: &str, domain: &str, target: Option<&str>) -> crate::PortableImportEntry {
    crate::PortableImportEntry {
        entry: serde_json::from_value(serde_json::json!({
            "id":id, "path":path, "text":"heliotrope", "domain":domain,
            "revision":9, "timestamp":"2022-01-02T03:04:05Z"
        }))
        .unwrap(),
        created_at: String::new(),
        updated_at: String::new(),
        superseded_by: target.map(str::to_owned),
    }
}

#[test]
fn immutable_v41_to_portable_preserves_source_and_rebuilds_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy ?#.db");
    let mut store = crate::db::with_historical_portable_inventory(41, || {
        crate::db::migrations::catalogue::test_support::with_prefix(41, || fresh(&path))
    });
    store
        .import_snapshot_batch(&[entry("old", "/archive", "ani", None)])
        .unwrap();
    drop(store);
    let before = files(dir.path());
    let reader = SnapshotReader::open_strict(&path, ReadOnlyPolicy::Immutable).unwrap();
    let caps = reader.inspect().unwrap();
    assert_eq!(caps.schema_version, 41);
    assert!(caps.has_typed_records && !caps.has_typed_erasure);
    assert!(matches!(
        reader.export_entries(&ExportSelection {
            include_typed_records: true,
            ..Default::default()
        }),
        Err(SnapshotError::TypedRecords(_))
    ));
    let (rows, manifest) = reader.export_entries(&ExportSelection::default()).unwrap();
    drop(reader);
    assert_eq!(before, files(dir.path()));
    assert_eq!(rows[0].entry.revision, 9);
    assert_eq!(rows[0].entry.timestamp, "2022-01-02T03:04:05Z");
    let mut dest = fresh(&dir.path().join("dest.db"));
    let mut bad = manifest.clone();
    bad.active_count += 1;
    assert!(matches!(
        import_and_verify_snapshot(&mut dest, &rows, &bad),
        Err(SnapshotError::VerificationMismatch(_))
    ));
    let report = import_and_verify_snapshot(&mut dest, &rows, &manifest).unwrap();
    assert_eq!(report.active_count, 1);
    assert_eq!(
        dest.conn
            .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        49
    );
    assert_eq!(
        dest.conn
            .query_row(
                "SELECT id FROM memories_fts WHERE memories_fts MATCH 'heliotrope'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "old"
    );
}

#[test]
fn strict_wal_and_domain_closure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let mut store = fresh(&path);
    store
        .conn
        .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    store
        .import_snapshot_batch(&[
            entry("a", "/wanted", "ani", Some("b")),
            entry("b", "/other", "global", None),
            entry("c", "/wanted", "rei", None),
        ])
        .unwrap();
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("BEGIN; PRAGMA user_version=99;")
        .unwrap();
    let wal = dir.path().join("source.db-wal");
    assert!(wal.metadata().unwrap().len() > 32);
    let before = files(dir.path());
    let reader = SnapshotReader::open_strict(&path, ReadOnlyPolicy::StrictReadOnly).unwrap();
    let mut selection = ExportSelection {
        domains: DomainFilter::AnyOf(vec!["ani".into(), "global".into()]),
        ..Default::default()
    };
    let (_, manifest) = reader.export_entries(&selection).unwrap();
    assert_eq!(
        manifest.domain_counts,
        BTreeMap::from([("ani".into(), 1), ("global".into(), 1)])
    );
    selection.path_prefix = Some("/wanted".into());
    assert!(matches!(
        reader.export_entries(&selection),
        Err(SnapshotError::DanglingReference(..))
    ));
    selection.reference_policy = ReferencePolicy::IncludeAuthorizedClosure;
    assert_eq!(reader.export_entries(&selection).unwrap().0.len(), 2);
    let after = files(dir.path());
    assert!(before.keys().eq(after.keys()));
    for name in ["source.db", "source.db-wal"] {
        assert_eq!(
            before[std::ffi::OsStr::new(name)],
            after[std::ffi::OsStr::new(name)]
        );
    }
    writer.execute_batch("ROLLBACK").unwrap();
    let mut cross = entry("d", "/cross", "ani", Some("c"));
    cross.entry.metadata = serde_json::json!({"source_memory_ids":["b","c"]});
    store.import_snapshot_batch(&[cross]).unwrap();
    selection.path_prefix = Some("/cross".into());
    assert!(matches!(
        reader.export_entries(&selection),
        Err(SnapshotError::UnauthorizedReference(_))
    ));
    selection.reference_policy = ReferencePolicy::ExplicitlyDetach;
    let (rows, _) = reader.export_entries(&selection).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].superseded_by, None);
    assert_eq!(
        rows[0].entry.metadata["source_memory_ids"],
        serde_json::json!([])
    );
}

#[test]
fn rejects_missing_unsupported_or_incomplete_without_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.db");
    assert!(matches!(
        SnapshotReader::open_strict(&path, ReadOnlyPolicy::StrictReadOnly),
        Err(SnapshotError::MissingFile(_))
    ));
    assert!(!path.exists());
    for sql in [
        "PRAGMA user_version=99",
        "PRAGMA user_version=44",
        "CREATE TABLE memories(id TEXT)",
    ] {
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        let before = files(dir.path());
        let err = SnapshotReader::open_strict(&path, ReadOnlyPolicy::StrictReadOnly)
            .unwrap()
            .inspect()
            .unwrap_err();
        if sql.ends_with("99") {
            assert!(matches!(err, SnapshotError::UnsupportedVersion(99)))
        } else {
            assert!(matches!(err, SnapshotError::InvalidSchema(_)))
        }
        assert_eq!(before, files(dir.path()));
    }
}

#[cfg(unix)]
#[test]
fn strict_refuses_missing_wal_sidecars_on_read_only_directory() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshot.db");
    drop(fresh(&path));
    Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL;")
        .unwrap();
    assert!(!dir.path().join("snapshot.db-wal").exists());
    let before = files(dir.path());
    let saved = dir.path().metadata().unwrap().permissions();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let strict = SnapshotReader::open_strict(&path, ReadOnlyPolicy::StrictReadOnly);
    let immutable = SnapshotReader::open_strict(&path, ReadOnlyPolicy::Immutable)
        .and_then(|reader| reader.export_entries(&ExportSelection::default()));
    fs::set_permissions(dir.path(), saved).unwrap();
    assert!(strict.is_err());
    immutable.unwrap();
    assert_eq!(before, files(dir.path()));
}

#[test]
fn generated_domain_cannot_relabel_unauthorized_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disguised.db");
    let mut store = fresh(&path);
    store
        .import_snapshot_batch(&[entry("private", "/path", "rei", None)])
        .unwrap();
    drop(store);
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE memories RENAME COLUMN domain TO original_domain;
         ALTER TABLE memories ADD COLUMN domain TEXT GENERATED ALWAYS AS ('ani') VIRTUAL;",
        )
        .unwrap();
    let reader = SnapshotReader::open_strict(&path, ReadOnlyPolicy::Immutable).unwrap();
    let selection = ExportSelection {
        domains: DomainFilter::One("ani".into()),
        ..Default::default()
    };
    assert!(
        matches!(reader.export_entries(&selection),Err(SnapshotError::InvalidSchema(message)) if message.contains("memories.domain"))
    );
}

#[test]
fn immutable_refuses_a_source_with_pending_writes() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(dir.path()).unwrap();
    let refused = |name: &str, sidecar: &str| {
        matches!(
            SnapshotReader::open_strict(&dir.path().join(name), ReadOnlyPolicy::Immutable),
            Err(SnapshotError::PendingWrites(file)) if file == canonical.join(sidecar)
        )
    };

    let path = dir.path().join("source.db");
    let mut store = fresh(&path);
    store
        .conn
        .execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    store
        .import_snapshot_batch(&[entry("a", "/wanted", "ani", None)])
        .unwrap();
    assert!(dir.path().join("source.db-wal").metadata().unwrap().len() > 32);
    let before = files(dir.path());
    assert!(refused("source.db", "source.db-wal"));
    // The committed frame is visible only to the policy that follows the WAL.
    let reader = SnapshotReader::open_strict(&path, ReadOnlyPolicy::StrictReadOnly).unwrap();
    assert_eq!(
        reader
            .export_entries(&ExportSelection::default())
            .unwrap()
            .0
            .len(),
        1
    );

    let rollback = dir.path().join("rollback.db");
    drop(fresh(&rollback));
    let committed = SnapshotReader::open_strict(&rollback, ReadOnlyPolicy::Immutable)
        .unwrap()
        .inspect()
        .unwrap()
        .schema_version;
    let writer = Connection::open(&rollback).unwrap();
    // Inside a synchronous transaction the journal header is still zeroed:
    // nothing has reached the database file, so by SQLite's own test the
    // journal is not hot and the committed state stays readable.
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN; PRAGMA user_version=99;")
        .unwrap();
    assert!(
        dir.path()
            .join("rollback.db-journal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    assert_eq!(
        SnapshotReader::open_strict(&rollback, ReadOnlyPolicy::Immutable)
            .unwrap()
            .inspect()
            .unwrap()
            .schema_version,
        committed
    );
    // The header carries its magic once the database file may have been
    // written: that journal is hot.
    writer
        .execute_batch("ROLLBACK; PRAGMA synchronous=OFF; BEGIN; PRAGMA user_version=99;")
        .unwrap();
    assert!(refused("rollback.db", "rollback.db-journal"));
    writer.execute_batch("ROLLBACK").unwrap();
    SnapshotReader::open_strict(&rollback, ReadOnlyPolicy::Immutable).unwrap();

    // A journal a clean close leaves behind holds no pending write: PERSIST
    // keeps the file with a zeroed header, TRUNCATE keeps it empty.
    for (mode, empty) in [("PERSIST", false), ("TRUNCATE", true)] {
        let quiet = dir.path().join(format!("quiet-{mode}.db"));
        let writer = Connection::open(&quiet).unwrap();
        writer
            .execute_batch(&format!(
                "PRAGMA journal_mode={mode}; PRAGMA user_version=7;"
            ))
            .unwrap();
        drop(writer);
        let journal = dir.path().join(format!("quiet-{mode}.db-journal"));
        assert_eq!(journal.metadata().unwrap().len() == 0, empty, "{mode}");
        SnapshotReader::open_strict(&quiet, ReadOnlyPolicy::Immutable)
            .unwrap_or_else(|error| panic!("{mode} journal must not refuse: {error}"));
    }

    // An empty journal is not read, so an export account that cannot open
    // it is not refused either. A sidecar that is no file at all is an error.
    // Both fixtures live outside `dir`, whose entries are all read back below.
    let extra = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sealed = extra.path().join("sealed.db");
        drop(fresh(&sealed));
        let journal = extra.path().join("sealed.db-journal");
        std::fs::write(&journal, []).unwrap();
        std::fs::set_permissions(&journal, fs::Permissions::from_mode(0o000)).unwrap();
        // An account with a read override cannot stage an unreadable file.
        if fs::File::open(&journal).is_err() {
            SnapshotReader::open_strict(&sealed, ReadOnlyPolicy::Immutable).unwrap_or_else(
                |error| panic!("an empty unreadable journal must not refuse: {error}"),
            );
        }
    }
    let odd = extra.path().join("odd.db");
    drop(fresh(&odd));
    fs::create_dir(extra.path().join("odd.db-journal")).unwrap();
    assert!(matches!(
        SnapshotReader::open_strict(&odd, ReadOnlyPolicy::Immutable),
        Err(SnapshotError::Io(_))
    ));

    let after = files(dir.path());
    for name in ["source.db", "source.db-wal"] {
        assert_eq!(
            before[std::ffi::OsStr::new(name)],
            after[std::ffi::OsStr::new(name)]
        );
    }
}

/// Only a short read means "nothing to read"; any other read error is not an
/// answer and must not pass for a cold journal.
#[test]
fn a_journal_read_error_is_not_a_cold_journal() {
    let mut first = [0u8; 1];
    for (byte, hot) in [(0xd9u8, true), (1, true), (0, false)] {
        assert_eq!(
            super::reader::journal_is_hot(&[byte][..], &mut first).unwrap(),
            hot
        );
    }
    assert!(
        !super::reader::journal_is_hot(&[][..], &mut first).unwrap(),
        "an empty journal has nothing to read"
    );
    struct Unreadable;
    impl std::io::Read for Unreadable {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("EIO"))
        }
    }
    let error = super::reader::journal_is_hot(Unreadable, &mut first)
        .expect_err("a read error is not an answer");
    assert_eq!(error.to_string(), "EIO");
}

fn export_of(
    dir: &Path,
    entries: &[crate::PortableImportEntry],
) -> (Vec<crate::PortableImportEntry>, ExportManifest) {
    let source = dir.join("source.db");
    let mut store = fresh(&source);
    store.import_snapshot_batch(entries).unwrap();
    drop(store);
    let reader = SnapshotReader::open_strict(&source, ReadOnlyPolicy::Immutable).unwrap();
    reader.export_entries(&ExportSelection::default()).unwrap()
}

#[test]
fn import_refuses_unsorted_duplicate_or_unselected_vector_rows_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let (rows, exported) = export_of(
        dir.path(),
        &[
            entry("a", "/one", "ani", None),
            entry("b", "/two", "ani", None),
        ],
    );
    // A manifest rebuilt from mutated rows still equals what the import
    // recomputes, so each refusal below comes from the row checks alone.
    let rebuilt = |rows: &[crate::PortableImportEntry]| {
        ExportManifest::new(
            rows,
            exported.source_schema,
            exported.source_profile,
            exported.vector_dimensions.is_some(),
            &exported.selection,
        )
        .unwrap()
    };
    let mut unsorted = rows.clone();
    unsorted.reverse();
    let mut duplicated = rows.clone();
    duplicated[1] = duplicated[0].clone();
    let mut unselected_vector = rows.clone();
    unselected_vector[0].entry.vector = Some(vec![0.25; 1024]);

    let mut control = fresh(&dir.path().join("control.db"));
    import_and_verify_snapshot(&mut control, &rows, &rebuilt(&rows)).unwrap();
    let mut dest = fresh(&dir.path().join("dest.db"));
    for (label, rows) in [
        ("unsorted", &unsorted),
        ("duplicate ids", &duplicated),
        ("vector outside the selection", &unselected_vector),
    ] {
        assert!(
            matches!(
                import_and_verify_snapshot(&mut dest, rows, &rebuilt(rows)),
                Err(SnapshotError::VerificationMismatch(
                    "entries do not match manifest"
                ))
            ),
            "{label}"
        );
        assert!(!dest
            .conn
            .query_row("SELECT EXISTS(SELECT 1 FROM memories)", [], |row| row
                .get::<_, bool>(0))
            .unwrap());
    }
}

#[test]
fn import_reports_a_dangling_supersession_after_committing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut rows, exported) = export_of(dir.path(), &[entry("a", "/one", "ani", None)]);
    rows[0].superseded_by = Some("absent".into());
    let manifest = ExportManifest::new(
        &rows,
        exported.source_schema,
        exported.source_profile,
        false,
        &exported.selection,
    )
    .unwrap();
    let mut dest = fresh(&dir.path().join("dest.db"));
    assert!(matches!(
        import_and_verify_snapshot(&mut dest, &rows, &manifest),
        Err(SnapshotError::VerificationMismatch(
            "vector or lifecycle receipt"
        ))
    ));
    // The batch commits before readback: a refused destination holds the
    // rows and has to be discarded.
    let stored: i64 = dest
        .conn
        .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, 1);
}
