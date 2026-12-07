use super::home::tachi_home;
use std::path::Path;

/// Extract a project name from `<tachi_home>/projects/<name>/tachi-memory.db`
/// (or the pre-#1132 `.../memory.db`, still accepted here so paths sourced
/// from a not-yet-migrated manifest entry keep resolving).
pub(crate) fn named_project_from_path_in_home(db_path: &Path, tachi_home: &Path) -> Option<String> {
    if !db_path
        .file_name()
        .and_then(|f| f.to_str())
        .map(memcore::is_memory_db_filename)
        .unwrap_or(false)
    {
        return None;
    }
    let project_dir = db_path.parent()?;
    let projects_dir = tachi_home.join("projects");
    let rel = project_dir.strip_prefix(&projects_dir).ok()?;
    if rel.components().count() != 1 {
        return None;
    }
    rel.to_str().map(str::to_string)
}

/// Resolve any DB path that is addressable through Plan C named-project
/// routing (`~/.tachi/projects/<name>/tachi-memory.db`) back to `<name>`.
///
/// This accepts both the Plan C path itself and repo-local
/// `.tachi/tachi-memory.db` targets when the Plan C symlink points at the
/// same canonical DB (also the pre-#1132 `memory.db` name, for paths sourced
/// from a not-yet-migrated manifest entry).
pub(crate) fn named_project_for_db_path(db_path: &Path) -> Option<String> {
    named_project_for_db_path_in_home(db_path, &tachi_home())
}

pub(crate) fn named_project_for_db_path_in_home(
    db_path: &Path,
    tachi_home: &Path,
) -> Option<String> {
    if let Some(name) = named_project_from_path_in_home(db_path, tachi_home) {
        return Some(name);
    }

    let canonical = std::fs::canonicalize(db_path).ok()?;

    let db_path_is_memory_db = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(memcore::is_memory_db_filename)
        .unwrap_or(false);
    if db_path_is_memory_db {
        if let Some(project_root) = db_path.parent().and_then(|parent| {
            (parent.file_name().and_then(|name| name.to_str()) == Some(".tachi"))
                .then(|| parent.parent())
                .flatten()
        }) {
            // Fast-path: check the alias that would actually be used for this
            // root (hashed, falling back to a pre-existing legacy un-hashed dir).
            if let Ok(Some(named_path)) =
                super::alias::plan_c_existing_alias_db_for_root_in_home(project_root, tachi_home)
            {
                if std::fs::canonicalize(&named_path)
                    .map(|path| path == canonical)
                    .unwrap_or(false)
                {
                    if let Some(name) = named_path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                    {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }

    let projects_dir = tachi_home.join("projects");
    let entries = std::fs::read_dir(projects_dir).ok()?;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        // Check the canonical (post-#1132) name first, then the legacy name —
        // an alias dir not yet touched by an `open()` call since the rename
        // shipped may still only have the legacy-named symlink/file on disk.
        for name in [
            memcore::MEMORY_DB_FILENAME,
            memcore::LEGACY_MEMORY_DB_FILENAME,
        ] {
            let candidate = entry.path().join(name);
            if std::fs::canonicalize(&candidate)
                .map(|path| path == canonical)
                .unwrap_or(false)
            {
                return entry.file_name().to_str().map(str::to_string);
            }
        }
    }

    None
}

/// List named project names under `<tachi_home>/projects/` that contain a
/// `tachi-memory.db` (regular file or a Plan-C symlink to a live repo DB),
/// or the pre-#1132 `memory.db` for aliases not yet touched by an `open()`
/// call since the rename shipped. Used by the daemon's periodic WAL
/// checkpoint so busy named projects (e.g. hyperion) get their `-wal`
/// reclaimed too — not just the global + workspace-project stores.
pub(crate) fn list_named_projects() -> Vec<String> {
    list_named_projects_in_home(&tachi_home())
}

pub(crate) fn list_named_projects_in_home(tachi_home: &Path) -> Vec<String> {
    list_named_projects_filtered(&tachi_home.join("projects"), None)
}

/// Apply the background path checks when discovering Plan-C DB files.
pub(crate) fn list_named_projects_for_background_in_home(tachi_home: &Path) -> Vec<String> {
    super::BackgroundPaths::new(tachi_home)
        .map(|paths| background_named_project_names(&paths))
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "background Plan-C directory unavailable");
            Vec::new()
        })
}

pub(crate) fn background_named_project_names(paths: &super::BackgroundPaths) -> Vec<String> {
    match paths.dir(&paths.app_home().join("projects")) {
        Ok(dir) => list_named_projects_filtered(&dir, Some(paths)),
        Err(error) => {
            tracing::debug!(%error, "background Plan-C directory unavailable");
            Vec::new()
        }
    }
}

fn project_directories(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
}

