use super::profile::{relative_paths, repository_id, workspace_id, JobKind, MAX_SAFE_INTEGER};
use memcore::db::a2a::{RemoteWorkspaceGrant as PeerWorkspaceGrant, RemoteWorkspaceOperation};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RepositoryGrant {
    pub repository: String,
    pub jobs: Vec<JobKind>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OriginGrant {
    pub repository: String,
    pub canonical_project: String,
    pub jobs: Vec<JobKind>,
}

/// Checkout-derived names can differ even for identical Git revisions.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PresenceImport {
    pub local_project: String,
    pub remote_project: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub agent_identity_id: String,
    pub host_id: String,
    pub public_key_sha256: String,
    pub endpoint: Option<String>,
    #[serde(default)]
    pub repositories: Vec<RepositoryGrant>,
    /// Independent outbound permission; inbound grants never authorize egress.
    #[serde(default)]
    pub outbound: Vec<OriginGrant>,
    #[serde(default)]
    pub workspaces: Vec<PeerWorkspaceGrant>,
    #[serde(default)]
    pub outbound_workspaces: Vec<OriginWorkspaceGrant>,
    /// Exact canonical project names, independent of job permissions.
    #[serde(default)]
    pub presence_import: Vec<PresenceImport>,
    #[serde(default)]
    pub presence_export: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OriginWorkspaceGrant {
    pub workspace_id: String,
    pub enrollment_revision: u64,
    pub canonical_project: String,
    pub operations: Vec<RemoteWorkspaceOperation>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceKind {
    #[default]
    Directory,
    Git,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceWritePolicy {
    pub allowed_files: Vec<String>,
    #[serde(default)]
    pub allow_create: bool,
    #[serde(default)]
    pub allow_delete: bool,
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
}

fn default_max_file_bytes() -> u64 {
    1024 * 1024
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspacePolicy {
    pub workspace_id: String,
    pub enrollment_revision: u64,
    pub canonical_project: String,
    root: PathBuf,
    #[serde(skip)]
    pub canonical_root: PathBuf,
    #[serde(default)]
    workspace_kind: WorkspaceKind,
    pub allowed_operations: Vec<RemoteWorkspaceOperation>,
    pub adapter_profile: String,
    pub timeout_secs: Option<u32>,
    pub write_policy: Option<WorkspaceWritePolicy>,
    pub resource_slot: String,
    pub max_concurrent_runs: u32,
    pub lease_ttl_secs: u32,
}

fn valid_operations(ops: &[RemoteWorkspaceOperation]) -> bool {
    (1..=3).contains(&ops.len()) && ops.iter().enumerate().all(|(i, op)| !ops[..i].contains(op))
}

impl WorkspacePolicy {
    pub fn checked_root(&self) -> Result<PathBuf, Box<dyn Error>> {
        if !self.root.is_absolute() {
            return Err("workspace root must be absolute".into());
        }
        #[cfg(windows)]
        let root = super::windows::checked_dir_path(&self.root)?;
        #[cfg(not(windows))]
        let root = {
            // A trailing slash would make lstat follow a final symlink.
            let path: PathBuf = self.root.components().collect();
            if !std::fs::symlink_metadata(&path)?.is_dir() {
                return Err("workspace root must be a real directory".into());
            }
            path.canonicalize()?
        };
        if matches!(self.workspace_kind, WorkspaceKind::Git)
            && resolve_pinned_git_dir(&self.root)?.0 != root
        {
            return Err("workspace Git root changed".into());
        }
        Ok(root)
    }

    fn validate(&mut self, mode: DestinationExecutionMode) -> Result<(), Box<dyn Error>> {
        if !workspace_id(&self.workspace_id)
            || !(1..=MAX_SAFE_INTEGER).contains(&self.enrollment_revision)
            || !identifier(&self.canonical_project)
            || !identifier(&self.resource_slot)
            || !identifier(&self.adapter_profile)
            || (mode != DestinationExecutionMode::RefusalOnly
                && tachi_dispatch::native_session_profile(&self.adapter_profile).is_none())
            || !valid_operations(&self.allowed_operations)
            || !(1..=16).contains(&self.max_concurrent_runs)
            || !(30..=900).contains(&self.lease_ttl_secs)
            || !(1..=900).contains(&self.timeout_secs.unwrap_or(300))
        {
            return Err("invalid workspace enrollment, profile or limits".into());
        }
        let edits = self
            .allowed_operations
            .iter()
            .any(|op| *op != RemoteWorkspaceOperation::Inspect);
        if edits != self.write_policy.is_some()
            || self.write_policy.as_ref().is_some_and(|policy| {
                !relative_paths(&policy.allowed_files, 128)
                    || !(1..=16 * 1024 * 1024).contains(&policy.max_file_bytes)
            })
        {
            return Err("invalid workspace write policy".into());
        }
        self.canonical_root = self.checked_root()?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DestinationExecutionMode {
    #[default]
    RefusalOnly,
    AdmitOnly,
    Execute,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DestinationPolicy {
    pub repository: String,
    pub canonical_project: String,
    pub repo_root: PathBuf,
    #[serde(skip)]
    pub canonical_repo_root: PathBuf,
    #[serde(skip)]
    pub canonical_git_dir: PathBuf,
    pub allowed_jobs: Vec<JobKind>,
    #[serde(default)]
    pub review_profile: Option<String>,
    #[serde(default)]
    pub review_timeout_secs: Option<u32>,
    #[serde(default)]
    pub verify_policy: Option<String>,
    #[serde(default)]
    pub verify_command: Option<Vec<String>>,
    #[serde(skip)]
    pub verify_command_identity: Option<(u64, u64)>,
    #[serde(default)]
    pub verify_timeout_secs: Option<u32>,
    pub resource_slot: String,
    pub max_concurrent_runs: u32,
    pub lease_ttl_secs: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GatewayConfig {
    pub schema_version: String,
    pub agent_identity_id: String,
    pub host_id: String,
    pub issuer_id: String,
    pub trust_domain: String,
    pub home: PathBuf,
    /// Dedicated worker run/worktree root outside `home`, required in `execute`
    /// mode so the worker sandbox can deny all reads/writes to `home`.
    #[serde(default)]
    pub worker_runs_dir: Option<PathBuf>,
    /// Existing origin global store, selected only by the protected operator
    /// configuration. Serve/revoke continue to use the gateway's own global.db.
    pub origin_database: Option<PathBuf>,
    pub bind: SocketAddr,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub peer_ca: PathBuf,
    pub peers: Vec<Peer>,
    pub public_endpoint: Option<String>,
    #[serde(default)]
    pub execution_mode: DestinationExecutionMode,
    #[serde(default)]
    pub destinations: Vec<DestinationPolicy>,
    #[serde(default)]
    pub workspaces: Vec<WorkspacePolicy>,
    #[serde(skip)]
    pub canonical_config_path: PathBuf,
    #[serde(skip)]
    pub canonical_home: PathBuf,
    #[serde(skip)]
    pub canonical_private_key: PathBuf,
    #[serde(skip)]
    pub canonical_origin_db: Option<PathBuf>,
    #[serde(skip)]
    pub canonical_worker_runs_dir: Option<PathBuf>,
    #[cfg(windows)]
    #[serde(skip)]
    runs_anchor:
        Option<std::sync::Arc<crate::managed_run_control::windows_status::DirectoryAuthority>>,
    #[cfg(windows)]
    #[serde(skip)]
    home_anchor:
        Option<std::sync::Arc<crate::managed_run_control::windows_status::DirectoryAuthority>>,
    #[cfg(windows)]
    #[serde(skip)]
    origin_anchor: Option<std::sync::Arc<super::windows::PinnedFile>>,
}

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !tachi_runtime_core::secret_scan::contains_secret_like(value)
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    #[cfg(windows)]
    let (first, second) = (super::windows::fold(first), super::windows::fold(second));
    !second.as_os_str().is_empty()
        && (first.starts_with(second.as_os_str()) || second.starts_with(first.as_os_str()))
}

impl GatewayConfig {
    pub fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        Self::load_source(path, false).map(|(config, _)| config)
    }

    pub(super) fn load_source(
        path: &Path,
        pairing: bool,
    ) -> Result<(Self, Vec<u8>), Box<dyn Error>> {
        #[cfg(windows)]
        let (bytes, config_path) = {
            let input = super::windows::operator(path, true)?;
            let canonical = input.path()?;
            (read_bounded(input.file)?, canonical)
        };
        #[cfg(not(windows))]
        let bytes = read_operator_file(path, true)?;
        #[cfg(not(windows))]
        let config_path = path.to_owned();
        let config = Self::validate_source(&config_path, &bytes, pairing)?;
        Ok((config, bytes))
    }

    pub(super) fn validate_source(
        path: &Path,
        bytes: &[u8],
        pairing: bool,
    ) -> Result<Self, Box<dyn Error>> {
        if bytes.len() > 64 * 1024 {
            return Err("remote configuration exceeds 64 KiB".into());
        }
        let mut config: Self = serde_json::from_slice(bytes)?;
        if config.schema_version != "tachi.remote_gateway.v1"
            || ![
                &config.agent_identity_id,
                &config.host_id,
                &config.issuer_id,
                &config.trust_domain,
            ]
            .into_iter()
            .all(|s| identifier(s))
            || !crate::session_identity::valid_agent_identity_assertion(&config.agent_identity_id)
            || (!pairing && config.peers.is_empty())
            || config.peers.len() > 64
        {
            return Err("invalid remote gateway identity, schema or enrollment count".into());
        }
        #[cfg(windows)]
        {
            use super::windows;
            use crate::managed_run_control::windows_status::handle_path;
            let home = windows::home(&config.home)?;
            config.canonical_config_path = path.to_owned();
            config.canonical_home = handle_path(home.directory())?;
            config.home = config.canonical_home.clone();
            config.home_anchor = Some(std::sync::Arc::new(home));
            config.canonical_private_key = windows::operator(&config.private_key, true)?.path()?;
            windows::operator(&config.certificate, false)?;
            windows::operator(&config.peer_ca, false)?;
            if let Some(path) = &config.origin_database {
                let origin = windows::open_state_file(path, false)?;
                let canonical = origin.path()?;
                if !canonical.starts_with(&config.canonical_home) {
                    return Err("origin database must be under its protected home".into());
                }
                config.canonical_origin_db = Some(canonical.clone());
                config.origin_database = Some(canonical);
                config.origin_anchor = Some(std::sync::Arc::new(origin));
            }
        }
        #[cfg(not(windows))]
        {
            protected_path(&config.home, true)?;
            config.canonical_config_path = std::fs::canonicalize(path)?;
            config.canonical_home = std::fs::canonicalize(&config.home)?;
            if config.private_key.is_absolute() && config.private_key.exists() {
                config.canonical_private_key = std::fs::canonicalize(&config.private_key)?;
            }
            if let Some(origin_db) = &config.origin_database {
                let canon_origin = origin_db.canonicalize()?;
                if !origin_db.is_absolute() || !canon_origin.starts_with(&config.canonical_home) {
                    return Err(
                    "origin database must be an existing absolute path under its protected home"
                        .into(),
                );
                }
                let metadata = std::fs::symlink_metadata(origin_db)?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err("origin database must be an existing regular file".into());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0
                    {
                        return Err(
                            "origin database has unsafe ownership or write permissions".into()
                        );
                    }
                }
                config.canonical_origin_db = Some(canon_origin);
            }
        }
        if let Some(endpoint) = &config.public_endpoint {
            validate_endpoint(endpoint)?;
        }
        let mut keys = HashSet::new();
        let mut identities = HashSet::new();
        let mut presence_sources = HashSet::new();
        for peer in &config.peers {
            if !identifier(&peer.agent_identity_id)
                || !crate::session_identity::valid_agent_identity_assertion(&peer.agent_identity_id)
                || !identifier(&peer.host_id)
                || peer.agent_identity_id == config.agent_identity_id
                || peer.public_key_sha256.len() != 64
                || !peer
                    .public_key_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !keys.insert(&peer.public_key_sha256)
                || !identities.insert(&peer.agent_identity_id)
            {
                return Err("invalid or ambiguous remote peer enrollment".into());
            }
            if let Some(endpoint) = &peer.endpoint {
                validate_endpoint(endpoint)?;
            }
            let mut inbound_ids = HashSet::new();
            let mut outbound_ids = HashSet::new();
            if peer.workspaces.len() > 64
                || peer.outbound_workspaces.len() > 64
                || (!peer.workspaces.is_empty() && config.public_endpoint.is_none())
                || (!peer.outbound_workspaces.is_empty() && peer.endpoint.is_none())
                || peer.workspaces.iter().any(|grant| {
                    !workspace_id(&grant.workspace_id)
                        || !inbound_ids.insert(&grant.workspace_id)
                        || !valid_operations(&grant.operations)
                })
                || peer.outbound_workspaces.iter().any(|grant| {
                    !workspace_id(&grant.workspace_id)
                        || !outbound_ids.insert(&grant.workspace_id)
                        || !valid_operations(&grant.operations)
                        || !(1..=MAX_SAFE_INTEGER).contains(&grant.enrollment_revision)
                        || !identifier(&grant.canonical_project)
                })
            {
                return Err("invalid workspace grants or missing endpoint".into());
            }
            let valid_project =
                |p: &str| identifier(p) && crate::path_utils::is_canonical_project_identity(p);
            if peer.presence_import.len() > 64
                || peer.presence_export.len() > 64
                || peer.presence_export.iter().any(|p| !valid_project(p))
                || peer.presence_export.iter().collect::<HashSet<_>>().len()
                    != peer.presence_export.len()
                || peer.presence_import.iter().any(|p| {
                    !valid_project(&p.local_project)
                        || !valid_project(&p.remote_project)
                        || !presence_sources.insert(&p.local_project)
                })
            {
                return Err("invalid or ambiguous presence projects".into());
            }
            if !peer.presence_import.is_empty() && peer.endpoint.is_none() {
                return Err("presence import requires an enrolled endpoint".into());
            }
            let mut repositories = HashSet::new();
            if peer.repositories.len() > 64
                || (!peer.repositories.is_empty() && config.public_endpoint.is_none())
            {
                return Err(
                    "remote repository grants need a bounded set and explicit public endpoint"
                        .into(),
                );
            }
            for grant in &peer.repositories {
                let jobs: HashSet<_> = grant.jobs.iter().collect();
                if !repository_id(&grant.repository)
                    || !repositories.insert(&grant.repository)
                    || jobs.is_empty()
                    || jobs.len() != grant.jobs.len()
                {
                    return Err("invalid or ambiguous remote repository grant".into());
                }
            }
            let mut outbound = HashSet::new();
            if peer.outbound.len() > 64 {
                return Err("remote outbound grants exceed the bounded profile".into());
            }
            for grant in &peer.outbound {
                let jobs: HashSet<_> = grant.jobs.iter().collect();
                if !repository_id(&grant.repository)
                    || !identifier(&grant.canonical_project)
                    || !outbound.insert(&grant.repository)
                    || jobs.is_empty()
                    || jobs.len() != grant.jobs.len()
                    || peer.endpoint.is_none()
                {
                    return Err("invalid or ambiguous remote outbound grant".into());
                }
            }
        }
        validate_destinations(&mut config.destinations, config.execution_mode)?;
        let mut credential_paths = BTreeMap::new();
        if let Some(runs_dir) = &config.worker_runs_dir {
            #[cfg(windows)]
            let canon_runs = {
                let anchor = super::windows::home(runs_dir)?;
                let runs = super::windows::git_path(anchor.directory())?;
                config.runs_anchor = Some(std::sync::Arc::new(anchor));
                runs
            };
            #[cfg(not(windows))]
            let canon_runs = {
                protected_path(runs_dir, true)?;
                std::fs::canonicalize(runs_dir)?
            };
            let overlaps = |other: &Path| paths_overlap(&canon_runs, other);
            if overlaps(&config.canonical_home)
                || overlaps(&config.canonical_private_key)
                || overlaps(&config.canonical_config_path)
                || config.canonical_origin_db.as_deref().is_some_and(overlaps)
                || config.destinations.iter().any(|dest| {
                    overlaps(&dest.canonical_repo_root) || overlaps(&dest.canonical_git_dir)
                })
            {
                return Err(
                    "worker_runs_dir must be disjoint from gateway home, private key, config, origin_database, and destination repos"
                        .into(),
                );
            }
            config.canonical_worker_runs_dir = Some(canon_runs);
            if config.execution_mode == DestinationExecutionMode::Execute {
                credential_paths = config.worker_credential_paths()?;
            }
        } else if config.execution_mode == DestinationExecutionMode::Execute {
            return Err(
                "execute mode requires an isolated worker_runs_dir outside gateway home".into(),
            );
        }
        if config.workspaces.len() > 64
            || (!config.workspaces.is_empty()
                && config.canonical_private_key.as_os_str().is_empty())
        {
            return Err(
                "workspace enrollment requires a bounded set and a resolved private key".into(),
            );
        }
        let mut enrolled = HashSet::new();
        for workspace in &mut config.workspaces {
            workspace.validate(config.execution_mode)?;
            let overlaps = |other: &Path| paths_overlap(&workspace.canonical_root, other);
            if !enrolled.insert(&workspace.workspace_id)
                || credential_paths.keys().any(|path| overlaps(path))
                || overlaps(&config.canonical_home)
                || overlaps(&config.canonical_config_path)
                || overlaps(&config.canonical_private_key)
                || config.canonical_origin_db.as_deref().is_some_and(overlaps)
                || config
                    .canonical_worker_runs_dir
                    .as_deref()
                    .is_some_and(overlaps)
            {
                return Err("duplicate workspace or overlap with protected gateway paths".into());
            }
        }
        Ok(config)
    }

    /// Returns host credential paths and whether each denotes a directory.
    /// Include lexical paths as well as resolved targets of existing symlinks.
    pub(super) fn worker_credential_paths(&self) -> std::io::Result<BTreeMap<PathBuf, bool>> {
        const CODEX_AUTH: &[&str] = &["auth.json"];
        const OPENCODE_AUTH: &[&str] = &[
            "auth.json",
            "opencode.db",
            "opencode.db-wal",
            "opencode.db-shm",
        ];
        let mut paths = Vec::new();
        let mut provider_dirs = Vec::new();
        for home in std::iter::once(std::env::var_os("HOME"))
            .chain(cfg!(windows).then(|| std::env::var_os("USERPROFILE")))
            .flatten()
        {
            let home = PathBuf::from(home);
            paths.extend(
                [
                    ".tachi",
                    ".sigil",
                    ".secrets",
                    "Library/Keychains",
                    ".config/opencode",
                    ".ssh",
                    ".aws",
                    ".gnupg",
                    ".config/gh",
                    ".kube",
                ]
                .map(|name| (home.join(name), true)),
            );
            paths.extend([".netrc", ".git-credentials"].map(|name| (home.join(name), false)));
            provider_dirs.push((home.join(".codex"), CODEX_AUTH));
            provider_dirs.push((home.join(".local/share/opencode"), OPENCODE_AUTH));
        }
        for (name, append_opencode, auth_files) in [
            #[cfg(windows)]
            ("APPDATA", true, OPENCODE_AUTH),
            #[cfg(windows)]
            ("LOCALAPPDATA", true, OPENCODE_AUTH),
            ("CODEX_HOME", false, CODEX_AUTH),
            ("OPENCODE_DATA_DIR", false, OPENCODE_AUTH),
            ("XDG_DATA_HOME", true, OPENCODE_AUTH),
            ("XDG_CONFIG_HOME", true, &[][..]),
        ] {
            if let Some(value) = std::env::var_os(name) {
                let mut path = PathBuf::from(value);
                if append_opencode {
                    path.push("opencode");
                }
                provider_dirs.push((path, auth_files));
            }
        }
        for (dir, auth_files) in provider_dirs {
            #[cfg(windows)]
            if !auth_files.is_empty() {
                super::windows::check_provider_store(&dir, auth_files)?;
            }
            // A provider may follow a credential symlink outside its data directory.
            paths.extend(auth_files.iter().map(|file| (dir.join(file), false)));
            paths.push((dir, true));
        }
        let mut protected = BTreeMap::new();
        for (path, directory) in paths {
            let path = std::path::absolute(path)?;
            match path.canonicalize() {
                Ok(canonical) => {
                    let is_dir = std::fs::metadata(&canonical)?.is_dir();
                    protected.insert(canonical, is_dir);
                    protected.insert(path, is_dir);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    protected.insert(path, directory);
                }
                Err(err) => return Err(err),
            }
        }
        if self
            .canonical_worker_runs_dir
            .as_ref()
            .is_some_and(|runs| protected.keys().any(|path| paths_overlap(runs, path)))
        {
            return Err(std::io::Error::other(
                "worker_runs_dir must be disjoint from host operator credential paths",
            ));
        }
        Ok(protected)
    }

    pub fn certificates(&self) -> Result<Vec<CertificateDer<'static>>, Box<dyn Error>> {
        let bytes = read_operator_file(&self.certificate, false)?;
        let certs = CertificateDer::pem_slice_iter(&bytes).collect::<Result<Vec<_>, _>>()?;
        if certs.is_empty() {
            return Err("remote gateway certificate chain is empty".into());
        }
        Ok(certs)
    }

    pub fn key(&self) -> Result<PrivateKeyDer<'static>, Box<dyn Error>> {
        Ok(PrivateKeyDer::from_pem_slice(&read_operator_file(
            &self.private_key,
            true,
        )?)?)
    }

    pub fn roots(&self) -> Result<rustls::RootCertStore, Box<dyn Error>> {
        let mut roots = rustls::RootCertStore::empty();
        let bytes = read_operator_file(&self.peer_ca, false)?;
        for cert in CertificateDer::pem_slice_iter(&bytes) {
            roots.add(cert?)?;
        }
        if roots.is_empty() {
            return Err("remote gateway peer CA set is empty".into());
        }
        Ok(roots)
    }
}

fn validate_endpoint(endpoint: &str) -> Result<(), Box<dyn Error>> {
    let url = url::Url::parse(endpoint)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("remote endpoint must be an HTTPS origin without credentials".into());
    }
    Ok(())
}

pub(super) fn read_operator_file(path: &Path, private: bool) -> Result<Vec<u8>, Box<dyn Error>> {
    if !path.is_absolute() {
        return Err("remote gateway paths must be explicit absolute paths".into());
    }
    #[cfg(windows)]
    let file = super::windows::operator(path, private)?.file;
    #[cfg(not(windows))]
    let file = open_operator_file(path, private)?;
    read_bounded(file)
}

#[cfg(not(windows))]
fn open_operator_file(path: &Path, private: bool) -> Result<std::fs::File, Box<dyn Error>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err("remote gateway operator input is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let forbidden = if private { 0o077 } else { 0o022 };
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & forbidden != 0 {
            return Err("remote gateway operator file has unsafe ownership or permissions".into());
        }
    }
    Ok(file)
}

pub(super) fn read_bounded(file: std::fs::File) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err("remote gateway operator input exceeds 64 KiB".into());
    }
    Ok(bytes)
}

