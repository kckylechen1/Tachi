//! A discovery round's raw inventory and negative write grants.
use super::{DbEntry, Manifest};
use crate::path_utils::{
    canonical_project_scope_hint, is_canonical_project_identity, BackgroundPathError,
    BackgroundPaths, CheckedDb,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) enum BackgroundPolicy {
    Absent,
    Loaded {
        manifest: Manifest,
        denies: Box<Denials>,
    },
    Unavailable(String),
}

#[derive(Default)]
pub(crate) struct Denials {
    identities: HashSet<String>,
    paths: HashSet<PathBuf>,
    names: HashSet<String>,
    aliases: HashSet<String>,
    opaque_root: bool,
    unknown_identity: Option<String>,
}

impl Denials {
    fn record_path(&mut self, paths: &BackgroundPaths, raw: &Path) -> bool {
        self.paths.insert(raw.to_owned());
        match paths.inventory_identity(raw) {
            Ok((path, identity)) => {
                self.identities.insert(identity);
                self.paths.insert(path);
                true
            }
            Err(error) => {
                match error {
                    BackgroundPathError::Missing(_) | BackgroundPathError::BrokenLink(_) => (),
                    BackgroundPathError::Protected(_)
                    | BackgroundPathError::Poke(_)
                    | BackgroundPathError::Fixture(_) => self.opaque_root = true,
                    error => self.unknown_identity = Some(error.to_string()),
                }
                false
            }
        }
    }

    fn matches_name(&self, name: &str) -> bool {
        self.names.contains(name) || self.aliases.contains(&name.to_ascii_lowercase())
    }

    fn from_records(paths: &BackgroundPaths, records: &[DbEntry]) -> Self {
        let mut denied = Self::default();
        for entry in records.iter().filter(|entry| !entry.allow_write) {
            let raw = Path::new(&entry.path);
            if denied.record_path(paths, raw) && paths.manifest_db(entry).is_ok() {
                continue;
            }

            denied
                .names
                .extend(canonical_project_scope_hint(&entry.scope_hint).map(str::to_owned));
            denied.names.extend(paths.recorded_project_name(raw));
            denied.names.extend(repository_names(paths, raw));
            denied.aliases.extend(
                entry
                    .aliases
                    .iter()
                    .filter(|s| is_canonical_project_identity(s))
                    .map(|s| s.to_ascii_lowercase()),
            );
        }
        if denied.names.is_empty() && denied.aliases.is_empty() {
            return denied;
        }

        // Materialize these negative names as inode denials too. Bound/global
        // handles and path jobs do not necessarily carry the discovery name.
        for entry in records.iter().filter(|entry| entry.allow_write) {
            let raw = Path::new(&entry.path);
            if canonical_project_scope_hint(&entry.scope_hint)
                .is_some_and(|s| denied.matches_name(s))
                || entry.aliases.iter().any(|alias| {
                    denied.matches_name(alias)
                        || denied
                            .names
                            .iter()
                            .any(|name| name.eq_ignore_ascii_case(alias))
                })
                || repository_names(paths, raw)
                    .iter()
                    .any(|s| denied.matches_name(s))
            {
                denied.record_path(paths, raw);
            }
        }
        let projects = paths.app_home().join("projects");
        let directory = match paths.dir(&projects) {
            Ok(dir) => dir,
            Err(BackgroundPathError::Missing(_)) => return denied,
            Err(BackgroundPathError::Protected(_) | BackgroundPathError::Poke(_)) => {
                denied.opaque_root = true;
                return denied;
            }
            Err(error) => {
                denied.unknown_identity = Some(error.to_string());
                return denied;
            }
        };
        let names = std::fs::read_dir(&directory).and_then(|entries| {
            entries
                .map(|e| e.map(|e| e.file_name()))
                .collect::<std::io::Result<Vec<_>>>()
        });
        match names {
            Ok(names) => {
                for name in names {
                    let Some(name) = name
                        .to_str()
                        .filter(|s| is_canonical_project_identity(s) && denied.matches_name(s))
                    else {
                        continue;
                    };
                    for leaf in [
                        memcore::MEMORY_DB_FILENAME,
                        memcore::LEGACY_MEMORY_DB_FILENAME,
                    ] {
                        denied.record_path(paths, &directory.join(name).join(leaf));
                    }
                }
            }
            Err(error) => {
                denied.unknown_identity = Some(format!("read {}: {error}", directory.display()))
            }
        }
        denied
    }
}

