//! Resolve background inputs on a stable filesystem topology. A later SQLite
//! open must recheck its binding; path walking cannot lock out concurrent renames.
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::manifest::{should_skip_path, DbEntry};

#[derive(Debug, thiserror::Error)]
pub(crate) enum BackgroundPathError {
    #[error("protected background path: {0}")]
    Protected(PathBuf),
    #[error("poke sandbox: {0}")]
    Poke(PathBuf),
    #[error("fixture path: {0}")]
    Fixture(PathBuf),
    #[error("missing path: {0}")]
    Missing(PathBuf),
    #[error("broken symbolic link: {0}")]
    BrokenLink(PathBuf),
    #[error("too many symbolic links: {0}")]
    LinkLimit(PathBuf),
    #[error("refusing symbolic link leaf: {0}")]
    SymlinkLeaf(PathBuf),
    #[error("path has no established absolute base: {0}")]
    Relative(PathBuf),
    #[error("unexpected file type: {0}")]
    FileType(PathBuf),
    #[error("filesystem identity unavailable or changed: {0}")]
    Identity(PathBuf),
    #[error("user home is unavailable")]
    NoHome,
    #[error("inspect {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
}
use BackgroundPathError as Error;

#[derive(Clone, Debug, Eq)]
pub(crate) struct CheckedDb {
    pub path: PathBuf,
    pub identity: String,
    pub(crate) single_link: bool,
}

impl PartialEq for CheckedDb {
    fn eq(&self, other: &Self) -> bool {
        // Link count is current authorization evidence, not part of the binding.
        self.path == other.path && self.identity == other.identity
    }
}