pub(super) fn public_key_digest(cert: &CertificateDer<'_>) -> Result<String, rustls::Error> {
    let parsed = rustls::server::ParsedCertificate::try_from(cert)?;
    Ok(format!(
        "{:x}",
        Sha256::digest(parsed.subject_public_key_info().as_ref())
    ))
}

// This protects operator files against other OS users. It is deliberately not
// presented as isolation from a worker running under the gateway's own UID.
#[cfg(not(windows))]
fn protected_path(path: &Path, directory: bool) -> Result<(), Box<dyn Error>> {
    if !path.is_absolute() {
        return Err("remote gateway paths must be explicit absolute paths".into());
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink()
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err("remote gateway protected path has the wrong file type".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(
                "remote gateway home/config/key must be owned by its OS account and private".into(),
            );
        }
    }
    #[cfg(not(unix))]
    return Err(
        "remote gateway needs a verified OS file-protection adapter on this platform".into(),
    );
    Ok(())
}

#[cfg(windows)]
pub(super) use super::windows::resolve_pinned_git_dir;

pub(super) fn gitdir_spec(raw: &str) -> Result<&str, Box<dyn Error>> {
    raw.lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "remote destination .git file is missing a valid gitdir directive".into())
}

#[cfg(not(windows))]
pub(super) fn resolve_pinned_git_dir(
    repo_root: &Path,
) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    if !repo_root.is_absolute() {
        return Err("remote destination repo_root must be an absolute path".into());
    }
    let root_meta = std::fs::symlink_metadata(repo_root)?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("remote destination repo_root must be a real non-symlink directory".into());
    }
    let canonical_root = std::fs::canonicalize(repo_root)?;
    let dot_git = repo_root.join(".git");
    let git_meta = std::fs::symlink_metadata(&dot_git)?;
    if git_meta.file_type().is_symlink() || (!git_meta.is_dir() && !git_meta.is_file()) {
        return Err("remote destination repo_root must contain a real .git entry".into());
    }
    let canonical_git_dir = if git_meta.is_dir() {
        std::fs::canonicalize(&dot_git)?
    } else {
        let raw = std::fs::read_to_string(&dot_git)?;
        let spec = gitdir_spec(&raw)?;
        let git_path = Path::new(spec);
        let resolved = if git_path.is_absolute() {
            git_path.to_path_buf()
        } else {
            canonical_root.join(git_path)
        };
        let resolved_meta = std::fs::symlink_metadata(&resolved)?;
        if resolved_meta.file_type().is_symlink() || !resolved_meta.is_dir() {
            return Err("remote destination gitdir must resolve to a real directory".into());
        }
        std::fs::canonicalize(&resolved)?
    };
    Ok((canonical_root, canonical_git_dir))
}