// Legacy manifest records may identify a repository solely by the parent
// of its DB. A missing old leaf does not invalidate a safely observable root.
fn repository_names(paths: &BackgroundPaths, raw: &Path) -> Vec<String> {
    let Some(parent) = raw.parent().filter(|p| {
        p.file_name()
            .is_some_and(|f| f == ".tachi" || f == ".sigil")
    }) else {
        return Vec::new();
    };
    let Ok(dir) = paths.dir(parent) else {
        return parent
            .parent()
            .into_iter()
            .flat_map(crate::path_utils::recorded_root_names)
            .collect();
    };
    if dir == paths.app_home() {
        return Vec::new();
    }
    let Some(root) = dir.parent() else {
        return Vec::new();
    };
    let mut names = crate::path_utils::plan_c_path_generation_names(root);
    if let Ok(Some(id)) = crate::path_utils::git_identity::background_library_identity(paths, root)
    {
        names.push(id.dir_name());
    }
    names
}

impl BackgroundPolicy {
    pub(crate) fn load(paths: &BackgroundPaths, manifest_path: &Path) -> Self {
        let file = match paths.configured_file(manifest_path) {
            Ok(file) => file,
            Err(BackgroundPathError::Missing(_)) => return Self::Absent,
            Err(error) => return Self::Unavailable(error.to_string()),
        };
        let manifest = match Manifest::load(&file) {
            Ok(manifest) => manifest,
            Err(error) => return Self::Unavailable(format!("read {}: {error}", file.display())),
        };
        let denies = Denials::from_records(paths, &manifest.dbs);
        Self::Loaded {
            manifest,
            denies: Box::new(denies),
        }
    }

    pub(crate) fn entries(&self) -> Result<&[DbEntry], String> {
        match self {
            Self::Absent => Ok(&[]),
            Self::Loaded { manifest, .. } => Ok(&manifest.dbs),
            Self::Unavailable(error) => Err(error.clone()),
        }
    }

    /// A filtered or ineligible record can still list this store. Compare
    /// the leaf identity without requiring an eligible manifest DB or sidecars.
    pub(crate) fn is_unlisted(
        &self,
        paths: &BackgroundPaths,
        source: &Path,
        db: &CheckedDb,
    ) -> Result<bool, String> {
        for entry in self.entries()? {
            let raw = Path::new(&entry.path);
            if raw == source || raw == db.path {
                return Ok(false);
            }
            match paths.inventory_identity(raw) {
                Ok((_, identity)) if identity == db.identity => return Ok(false),
                Ok(_)
                | Err(BackgroundPathError::Missing(_) | BackgroundPathError::BrokenLink(_)) => {}
                Err(
                    BackgroundPathError::Protected(_)
                    | BackgroundPathError::Poke(_)
                    | BackgroundPathError::Fixture(_),
                ) if db.single_link => {}
                Err(error) => return Err(format!("cannot establish unlisted global: {error}")),
            }
        }
        Ok(true)
    }

    pub(crate) fn explicitly_denies(
        &self,
        db: &CheckedDb,
        source: &Path,
        name: Option<&str>,
    ) -> bool {
        let Self::Loaded { denies, .. } = self else {
            return false;
        };
        denies.identities.contains(&db.identity)
            || denies.paths.contains(source)
            || denies.paths.contains(&db.path)
            || name.is_some_and(|s| denies.matches_name(s))
    }

