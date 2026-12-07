use crate::manifest::{BackgroundPolicy, DbEntry, DbRole};
use crate::path_utils::{BackgroundPaths, CheckedDb};
use crate::MemoryServer;
use memcore::MemoryStore;
use std::path::{Path, PathBuf};

pub(crate) struct BackgroundRound {
    pub paths: BackgroundPaths,
    pub policy: BackgroundPolicy,
    manifest_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Source {
    Configured(PathBuf),
    UnlistedGlobal(PathBuf),
    Manifest {
        path: String,
        role: DbRole,
        scope_hint: String,
        schema_kind: String,
    },
    Named,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BackgroundBinding {
    pub db: CheckedDb,
    source: Source,
    pub(crate) global_pool: bool,
    manifest_path: PathBuf,
    named: Option<(String, String)>,
}

impl BackgroundRound {
    pub fn load(manifest_path: &Path) -> Result<Self, String> {
        let manifest_path = crate::path_utils::absolute_configured_path(manifest_path)
            .map_err(|e| e.to_string())?;
        let paths = BackgroundPaths::new(manifest_path.parent().ok_or("manifest has no parent")?)
            .map_err(|e| e.to_string())?;
        Self::load_with_paths(manifest_path, paths)
    }

    pub(crate) fn load_with_paths(
        manifest_path: PathBuf,
        paths: BackgroundPaths,
    ) -> Result<Self, String> {
        let policy = BackgroundPolicy::load(&paths, &manifest_path);
        policy.entries()?;
        Ok(Self {
            paths,
            policy,
            manifest_path,
        })
    }

    pub fn for_server(server: &MemoryServer) -> Result<Self, String> {
        Self::load(&server.tachi_home_dir().join("manifest.json"))
    }

    pub fn named(&self, name: &str) -> Result<Option<BackgroundBinding>, String> {
        let Some((db, label)) = MemoryServer::resolve_background_named_project(
            name,
            &self.paths,
            self.policy.entries()?,
        )?
        else {
            return Ok(None);
        };
        self.policy.authorize(&db, &db.path, Some(name))?;
        self.policy.authorize(&db, &db.path, Some(&label))?;
        Ok(Some(BackgroundBinding {
            db,
            global_pool: false,
            source: Source::Named,
            manifest_path: self.manifest_path.clone(),
            named: Some((name.to_owned(), label)),
        }))
    }

    pub fn configured(&self, path: &Path) -> Result<BackgroundBinding, String> {
        let db = self.paths.configured_db(path).map_err(|e| e.to_string())?;
        self.policy.authorize(&db, path, None)?;
        Ok(BackgroundBinding {
            db,
            global_pool: false,
            source: Source::Configured(path.to_owned()),
            manifest_path: self.manifest_path.clone(),
            named: None,
        })
    }

    pub fn manifest(&self, entry: &DbEntry) -> Result<BackgroundBinding, String> {
        let db = self.paths.manifest_db(entry).map_err(|e| e.to_string())?;
        self.policy.authorize(
            &db,
            Path::new(&entry.path),
            crate::path_utils::canonical_project_scope_hint(&entry.scope_hint),
        )?;
        Ok(BackgroundBinding {
            db,
            global_pool: false,
            source: Source::Manifest {
                path: entry.path.clone(),
                role: entry.role,
                scope_hint: entry.scope_hint.clone(),
                schema_kind: entry.schema_kind.clone(),
            },
            manifest_path: self.manifest_path.clone(),
            named: None,
        })
    }

    /// Preserve the discovery source even when reverse lookup supplies an
    /// additional name/role proof. Both addresses must still identify this DB.
    pub fn reverse_named(&self, binding: &mut BackgroundBinding) -> Result<Option<String>, String> {
        let raw = match &binding.source {
            Source::Configured(path) | Source::UnlistedGlobal(path) => path.as_path(),
            Source::Manifest { path, .. } => Path::new(path),
            Source::Named => return Ok(binding.named.as_ref().map(|(name, _)| name.clone())),
        };
        let verify_name = |binding: &mut BackgroundBinding, name: String| {
            let candidate = self
                .named(&name)?
                .ok_or_else(|| format!("no background binding for {name}"))?;
            if candidate.db.identity != binding.db.identity {
                return Err(format!(
                    "background name {name} identifies a different store"
                ));
            }
            binding.named = candidate.named;
            Ok(Some(name))
        };
        if let Some(name) =
            crate::path_utils::named_project_from_path_in_home(raw, self.paths.app_home())
        {
            return verify_name(binding, name);
        }
        // A safe leaf can identify this DB even when its sibling is broken.
        // Only inspect role/authority for names that can actually address it.
        let projects = self.paths.app_home().join("projects");
        match self.paths.dir(&projects) {
            Ok(directory) => {
                let mut names = std::fs::read_dir(directory)
                    .map_err(|e| e.to_string())?
                    .map(|entry| entry.map(|e| e.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()
                    .map_err(|e| e.to_string())?;
                names.sort();
                for name in names {
                    let Some(name) = name
                        .to_str()
                        .filter(|s| crate::path_utils::is_canonical_project_identity(s))
                    else {
                        continue;
                    };
                    for file in [
                        memcore::MEMORY_DB_FILENAME,
                        memcore::LEGACY_MEMORY_DB_FILENAME,
                    ] {
                        if self
                            .paths
                            .inventory_identity(&projects.join(name).join(file))
                            .is_ok_and(|(_, identity)| identity == binding.db.identity)
                        {
                            return verify_name(binding, name.to_owned());
                        }
                    }
                }
            }
            Err(crate::path_utils::BackgroundPathError::Missing(_)) => (),
            Err(error) => return Err(error.to_string()),
        }
        if let Source::Manifest { scope_hint, .. } = &binding.source {
            if let Some(name) = crate::path_utils::canonical_project_scope_hint(scope_hint) {
                return verify_name(binding, name.to_owned());
            }
        }
        Ok(None)
    }
}

impl BackgroundBinding {
    /// Keep the configured global only while raw inventory leaves it unlisted.
    pub fn into_unlisted_global(mut self, round: &BackgroundRound) -> Result<Self, String> {
        let Source::Configured(path) = self.source else {
            return Err("global fallback requires a configured binding".into());
        };
        if !round.policy.is_unlisted(&round.paths, &path, &self.db)? {
            return Err("global DB is listed in the manifest".into());
        }
        self.source = Source::UnlistedGlobal(path);
        self.global_pool = true;
        Ok(self)
    }

    pub fn store_label(&self) -> Option<&str> {
        self.named.as_ref().map(|(_, label)| label.as_str())
    }

    pub fn recheck(&self) -> Result<(), String> {
        let round = BackgroundRound::load(&self.manifest_path)?;
        let current = match &self.source {
            Source::Configured(path) => Some(round.configured(path)?),
            Source::UnlistedGlobal(path) => {
                Some(round.configured(path)?.into_unlisted_global(&round)?)
            }
            Source::Manifest {
                path,
                role,
                scope_hint,
                schema_kind,
            } => {
                let current = round
                    .policy
                    .entries()?
                    .iter()
                    .find(|e| {
                        e.path == *path
                            && e.role == *role
                            && e.scope_hint == *scope_hint
                            && e.schema_kind == *schema_kind
                    })
                    .ok_or("background manifest binding changed")?;
                Some(round.manifest(current)?)
            }
            Source::Named => None,
        };
        if current.is_some_and(|current| current.db != self.db) {
            return Err("background source changed".into());
        }
        if let Some((name, label)) = &self.named {
            let bound = round.named(name)?.ok_or("background name disappeared")?;
            if bound.db.identity != self.db.identity || bound.store_label() != Some(label) {
                return Err(format!("background name or role changed: {name}"));
            }
        }
        round.paths.recheck(&self.db).map_err(|e| e.to_string())
    }

    pub fn with_store<T>(
        &self,
        server: &MemoryServer,
        read: bool,
        f: impl FnOnce(&mut MemoryStore) -> Result<T, String>,
    ) -> Result<T, String> {
        self.recheck()?;
        self.with_verified_store(server, read, f)
    }

    /// Used immediately after discovery, or after rechecking a deferred binding.
    pub fn with_verified_store<T>(
        &self,
        server: &MemoryServer,
        read: bool,
        f: impl FnOnce(&mut MemoryStore) -> Result<T, String>,
    ) -> Result<T, String> {
        server.recheck_background_store(&self.db, self.global_pool)?;
        let checked = |store: &mut MemoryStore| {
            self.db.verify_handle(store)?;
            f(store)
        };
        if self.global_pool {
            return if read {
                server.with_global_store_read(checked)
            } else {
                server.with_global_store(checked)
            };
        }
        match (self.store_label(), read) {
            (Some(label), true) => {
                server
                    .db
                    .with_path_store_read_with_label(&self.db.path, label, checked)
            }
            (Some(label), false) => {
                server
                    .db
                    .with_path_store_with_label(&self.db.path, label, checked)
            }
            (None, true) => server.with_path_store_read(&self.db.path, checked),
            (None, false) => server.with_path_store(&self.db.path, checked),
        }
    }
}