pub(super) type VerifiedCommandFile = (std::fs::File, Option<(u64, u64)>);

pub(super) fn open_verified_command_file(
    command: &[String],
) -> Result<VerifiedCommandFile, Box<dyn Error>> {
    if command.is_empty() || command.len() > 16 {
        return Err("remote verify_command must have 1..=16 arguments".into());
    }
    for arg in command {
        if arg.is_empty()
            || arg.len() > 1024
            || arg.contains('\0')
            || tachi_runtime_core::secret_scan::contains_secret_like(arg)
        {
            return Err("remote verify_command contains invalid or secret-like argument".into());
        }
    }
    let exe = Path::new(&command[0]);
    if !exe.is_absolute() {
        return Err("remote verify_command executable must be an absolute path".into());
    }
    let parent = exe
        .parent()
        .ok_or("remote verify_command executable has no parent directory")?;
    let parent_meta = std::fs::symlink_metadata(parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err("remote verify_command parent must be a real non-symlink directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        if (parent_meta.uid() != euid && parent_meta.uid() != 0) || parent_meta.mode() & 0o022 != 0
        {
            return Err(
                "remote verify_command parent directory must be owner/root-owned and non-group/world-writable"
                    .into(),
            );
        }
    }
    #[cfg(windows)]
    let file = {
        let extension = exe
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "exe" | "cmd" | "bat" | "ps1") {
            return Err("unsupported Windows verify_command extension".into());
        }
        super::windows::operator(exe, false)?.file
    };
    #[cfg(not(windows))]
    let file = {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        options
            .open(exe)
            .map_err(|_| "remote verify_command executable is unavailable or a symlink")?
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err("remote verify_command executable must be a regular file".into());
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o022 != 0
            || meta.mode() & 0o111 == 0
        {
            return Err(
                "remote verify_command executable must be owner-owned, non-group/world-writable, and executable"
                    .into(),
            );
        }
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(windows)]
    let identity = {
        let info = crate::managed_run_control::windows_status::validate_regular(&file)?;
        Some((
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ))
    };
    #[cfg(not(any(unix, windows)))]
    let identity = None;
    Ok((file, identity))
}