/// The explicit distill command admits either readable filename and deduplicates
/// current filenames. Its foreground resolver handles conflicts when it opens.
pub(crate) fn list_named_projects_for_distill_cli_in_home(
    home: &Path,
) -> Vec<(String, Option<std::path::PathBuf>)> {
    let Ok(paths) = super::BackgroundPaths::new(home) else {
        return Vec::new();
    };
    let Ok(dir) = paths.dir(&paths.app_home().join("projects")) else {
        return Vec::new();
    };
    project_directories(&dir)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let primary = paths
                .inventory_db(&entry.path().join(memcore::MEMORY_DB_FILENAME))
                .ok();
            if primary.is_none()
                && paths
                    .inventory_db(&entry.path().join(memcore::LEGACY_MEMORY_DB_FILENAME))
                    .is_err()
            {
                return None;
            }
            Some((name, primary.map(|db| db.path)))
        })
        .collect()
}

fn list_named_projects_filtered(
    projects_dir: &Path,
    background: Option<&super::BackgroundPaths>,
) -> Vec<String> {
    let mut names = Vec::new();
    for entry in project_directories(projects_dir) {
        // `exists()` follows the symlink, so Plan-C aliases pointing at a live
        // repo DB count; broken aliases are skipped. Check both names since a
        // not-yet-migrated alias may still be the legacy-named symlink only.
        let has_db = if let Some(paths) = background {
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            if !super::is_canonical_project_identity(&name) {
                continue;
            }
            match super::alias::existing_named_alias(paths.app_home(), &name, Some(paths)) {
                Ok(candidate) => candidate.is_some(),
                Err(error) => {
                    tracing::debug!(%name, %error, "background Plan-C name refused");
                    false
                }
            }
        } else {
            [
                memcore::MEMORY_DB_FILENAME,
                memcore::LEGACY_MEMORY_DB_FILENAME,
            ]
            .iter()
            .any(|name| entry.path().join(name).exists())
        };
        if has_db {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
    }
    names
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn background_plan_c_refuses_unsafe_legacy_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = home.join(".app");
        let mixed = app.join("projects/mixed");
        let valid = app.join("projects/valid");
        std::fs::create_dir_all(&mixed).unwrap();
        std::fs::create_dir_all(&valid).unwrap();
        let protected_db = home.join("Documents/db");
        std::fs::create_dir_all(protected_db.parent().unwrap()).unwrap();
        std::fs::write(&protected_db, []).unwrap();
        std::fs::write(mixed.join(memcore::MEMORY_DB_FILENAME), []).unwrap();
        std::os::unix::fs::symlink(protected_db, mixed.join(memcore::LEGACY_MEMORY_DB_FILENAME))
            .unwrap();

        let target = app.join("library.db");
        let connection = rusqlite::Connection::open(&target).unwrap();
        connection
            .execute_batch("CREATE TABLE marker(id INTEGER)")
            .unwrap();
        drop(connection);
        std::os::unix::fs::symlink(
            "../../library.db",
            valid.join(memcore::LEGACY_MEMORY_DB_FILENAME),
        )
        .unwrap();
        let paths = crate::path_utils::BackgroundPaths::with_home(&app, home, true).unwrap();
        assert_eq!(background_named_project_names(&paths), ["valid"]);
        assert!(
            crate::MemoryServer::resolve_background_named_project("mixed", &paths, &[]).is_err()
        );
        let (binding, label) =
            crate::MemoryServer::resolve_background_named_project("valid", &paths, &[])
                .unwrap()
                .unwrap();
        assert_eq!(binding, paths.db(&target).unwrap());
        assert_eq!(label, "valid");
    }

    #[test]
    fn background_named_project_names_preserves_sqlite_wal_posix_locks() {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = home.join(".app");
        let project_dir = app.join("projects/wal-live");
        std::fs::create_dir_all(&project_dir).unwrap();
        let db_path = project_dir.join(memcore::MEMORY_DB_FILENAME);

        let store = memcore::MemoryStore::open(db_path.to_str().unwrap()).unwrap();
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        let wal_before = std::fs::metadata(&wal_path)
            .expect("live WAL store must create a -wal sidecar")
            .ino();

        let paths = crate::path_utils::BackgroundPaths::with_home(&app, home, false).unwrap();
        assert_eq!(background_named_project_names(&paths), ["wal-live"]);

        let status = Command::new("python3")
            .arg("-c")
            .arg(
                "import sqlite3, sys; \
                 conn = sqlite3.connect(sys.argv[1]); \
                 conn.execute('CREATE TABLE IF NOT EXISTS _wal_lock_probe(id INTEGER)'); \
                 conn.execute('INSERT INTO _wal_lock_probe VALUES (1)'); \
                 conn.commit(); \
                 conn.close()",
            )
            .arg(&db_path)
            .status()
            .expect("spawn python3 sqlite3 child");
        assert!(status.success(), "child writer exited with {status}");

        let wal_after = std::fs::metadata(&wal_path)
            .expect("closing child connection must not unlink live daemon's -wal")
            .ino();
        assert_eq!(
            wal_after, wal_before,
            "original -wal inode must survive because the daemon's POSIX SHARED lock remained intact"
        );
        drop(store);
    }
}