    pub(crate) fn authorize(
        &self,
        db: &CheckedDb,
        source: &Path,
        name: Option<&str>,
    ) -> Result<(), String> {
        let denies = match self {
            Self::Absent => return Ok(()),
            Self::Unavailable(error) => return Err(error.clone()),
            Self::Loaded { denies, .. } => denies,
        };
        if let Some(error) = &denies.unknown_identity {
            return Err(format!("unresolved background write denial: {error}"));
        }
        if self.explicitly_denies(db, source, name) {
            return Err(format!(
                "background writes denied for {}",
                db.path.display()
            ));
        }
        if denies.opaque_root && !db.single_link {
            return Err(format!(
                "cannot exclude denied hard link to {}",
                db.path.display()
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn entry(path: &Path) -> DbEntry {
        crate::test_support::background_manifest_entry(
            path,
            crate::manifest::DbRole::Project,
            false,
        )
    }

    fn save(paths: &BackgroundPaths, records: Vec<DbEntry>) -> BackgroundPolicy {
        let mut manifest = Manifest::empty();
        manifest.dbs = records;
        let file = paths.app_home().join("manifest.json");
        manifest.save(&file).unwrap();
        BackgroundPolicy::load(paths, &file)
    }

    #[test]
    fn background_policy_opaque_root_refuses_possible_hardlink_without_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let app = fs::canonicalize(tmp.path()).unwrap();
        let protected = app.join("Documents");
        fs::create_dir(&protected).unwrap();
        let hidden = protected.join("hidden.db");
        let linked = app.join("visible.db");
        let other = app.join("other.db");
        fs::write(&hidden, []).unwrap();
        fs::hard_link(&hidden, &linked).unwrap();
        fs::write(&other, []).unwrap();
        let mut paths = BackgroundPaths::with_home(&app, app.clone(), true).unwrap();
        paths.set_probe(|path| assert!(!path.components().any(|s| s.as_os_str() == "Documents")));
        let policy = save(&paths, vec![entry(&hidden)]);
        assert!(policy
            .authorize(&paths.db(&linked).unwrap(), &linked, None)
            .is_err());
        assert!(policy
            .authorize(&paths.db(&other).unwrap(), &other, None)
            .is_ok());
    }

    #[test]
    fn background_policy_rejects_broken_manifest_and_retries_corrupt_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = BackgroundPaths::new(tmp.path()).unwrap();
        let file = paths.app_home().join("manifest.json");
        let db = paths.app_home().join("unlisted.db");
        fs::write(&db, []).unwrap();
        let db = paths.db(&db).unwrap();
        let load = || BackgroundPolicy::load(&paths, &file);
        assert!(matches!(load(), BackgroundPolicy::Absent));
        symlink("no-manifest", &file).unwrap();
        assert!(load().authorize(&db, &db.path, None).is_err());
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"{").unwrap();
        assert!(load().authorize(&db, &db.path, None).is_err());
        let policy = save(&paths, Vec::new());
        assert!(matches!(policy, BackgroundPolicy::Loaded { .. }));
        assert!(policy.authorize(&db, &db.path, None).is_ok());
    }

    #[test]
    fn background_policy_stale_renamed_record_denies_path_only_target() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = BackgroundPaths::new(tmp.path()).unwrap();
        let app = paths.app_home();
        let project = app.join("projects/Library");
        let db = app.join("current.db");
        let alias = project.join(memcore::LEGACY_MEMORY_DB_FILENAME);
        fs::create_dir_all(&project).unwrap();
        fs::write(&db, []).unwrap();
        symlink(&db, &alias).unwrap();
        let unlisted = app.join("unlisted.db");
        fs::write(&unlisted, []).unwrap();
        let mut stale = entry(&app.join("removed.db"));
        stale.scope_hint = "project:Original".into();
        stale.aliases.push("library".into());
        let policy = save(&paths, vec![stale]);
        assert!(policy
            .authorize(&paths.db(&db).unwrap(), &db, None)
            .is_err());
        assert!(policy
            .authorize(&paths.db(&unlisted).unwrap(), &unlisted, None)
            .is_ok());

        let relative = save(
            &paths,
            vec![entry(Path::new("no-established-base/denied.db"))],
        );
        assert!(relative
            .authorize(&paths.db(&unlisted).unwrap(), &unlisted, None)
            .is_err());

        // ENAMETOOLONG is deterministic even if the tests run as root.
        let io_failure = save(&paths, vec![entry(&app.join("x".repeat(1024)))]);
        assert!(io_failure
            .authorize(&paths.db(&unlisted).unwrap(), &unlisted, None)
            .is_err());
    }

    #[test]
    fn background_policy_denial_identity_is_independent_of_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = BackgroundPaths::new(tmp.path()).unwrap();
        let app = paths.app_home();
        let denied = app.join("denied.db");
        let other = app.join("other.db");
        let alias = app.join("alias.db");
        fs::write(&denied, []).unwrap();
        fs::hard_link(&denied, &alias).unwrap();
        fs::write(&other, []).unwrap();
        symlink("missing", app.join("denied.db-wal")).unwrap();
        let policy = save(&paths, vec![entry(&denied)]);
        assert!(paths.db(&denied).is_err());
        assert!(policy
            .authorize(&paths.db(&alias).unwrap(), &alias, None)
            .is_err());
        assert!(policy
            .authorize(&paths.db(&other).unwrap(), &other, None)
            .is_ok());
    }
}
