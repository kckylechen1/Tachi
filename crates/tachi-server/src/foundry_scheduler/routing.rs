use super::*;
use tachi_foundry::classify_foundry_route;

/// Decide how to route jobs found in `db_path`. The daemon's own global +
/// project DBs route via the existing `with_store_for_scope` path; any DB
/// under `tachi_home/projects/<name>/memory.db` routes as a named project;
/// everything else is currently treated as orphan.
pub(super) fn classify_route_in_home(
    entry: &crate::manifest::DbEntry,
    binding: &mut BackgroundBinding,
    own_global: Option<&BackgroundBinding>,
    own_project: Option<&BackgroundBinding>,
    round: &BackgroundRound,
) -> Result<Route, String> {
    let own_global_match = own_global.is_some_and(|b| b.db.identity == binding.db.identity);
    let own_project_match = own_project.is_some_and(|b| b.db.identity == binding.db.identity);
    let named_project = if own_global_match || own_project_match {
        None
    } else {
        round.reverse_named(binding)?
    };
    let path_route_eligible = entry.allow_write
        && entry.schema_kind == "tachi"
        && matches!(
            entry.role,
            DbRole::Agent | DbRole::Foundry | DbRole::Unknown
        );

    Ok(classify_foundry_route(
        own_global_match,
        own_project_match,
        named_project,
        path_route_eligible,
        &entry.scope_hint,
    ))
}

/// Build a short label for logs / status. Prefers manifest-supplied
/// scope_hint, falls back to the parent dir + filename.
pub(super) fn manifest_label_for(db_path: &Path, scope_hint: &str) -> String {
    if !scope_hint.is_empty() {
        return scope_hint.to_string();
    }
    let file = db_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("?.db");
    let parent = db_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("?");
    format!("{parent}/{file}")
}

/// Cheap deterministic 64-bit hash of a path. Used only for startup
/// jitter; not security-sensitive.
pub(super) fn path_hash(p: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;

    #[test]
    fn background_reverse_lookup_does_not_visit_unrelated_protected_alias() {
        thread_local! {
            static PROBES: RefCell<Vec<PathBuf>> = const {RefCell::new(Vec::new())};
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        let app = home.join("app");
        let projects = app.join("projects");
        let protected = home.join("Documents");
        let db = home.join("library.db");
        for dir in [
            &protected,
            &projects.join("inactive"),
            &projects.join("usable"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        drop(MemoryStore::open(db.to_str().unwrap()).unwrap());
        let inactive = projects.join("inactive").join(memcore::MEMORY_DB_FILENAME);
        symlink(protected.join("library.db"), &inactive).unwrap();
        symlink(
            &db,
            projects.join("usable").join(memcore::MEMORY_DB_FILENAME),
        )
        .unwrap();
        let mut record = super::super::tests::entry(DbRole::Project, "");
        record.path = db.display().to_string();
        let mut round = BackgroundRound::load(&app.join("manifest.json")).unwrap();
        round.paths = crate::path_utils::BackgroundPaths::with_home(&app, home, true).unwrap();
        round
            .paths
            .set_probe(|path| PROBES.with_borrow_mut(|v| v.push(path.to_owned())));
        let mut binding = round.manifest(&record).unwrap();
        let route = classify_route_in_home(&record, &mut binding, None, None, &round).unwrap();
        assert!(matches!(route, Route::NamedProject(name) if name=="usable"));
        PROBES.with_borrow(|paths| {
            assert!(
                paths.contains(&inactive),
                "slow path must inspect the unrelated alias"
            );
            assert!(
                paths.iter().all(|path| !path.starts_with(&protected)),
                "{paths:?}"
            );
        });
    }
}