fn validate_verify_command(command: &[String]) -> Result<Option<(u64, u64)>, Box<dyn Error>> {
    open_verified_command_file(command).map(|(_, id)| id)
}

fn validate_destinations(
    destinations: &mut [DestinationPolicy],
    mode: DestinationExecutionMode,
) -> Result<(), Box<dyn Error>> {
    if destinations.len() > 64 {
        return Err("remote destination policies exceed bounded profile".into());
    }
    let mut repos = HashSet::new();
    for dest in destinations {
        if !repository_id(&dest.repository)
            || !repos.insert(dest.repository.clone())
            || !identifier(&dest.canonical_project)
            || !identifier(&dest.resource_slot)
            || !(1..=16).contains(&dest.max_concurrent_runs)
            || !(60..=3600).contains(&dest.lease_ttl_secs)
        {
            return Err("invalid remote destination policy identity, slot, or limits".into());
        }
        if let Some(timeout) = dest.review_timeout_secs {
            if !(5..=dest.lease_ttl_secs).contains(&timeout) {
                return Err("remote review_timeout_secs must be within 5..=lease_ttl_secs".into());
            }
        }
        if let Some(timeout) = dest.verify_timeout_secs {
            if !(5..=dest.lease_ttl_secs).contains(&timeout) {
                return Err("remote verify_timeout_secs must be within 5..=lease_ttl_secs".into());
            }
        }
        let (canonical_root, canonical_git_dir) = resolve_pinned_git_dir(&dest.repo_root)?;
        dest.canonical_repo_root = canonical_root;
        dest.canonical_git_dir = canonical_git_dir;
        let jobs: HashSet<_> = dest.allowed_jobs.iter().collect();
        if jobs.is_empty() || jobs.len() != dest.allowed_jobs.len() {
            return Err("remote destination allowed_jobs must be non-empty and unique".into());
        }
        if let Some(profile_name) = dest.review_profile.as_deref() {
            let Some(profile) = tachi_dispatch::native_session_profile(profile_name) else {
                return Err("unknown remote review_profile".into());
            };
            if profile.writable {
                return Err("remote review_profile must be read-only".into());
            }
            if !tachi_dispatch::resolve_dispatch_profile(profile_name)
                .is_some_and(|profile| profile.role == "senior_reviewer")
            {
                return Err("remote review_profile must be a reviewer".into());
            }
        } else if jobs.contains(&JobKind::ReviewRevision) {
            return Err("review_revision destination requires review_profile".into());
        }
        if jobs.contains(&JobKind::VerifyPr) {
            let Some(verify_policy) = dest.verify_policy.as_deref() else {
                return Err("verify_pr destination requires verify_policy".into());
            };
            if !identifier(verify_policy) {
                return Err("invalid remote verify_policy identifier".into());
            }
            if mode == DestinationExecutionMode::Execute {
                let Some(cmd) = dest.verify_command.as_deref() else {
                    return Err("execute mode verify_pr destination requires verify_command".into());
                };
                dest.verify_command_identity = validate_verify_command(cmd)?;
            } else if let Some(cmd) = dest.verify_command.as_deref() {
                dest.verify_command_identity = validate_verify_command(cmd)?;
            }
        } else {
            if let Some(verify_policy) = dest.verify_policy.as_deref() {
                if !identifier(verify_policy) {
                    return Err("invalid remote verify_policy identifier".into());
                }
            }
            if let Some(cmd) = dest.verify_command.as_deref() {
                dest.verify_command_identity = validate_verify_command(cmd)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_enrollment_requires_exact_non_git_file_grants_for_edits() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut input = json!({
            "workspace_id":"desk","enrollment_revision":1,"canonical_project":"project",
            "root":temp.path(),"allowed_operations":["apply_edit"],"adapter_profile":"codex_terra_write",
            "resource_slot":"slot","max_concurrent_runs":2,"lease_ttl_secs":30,
            "write_policy":{"allowed_files":["dir/file.MAN"]}
        });
        let validate = |input: &serde_json::Value| {
            let mut policy: WorkspacePolicy = serde_json::from_value(input.clone()).unwrap();
            policy.validate(DestinationExecutionMode::AdmitOnly)
        };
        validate(&input).unwrap();
        for path in [
            ".git",
            ".git/config",
            "sub/.GIT/hooks",
            "a/../b",
            "C:/out",
            "glob/*",
        ] {
            input["write_policy"]["allowed_files"] = json!([path]);
            assert!(validate(&input).is_err(), "{path}");
        }
        input.as_object_mut().unwrap().remove("write_policy");
        assert!(validate(&input).is_err());
        input["allowed_operations"] = json!(["inspect"]);
        validate(&input).unwrap();
        input["write_policy"] = json!({"allowed_files":["file.MAN"]});
        assert!(validate(&input).is_err());
        input["allowed_operations"] = json!(["apply_edit", "apply_edit"]);
        assert!(validate(&input).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_root_cannot_alias_gateway_authority_or_run_storage() {
        use serde_json::json;
        use std::os::unix::fs::{symlink, PermissionsExt};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for name in ["home", "work", "runs", "keys", "operator"] {
            let path = dir.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = dir.join("operator/config");
        let key = dir.join("keys/private");
        std::fs::write(&key, "fixture").unwrap();
        symlink(dir.join("work"), dir.join("link")).unwrap();
        let mut config = json!({
            "schema_version":"tachi.remote_gateway.v1", "agent_identity_id":"destination",
            "host_id":"host", "issuer_id":"issuer", "trust_domain":"owner",
            "home":dir.join("home"), "worker_runs_dir":dir.join("runs"), "bind":"127.0.0.1:1",
            "certificate":"cert", "private_key":key, "peer_ca":"ca", "execution_mode":"admit_only",
            "peers":[{"agent_identity_id":"origin","host_id":"peer","public_key_sha256":"a".repeat(64)}],
            "workspaces":[{"workspace_id":"desk","enrollment_revision":7,"canonical_project":"project",
                "root":dir.join("work"),"allowed_operations":["inspect"],"adapter_profile":"codex_terra_write",
                "resource_slot":"slot","max_concurrent_runs":2,"lease_ttl_secs":30}]
        });
        let load = |value: &serde_json::Value| {
            std::fs::write(&file, value.to_string()).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            GatewayConfig::load(&file)
        };
        load(&config).unwrap();
        for name in ["home", "runs", "keys", "operator", "link/"] {
            config["workspaces"][0]["root"] = json!(dir.join(name));
            assert!(load(&config).is_err(), "{name}");
        }
    }

    #[test]
    fn admit_only_destination_validation_enforces_readonly_profile_real_repo_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let real_repo = dir.path().join("repo");
        std::fs::create_dir_all(real_repo.join(".git")).unwrap();
        let valid = DestinationPolicy {
            repository: "owner/example".into(),
            canonical_project: "a".repeat(64),
            repo_root: real_repo.clone(),
            canonical_repo_root: PathBuf::new(),
            canonical_git_dir: PathBuf::new(),
            allowed_jobs: vec![JobKind::ReviewRevision, JobKind::VerifyPr],
            review_profile: Some("codex_sol_review".into()),
            review_timeout_secs: Some(60),
            verify_policy: Some("dgx2_acceptance_v1".into()),
            verify_command: None,
            verify_command_identity: None,
            verify_timeout_secs: Some(60),
            resource_slot: "slot-1".into(),
            max_concurrent_runs: 2,
            lease_ttl_secs: 600,
        };
        validate_destinations(&mut [valid.clone()], DestinationExecutionMode::AdmitOnly).unwrap();
        assert!(
            validate_destinations(&mut [valid.clone()], DestinationExecutionMode::Execute).is_err(),
            "execute mode verify_pr must require verify_command"
        );

        let mut writable = valid.clone();
        writable.review_profile = Some("codex_terra_write".into());
        assert!(
            validate_destinations(&mut [writable], DestinationExecutionMode::AdmitOnly).is_err()
        );

        let mut research = valid.clone();
        research.review_profile = Some("codex_sol_research".into());
        assert!(
            validate_destinations(&mut [research], DestinationExecutionMode::AdmitOnly)
                .unwrap_err()
                .to_string()
                .contains("must be a reviewer")
        );

        let mut bad_limit = valid.clone();
        bad_limit.max_concurrent_runs = 0;
        assert!(
            validate_destinations(&mut [bad_limit], DestinationExecutionMode::AdmitOnly).is_err()
        );

        let mut bad_ttl = valid.clone();
        bad_ttl.lease_ttl_secs = 15;
        assert!(
            validate_destinations(&mut [bad_ttl], DestinationExecutionMode::AdmitOnly).is_err()
        );

        let mut bad_timeout = valid.clone();
        bad_timeout.review_timeout_secs = Some(601);
        assert!(
            validate_destinations(&mut [bad_timeout], DestinationExecutionMode::AdmitOnly).is_err()
        );

        let mut not_git = valid.clone();
        let plain_dir = dir.path().join("not-git");
        std::fs::create_dir_all(&plain_dir).unwrap();
        not_git.repo_root = plain_dir;
        assert!(
            validate_destinations(&mut [not_git], DestinationExecutionMode::AdmitOnly).is_err()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("accept-pr.sh");
            std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut exec_valid = valid.clone();
            exec_valid.verify_command = Some(vec![script.to_string_lossy().into_owned()]);
            validate_destinations(&mut [exec_valid], DestinationExecutionMode::Execute).unwrap();

            let link_script = dir.path().join("accept-link.sh");
            std::os::unix::fs::symlink(&script, &link_script).unwrap();
            let mut symlink_cmd = valid.clone();
            symlink_cmd.verify_command = Some(vec![link_script.to_string_lossy().into_owned()]);
            assert!(
                validate_destinations(&mut [symlink_cmd], DestinationExecutionMode::Execute)
                    .is_err()
            );

            let link_repo = dir.path().join("link-repo");
            std::os::unix::fs::symlink(&real_repo, &link_repo).unwrap();
            let mut symlinked = valid;
            symlinked.repo_root = link_repo;
            assert!(
                validate_destinations(&mut [symlinked], DestinationExecutionMode::AdmitOnly)
                    .is_err()
            );
        }
    }
}