impl CheckedDb {
    pub(crate) fn verify_handle(&self, store: &memcore::MemoryStore) -> Result<(), String> {
        if store.opened_physical_db_identity() == Some(self.identity.as_str()) {
            Ok(())
        } else {
            Err(format!(
                "background DB handle identity changed: {}",
                self.path.display()
            ))
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BackgroundPaths {
    home: PathBuf,
    physical_home: PathBuf,
    raw_app_home: PathBuf,
    physical_app_home: PathBuf,
    tcc: bool,
    #[cfg(unix)]
    home_identity: Option<(u64, u64)>,
    #[cfg(unix)]
    app_identity: Option<(u64, u64)>,
    #[cfg(test)]
    probe: Option<fn(&Path)>,
}

fn strip_components_ascii<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    let mut parts = path.components();
    for expected in prefix.components() {
        if !parts
            .next()?
            .as_os_str()
            .eq_ignore_ascii_case(expected.as_os_str())
        {
            return None;
        }
    }
    Some(parts.as_path())
}

// The data volume presents a second spelling of system paths on macOS.
fn system_spelling(path: &Path) -> &Path {
    strip_components_ascii(path, Path::new("/System/Volumes/Data"))
        .or_else(|| path.strip_prefix("/").ok())
        .unwrap_or(path)
}

fn protected_folder(name: &OsStr) -> bool {
    ["Desktop", "Documents", "Downloads"]
        .iter()
        .any(|s| name.eq_ignore_ascii_case(OsStr::new(s)))
}

pub(crate) fn protected_background_path(path: &Path, home: Option<&Path>) -> bool {
    if !path.has_root() {
        return false;
    }
    let system_path = system_spelling(path);
    if ["Volumes", "private/Volumes"]
        .iter()
        .any(|root| strip_components_ascii(system_path, Path::new(root)).is_some())
    {
        return true;
    }
    home.filter(|p| p.has_root())
        .and_then(|p| strip_components_ascii(system_path, system_spelling(p)))
        .and_then(|suffix| suffix.components().next())
        .is_some_and(|part| protected_folder(part.as_os_str()))
}

fn poke_run(name: &OsStr) -> bool {
    let Some(id) = name.to_str().and_then(|s| s.strip_prefix("poke_")) else {
        return false;
    };
    let Some((timestamp, tag)) = id.split_once('_') else {
        return false;
    };
    // memcore::time_compat::compact_basic plus the producer's lowercase UUID prefix.
    timestamp.len() == 16
        && timestamp.bytes().enumerate().all(|(i, b)| match i {
            8 => b == b'T',
            15 => b == b'Z',
            _ => b.is_ascii_digit(),
        })
        && jiff::civil::DateTime::strptime("%Y%m%dT%H%M%SZ", timestamp).is_ok()
        && tag.len() == 8
        && tag
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn poke_sandbox(path: &Path, root: &Path) -> bool {
    let Ok(suffix) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = suffix.components();
    parts.next() == Some(Component::Normal(OsStr::new("runs")))
        && parts.next().is_some_and(|p| poke_run(p.as_os_str()))
        && parts.next() == Some(Component::Normal(OsStr::new("sandbox")))
}

pub(crate) fn absolute_configured_path(path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_))) {
        return Err(Error::Relative(path.into()));
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .map_err(|e| Error::Io(path.into(), e))
}

#[cfg(unix)]
fn dir_identity(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

impl BackgroundPaths {
    pub(crate) fn new(app_home: &Path) -> Result<Self, Error> {
        Self::with_home(
            app_home,
            dirs::home_dir().ok_or(Error::NoHome)?,
            cfg!(target_os = "macos"),
        )
    }

    pub(crate) fn with_home(app_home: &Path, home: PathBuf, tcc: bool) -> Result<Self, Error> {
        let app_home = absolute_configured_path(app_home)?;
        let mut guard = Self {
            physical_home: home.clone(),
            home,
            physical_app_home: app_home.clone(),
            raw_app_home: app_home,
            tcc,
            #[cfg(unix)]
            home_identity: None,
            #[cfg(unix)]
            app_identity: None,
            #[cfg(test)]
            probe: None,
        };
        if tcc {
            let (path, metadata) = guard.walk(&guard.home, true, false)?;
            if !metadata.is_dir() {
                return Err(Error::FileType(path));
            }
            guard.physical_home = path;
            #[cfg(unix)]
            {
                guard.home_identity = Some(dir_identity(&metadata));
            }
        }
        let (physical, metadata) = guard.walk(&guard.raw_app_home, true, false)?;
        if !metadata.is_dir() {
            return Err(Error::FileType(physical));
        }
        guard.physical_app_home = physical;
        #[cfg(unix)]
        {
            guard.app_identity = Some(dir_identity(&metadata));
        }
        Ok(guard)
    }

    #[cfg(test)]
    pub(crate) fn set_probe(&mut self, probe: fn(&Path)) {
        self.probe = Some(probe);
    }

    pub(crate) fn app_home(&self) -> &Path {
        &self.physical_app_home
    }

    /// Recover a raw Plan-C name even when its DB leaf no longer exists
    /// and the record spells the application home through a safe link.
    pub(crate) fn recorded_project_name(&self, path: &Path) -> Option<String> {
        if let Some(name) = super::named_project_from_path_in_home(path, &self.raw_app_home)
            .or_else(|| super::named_project_from_path_in_home(path, self.app_home()))
        {
            return Some(name);
        }
        if !memcore::is_memory_db_filename(path.file_name()?.to_str()?) {
            return None;
        }
        let project = path.parent()?;
        let projects = self.dir(project.parent()?).ok()?;
        if projects != self.dir(&self.app_home().join("projects")).ok()? {
            return None;
        }
        Some(project.file_name()?.to_str()?.to_owned())
    }

    fn check(&self, path: &Path, fixtures: bool) -> Result<(), Error> {
        if self.tcc
            && [&self.home, &self.physical_home]
                .iter()
                .any(|home| protected_background_path(path, Some(home)))
        {
            return Err(Error::Protected(path.into()));
        }
        if [&self.raw_app_home, &self.physical_app_home]
            .iter()
            .any(|root| poke_sandbox(path, root))
        {
            return Err(Error::Poke(path.into()));
        }
        if fixtures && should_skip_path(path).is_some() {
            return Err(Error::Fixture(path.into()));
        }
        Ok(())
    }

    fn probe(&self, path: &Path) {
        #[cfg(test)]
        if let Some(record) = self.probe {
            record(path);
        }
        #[cfg(not(test))]
        let _ = path;
    }

    fn metadata(&self, path: &Path) -> Result<Metadata, Error> {
        self.probe(path);
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::Missing(path.into())),
            Err(e) => Err(Error::Io(path.into(), e)),
        }
    }

