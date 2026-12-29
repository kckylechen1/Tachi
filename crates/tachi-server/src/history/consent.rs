//! Owner-local consent and enrolled client token store for cross-workspace
//! external harness activity reads (`$TACHI_HOME/harness_activity.json`).
//!
//! Off by default. Never mutated from HTTP or MCP handlers.

use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::str::FromStr;

pub(crate) const CONFIG_FILENAME: &str = "harness_activity.json";
const CONFIG_VERSION: u32 = 1;
const MAX_CONFIG_BYTES: usize = 16 * 1024;
const TOKEN_PREFIX: &str = "tha_";
const TOKEN_HEX_LEN: usize = 64;
const TOKEN_TOTAL_LEN: usize = TOKEN_PREFIX.len() + TOKEN_HEX_LEN;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ActivityHarness {
    Codex,
    Claude,
    Dsh,
    Zcode,
    Reiclaw,
}

impl ActivityHarness {
    pub(crate) const ALL: [Self; 5] = [
        Self::Codex,
        Self::Claude,
        Self::Dsh,
        Self::Zcode,
        Self::Reiclaw,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Dsh => "dsh",
            Self::Zcode => "zcode",
            Self::Reiclaw => "reiclaw",
        }
    }
}

impl fmt::Display for ActivityHarness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ActivityHarness {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            "dsh" => Ok(Self::Dsh),
            "zcode" => Ok(Self::Zcode),
            "reiclaw" => Ok(Self::Reiclaw),
            _ => Err(format!(
                "unsupported harness '{raw}' (expected one of: codex, claude, dsh, zcode, reiclaw)"
            )),
        }
    }
}

pub(crate) fn parse_harness_list(values: &[String]) -> Result<Vec<ActivityHarness>, String> {
    let mut out = BTreeSet::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("harness name must not be empty".into());
        }
        out.insert(ActivityHarness::from_str(trimmed)?);
    }
    Ok(out.into_iter().collect())
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnrolledClientToken {
    pub sha256: String,
    pub enrolled_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct HarnessActivityConfig {
    pub version: u32,
    #[serde(default)]
    pub enabled_harnesses: BTreeSet<ActivityHarness>,
    #[serde(default)]
    pub client_tokens: BTreeMap<String, EnrolledClientToken>,
}

impl Default for HarnessActivityConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            enabled_harnesses: BTreeSet::new(),
            client_tokens: BTreeMap::new(),
        }
    }
}

impl HarnessActivityConfig {
    pub(super) fn revoke(&mut self, raw_client_id: &str) -> Result<(), String> {
        self.client_tokens
            .remove(&validate_client_id(raw_client_id)?);
        Ok(())
    }