    fn walk(
        &self,
        path: &Path,
        follow_leaf: bool,
        fixtures: bool,
    ) -> Result<(PathBuf, Metadata), Error> {
        self.walk_links(path, Path::new(""), follow_leaf, fixtures, &mut 0)
    }

    // Resolve each link target separately. ENOENT while resolving its target
    // denotes a broken link; ENOENT in the caller's suffix remains a missing file.
    fn walk_links(
        &self,
        path: &Path,
        suffix: &Path,
        follow_leaf: bool,
        fixtures: bool,
        hops: &mut u8,
    ) -> Result<(PathBuf, Metadata), Error> {
        if !path.is_absolute() {
            return Err(Error::Relative(path.into()));
        }
        self.check(&path.join(suffix), fixtures)?;
        let mut parts = path.components().peekable();
        let mut prefix = PathBuf::new();
        while let Some(Component::Prefix(_) | Component::RootDir) = parts.peek() {
            prefix.push(parts.next().unwrap().as_os_str());
        }
        self.check(&prefix, fixtures)?;
        let mut meta = self.metadata(&prefix)?;
        while let Some(part) = parts.next() {
            if !meta.is_dir() {
                return Err(Error::FileType(prefix));
            }
            match part {
                Component::ParentDir => {
                    prefix.pop();
                }
                Component::CurDir => continue,
                Component::Normal(s) => {
                    #[cfg(unix)]
                    if self.tcc
                        && self.home_identity == Some(dir_identity(&meta))
                        && protected_folder(s)
                    {
                        return Err(Error::Protected(prefix.join(s)));
                    }
                    #[cfg(unix)]
                    if self.app_identity == Some(dir_identity(&meta)) && s == "runs" {
                        // This parent may be the same directory via a macOS firmlink
                        // or a different filesystem spelling of the configured root.
                        let remaining = parts.clone().collect::<PathBuf>();
                        let logical = prefix.join(s).join(remaining).join(suffix);
                        if poke_sandbox(&logical, &prefix) {
                            return Err(Error::Poke(logical));
                        }
                    }
                    prefix.push(s);
                }
                _ => return Err(Error::Relative(path.into())),
            }
            self.check(&prefix, false)?;
            meta = self.metadata(&prefix)?;
            if meta.is_symlink() {
                let rest = parts.clone().collect::<PathBuf>();
                if rest.as_os_str().is_empty() && !follow_leaf {
                    return Err(Error::SymlinkLeaf(prefix));
                }
                *hops += 1;
                if *hops > 40 {
                    return Err(Error::LinkLimit(prefix));
                }
                self.probe(&prefix);
                let link = fs::read_link(&prefix).map_err(|e| Error::Io(prefix.clone(), e))?;
                let target = prefix
                    .parent()
                    .ok_or_else(|| Error::FileType(prefix.clone()))?
                    .join(link);
                (prefix, meta) = self
                    .walk_links(&target, &rest.join(suffix), true, fixtures, hops)
                    .map_err(|e| match e {
                        Error::Missing(_) => Error::BrokenLink(prefix.clone()),
                        other => other,
                    })?;
                self.check(&prefix.join(&rest).join(suffix), fixtures)?;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(Error::FileType(prefix));
                }
            }
        }
        // Components elides a trailing separator and "/.". Both require a directory.
        let spelling = path.as_os_str().as_encoded_bytes();
        if !meta.is_dir()
            && (spelling.ends_with(b"/")
                || spelling.ends_with(b"/.")
                || cfg!(windows) && (spelling.ends_with(b"\\") || spelling.ends_with(b"\\.")))
        {
            return Err(Error::FileType(prefix));
        }
        self.check(&prefix.join(suffix), fixtures)?;
        Ok((prefix, meta))
    }

    pub(crate) fn dir(&self, path: &Path) -> Result<PathBuf, Error> {
        let (physical, meta) = self.walk(path, true, false)?;
        if !meta.is_dir() {
            return Err(Error::FileType(physical));
        }
        Ok(physical)
    }

    pub(crate) fn file(&self, path: &Path) -> Result<PathBuf, Error> {
        self.regular(path, true, false)
    }

    pub(crate) fn configured_file(&self, path: &Path) -> Result<PathBuf, Error> {
        self.file(&absolute_configured_path(path)?)
    }

    fn regular(&self, path: &Path, follow_leaf: bool, fixtures: bool) -> Result<PathBuf, Error> {
        let (physical, meta) = self.walk(path, follow_leaf, fixtures)?;
        if !meta.is_file() {
            return Err(Error::FileType(physical));
        }
        Ok(physical)
    }

    pub(crate) fn manifest_db(&self, entry: &DbEntry) -> Result<CheckedDb, Error> {
        self.checked_db(
            Path::new(&entry.path),
            !super::manifest_db_is_project_protected(entry),
            true,
        )
    }

    pub(crate) fn inventory_db(&self, path: &Path) -> Result<CheckedDb, Error> {
        self.checked_db(path, true, true)
    }

    pub(crate) fn configured_db(&self, path: &Path) -> Result<CheckedDb, Error> {
        self.db(&absolute_configured_path(path)?)
    }

    pub(crate) fn db(&self, path: &Path) -> Result<CheckedDb, Error> {
        self.checked_db(path, true, false)
    }

    fn checked_db(
        &self,
        path: &Path,
        follow_leaf: bool,
        fixtures: bool,
    ) -> Result<CheckedDb, Error> {
        let (path, identity, single_link) =
            self.regular_db_identity(path, follow_leaf, fixtures)?;
        // SQLite derives these names from the physical filename. A redirected
        // sidecar could read or modify an unrelated database's transaction data.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let sidecar = PathBuf::from(name);
            self.check(&sidecar, false)?;
            match self.metadata(&sidecar) {
                Ok(m) if m.is_symlink() => return Err(Error::SymlinkLeaf(sidecar)),
                Ok(m) if !m.is_file() => return Err(Error::FileType(sidecar)),
                Ok(_) | Err(Error::Missing(_)) => (),
                Err(e) => return Err(e),
            }
        }
        Ok(CheckedDb {
            path,
            identity,
            single_link,
        })
    }

    /// Identify a candidate even when its sidecars would prevent opening it.
    /// Callers must obtain a checked binding before opening the database.
    pub(crate) fn inventory_identity(&self, path: &Path) -> Result<(PathBuf, String), Error> {
        let (path, identity, _) = self.regular_db_identity(path, true, true)?;
        Ok((path, identity))
    }

    fn regular_db_identity(
        &self,
        path: &Path,
        follow_leaf: bool,
        fixtures: bool,
    ) -> Result<(PathBuf, String, bool), Error> {
        let (path, metadata) = self.walk(path, follow_leaf, fixtures)?;
        if !metadata.is_file() {
            return Err(Error::FileType(path));
        }
        #[cfg(unix)]
        let single_link = std::os::unix::fs::MetadataExt::nlink(&metadata) == 1;
        #[cfg(not(unix))]
        let single_link = false;
        self.probe(&path);
        let identity = memcore::store::open::stable_physical_db_identity_at_path(&path)
            .map_err(|e| Error::Io(path.clone(), e))?
            .ok_or_else(|| Error::Identity(path.clone()))?;
        Ok((path, identity, single_link))
    }

    pub(crate) fn recheck(&self, expected: &CheckedDb) -> Result<(), Error> {
        if self.db(&expected.path)? != *expected {
            return Err(Error::Identity(expected.path.clone()));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