    /// Constant-time check against all enrolled client token SHA-256 digests.
    pub(crate) fn admits_bearer_token(&self, bearer: &str) -> Option<&str> {
        if bearer.len() != TOKEN_TOTAL_LEN {
            return None;
        }
        let hex = bearer.strip_prefix(TOKEN_PREFIX)?;
        if !is_lower_hex(hex, TOKEN_HEX_LEN) {
            return None;
        }
        let claimed: [u8; 32] = Sha256::digest(bearer.as_bytes()).into();
        let mut matched: Option<&str> = None;
        for (client_id, entry) in &self.client_tokens {
            let Some(expected) = decode_hex_32(&entry.sha256) else {
                continue;
            };
            let mut diff = 0u8;
            for i in 0..32 {
                diff |= claimed[i] ^ expected[i];
            }
            if diff == 0 && matched.is_none() {
                matched = Some(client_id.as_str());
            }
        }
        matched
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct EnrollmentReceipt {
    pub contract: &'static str,
    pub client: String,
    pub token: String,
    pub enrolled_at: String,
}

pub(crate) fn validate_client_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 64 {
        return Err("client ID must be 1..=64 ASCII characters".into());
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err("client ID must start with a lowercase letter or digit".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err("client ID must match ^[a-z0-9][a-z0-9_-]{0,63}$".into());
    }
    Ok(id.to_owned())
}

fn is_lower_hex(raw: &str, expected_len: usize) -> bool {
    raw.len() == expected_len
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex_32(raw: &str) -> Option<[u8; 32]> {
    if !is_lower_hex(raw, 64) {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = raw.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn validate_config(config: &HarnessActivityConfig, path: &Path) -> Result<(), String> {
    if config.version != CONFIG_VERSION {
        return Err(format!(
            "unsupported harness activity config version {} in {} (expected {CONFIG_VERSION})",
            config.version,
            path.display()
        ));
    }
    for (client_id, entry) in &config.client_tokens {
        let canonical = validate_client_id(client_id)?;
        if canonical != *client_id {
            return Err(format!(
                "non-canonical client ID '{client_id}' in {}",
                path.display()
            ));
        }
        if !is_lower_hex(&entry.sha256, 64) {
            return Err(format!(
                "invalid sha256 digest for client '{client_id}' in {}",
                path.display()
            ));
        }
        if entry.enrolled_at.parse::<jiff::Timestamp>().is_err() {
            return Err(format!(
                "invalid enrolled_at timestamp for client '{client_id}' in {}",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn load_config(tachi_home: &Path) -> Result<HarnessActivityConfig, String> {
    let raw = match read_config_bytes(tachi_home)? {
        Some(raw) => raw,
        None => return Ok(HarnessActivityConfig::default()),
    };
    let path = tachi_home.join(CONFIG_FILENAME);
    let config: HarnessActivityConfig = serde_json::from_slice(&raw)
        .map_err(|err| format!("parse harness activity config {}: {err}", path.display()))?;
    validate_config(&config, &path)?;
    Ok(config)
}

#[cfg(unix)]
fn read_config_bytes(tachi_home: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let path = tachi_home.join(CONFIG_FILENAME);
    let dir_file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(tachi_home)
    {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "open harness activity config dir {}: {err}",
                tachi_home.display()
            ))
        }
    };
    let fd = unsafe {
        libc::openat(
            dir_file.as_raw_fd(),
            c"harness_activity.json".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(format!(
                "harness activity config {} must be a regular file, not a symlink",
                path.display()
            ));
        }
        return Err(format!(
            "open harness activity config {}: {err}",
            path.display()
        ));
    }
    let file = unsafe { File::from_raw_fd(fd) };

    let euid = unsafe { libc::geteuid() };
    let dir_meta = dir_file.metadata().map_err(|err| {
        format!(
            "stat harness activity config dir {}: {err}",
            tachi_home.display()
        )
    })?;
    if !dir_meta.is_dir() || dir_meta.uid() != euid || (dir_meta.mode() & 0o022 != 0) {
        return Err(format!(
            "harness activity config dir {} must be owner-owned and not group- or world-writable",
            tachi_home.display()
        ));
    }
    let file_meta = file
        .metadata()
        .map_err(|err| format!("stat harness activity config {}: {err}", path.display()))?;
    if !file_meta.file_type().is_file() {
        return Err(format!(
            "harness activity config {} must be a regular file",
            path.display()
        ));
    }
    if file_meta.uid() != euid {
        return Err(format!(
            "harness activity config {} must be owned by current uid {euid}",
            path.display()
        ));
    }
    if file_meta.mode() & 0o077 != 0 {
        return Err(format!(
            "harness activity config {} must be owner-only (no group or world permissions)",
            path.display()
        ));
    }
    if file_meta.len() > MAX_CONFIG_BYTES as u64 {
        return Err(format!(
            "harness activity config {} exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        ));
    }
    let mut raw = Vec::new();
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|err| format!("read harness activity config {}: {err}", path.display()))?;
    if raw.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "harness activity config {} exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        ));
    }
    Ok(Some(raw))
}

#[cfg(not(unix))]
fn read_config_bytes(tachi_home: &Path) -> Result<Option<Vec<u8>>, String> {
    let path = tachi_home.join(CONFIG_FILENAME);
    let link_meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "stat harness activity config {}: {err}",
                path.display()
            ))
        }
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(format!(
            "harness activity config {} must be a regular file",
            path.display()
        ));
    }
    if link_meta.len() > MAX_CONFIG_BYTES as u64 {
        return Err(format!(
            "harness activity config {} exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        ));
    }
    let mut raw = Vec::new();
    File::open(&path)
        .and_then(|f| f.take((MAX_CONFIG_BYTES + 1) as u64).read_to_end(&mut raw))
        .map_err(|err| format!("read harness activity config {}: {err}", path.display()))?;
    if raw.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "harness activity config {} exceeds {MAX_CONFIG_BYTES} bytes",
            path.display()
        ));
    }
    Ok(Some(raw))
}

pub(crate) fn save_config(tachi_home: &Path, config: &HarnessActivityConfig) -> Result<(), String> {
    let path = tachi_home.join(CONFIG_FILENAME);
    validate_config(config, &path)?;
    ensure_owner_dir(tachi_home)?;
    let mut bytes = serde_json::to_vec_pretty(config)
        .map_err(|err| format!("serialize harness activity config: {err}"))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "harness activity config exceeds {MAX_CONFIG_BYTES} bytes"
        ));
    }
    write_atomic_owner_only(tachi_home, &path, &bytes)
}

#[cfg(unix)]
fn ensure_owner_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "harness activity config dir {} must be a real directory",
                    dir.display()
                ));
            }
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid || (meta.mode() & 0o022 != 0) {
                return Err(format!(
                    "harness activity config dir {} must be owner-owned and not group- or world-writable",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| {
                format!(
                    "create harness activity config dir {}: {err}",
                    dir.display()
                )
            }),
        Err(err) => Err(format!(
            "stat harness activity config dir {}: {err}",
            dir.display()
        )),
    }
}

#[cfg(not(unix))]
fn ensure_owner_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| {
        format!(
            "create harness activity config dir {}: {err}",
            dir.display()
        )
    })
}

#[cfg(unix)]
fn write_atomic_owner_only(tachi_home: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut suffix = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut suffix);
    let tmp_path = tachi_home.join(format!(
        ".{CONFIG_FILENAME}.tmp.{}",
        encode_lower_hex(&suffix)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|err| format!("create temp config {}: {err}", tmp_path.display()))?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp config {}: {err}", tmp_path.display()));
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "commit harness activity config {}: {err}",
            target.display()
        ));
    }
    if let Ok(dir) = File::open(tachi_home) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_atomic_owner_only(tachi_home: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut suffix = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut suffix);
    let tmp_path = tachi_home.join(format!(
        ".{CONFIG_FILENAME}.tmp.{}",
        encode_lower_hex(&suffix)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|err| format!("create temp config {}: {err}", tmp_path.display()))?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp config {}: {err}", tmp_path.display()));
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "commit harness activity config {}: {err}",
            target.display()
        ));
    }
    Ok(())
}

// Lock a stable sibling because saving the config replaces its inode.
fn lock_config(tachi_home: &Path) -> io::Result<File> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    #[cfg(windows)]
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    #[cfg(windows)]
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    #[cfg(windows)]
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(tachi_home.join(".harness_activity.lock"))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("lock must be a regular file"));
    }
    #[cfg(windows)]
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "lock must not be a symlink or reparse point",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        // SAFETY: geteuid has no preconditions and file owns the descriptor.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other("lock must be owned by the current user"));
        }
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    #[cfg(not(unix))]
    file.lock()?;
    Ok(file)
}

pub(crate) fn update_config_locked<T>(
    tachi_home: &Path,
    mutate: impl FnOnce(&mut HarnessActivityConfig) -> Result<T, String>,
) -> Result<T, String> {
    ensure_owner_dir(tachi_home)?;
    let _lock = lock_config(tachi_home).map_err(|err| {
        format!(
            "lock harness activity config in {}: {err}",
            tachi_home.display()
        )
    })?;
    let mut config = load_config(tachi_home)?;
    let result = mutate(&mut config)?;
    save_config(tachi_home, &config)?;
    Ok(result)
}

pub(crate) fn enroll_client(
    tachi_home: &Path,
    raw_client_id: &str,
) -> Result<EnrollmentReceipt, String> {
    let client = validate_client_id(raw_client_id)?;
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let token = format!("{TOKEN_PREFIX}{}", encode_lower_hex(&secret));
    let sha256 = encode_lower_hex(&Sha256::digest(token.as_bytes()));
    update_config_locked(tachi_home, |config| {
        let enrolled_at = jiff::Timestamp::now().to_string();
        config.client_tokens.insert(
            client.clone(),
            EnrolledClientToken {
                sha256,
                enrolled_at: enrolled_at.clone(),
            },
        );
        Ok(EnrollmentReceipt {
            contract: "tachi.harness_activity_enrollment.v1",
            client,
            token,
            enrolled_at,
        })
    })
}

pub(crate) fn revoke_client(
    tachi_home: &Path,
    raw_client_id: &str,
) -> Result<HarnessActivityConfig, String> {
    update_config_locked(tachi_home, |config| {
        config.revoke(raw_client_id)?;
        Ok(config.clone())
    })
}
