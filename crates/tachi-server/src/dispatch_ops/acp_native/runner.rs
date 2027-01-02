use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, Command};

use super::super::dispatch::{DispatchResult, DispatchRunOutcome};
use super::super::dispatch_v2::append_trajectory_event;
use super::codex_app_server::CodexAppServerConnection;
use super::session::write_native_acp_session_record;
use super::supervised::SessionDriver;
use super::{
    NativeAcpConnection, NativeAcpDeferredArtifacts, NativeAcpEventTarget, NativeAcpPromptOutcome,
    NativeAcpRunSpec, ACP_STREAM_FILE,
};

/// Adapter stderr kept for a failure message: only its last bytes are held,
/// however much the adapter writes.
const STDERR_TAIL_BYTES: usize = 16 * 1024;
/// A descendant that inherited the adapter's stderr can hold the pipe open
/// after the adapter itself exited. The dispatch finishes with what was read
/// by then; the adapter's auth snapshot must not wait for that descendant.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

type StderrTail = Arc<Mutex<Vec<u8>>>;

/// Keeps the last [`STDERR_TAIL_BYTES`] of the stream, cut on a character
/// boundary so a valid UTF-8 stream stays valid after the cut.
fn append_stderr_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    tail.extend_from_slice(chunk);
    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
    let continuation_bytes = tail[excess..]
        .iter()
        .take_while(|byte| **byte & 0xC0 == 0x80)
        .count();
    tail.drain(..excess + continuation_bytes);
}

/// Drains the adapter's stderr while the session runs, whatever its encoding,
/// so the adapter never blocks on a full pipe.
fn spawn_stderr_drain(stderr: ChildStderr) -> (tokio::task::JoinHandle<()>, StderrTail) {
    let tail: StderrTail = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::clone(&tail);
    let task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut chunk = [0u8; 8192];
        while let Ok(read) = stderr.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            append_stderr_tail(
                &mut shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
                &chunk[..read],
            );
        }
    });
    (task, tail)
}

/// Waits up to `limit` for the drain and returns what was read, lossily
/// decoded, and whether the pipe was still open when the limit ran out.
async fn collect_stderr(
    mut task: tokio::task::JoinHandle<()>,
    tail: &StderrTail,
    limit: Duration,
) -> (String, bool) {
    let held_open = tokio::time::timeout(limit, &mut task).await.is_err();
    if held_open {
        task.abort();
    }
    let tail = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    (String::from_utf8_lossy(&tail).into_owned(), held_open)
}

/// Credential files a native adapter may hold in its private runtime: the
/// snapshot itself plus opencode v2's import of it into a local credential store.
const NATIVE_AUTH_FILES: [&std::ffi::CStr; 6] = [
    c"auth.json",
    c"auth.json.lock",
    c"auth.json.commit.lock",
    c"opencode.db",
    c"opencode.db-wal",
    c"opencode.db-shm",
];

#[derive(Default)]
struct NativeAuthCleanup {
    #[cfg(unix)]
    parents: Vec<std::fs::File>,
    #[cfg(unix)]
    ephemeral_dirs: Vec<std::path::PathBuf>,
    #[cfg(windows)]
    parent: Option<crate::managed_run_control::windows_status::DirectoryAuthority>,
}
impl NativeAuthCleanup {
    fn cleanup(&mut self) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        #[cfg(unix)]
        for parent in &self.parents {
            use std::os::fd::AsRawFd;
            // Never traverse a worker-replaced path. A renamed parent is still
            // this run's exact opened directory, including refreshed auth.
            for name in NATIVE_AUTH_FILES {
                if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ENOENT) && first_err.is_none() {
                        first_err = Some(format!("native provider auth cleanup failed: {error}"));
                    }
                }
            }
        }
        #[cfg(unix)]
        self.parents.clear();
        #[cfg(unix)]
        for dir in std::mem::take(&mut self.ephemeral_dirs) {
            match std::fs::symlink_metadata(&dir) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if let Err(error) = std::fs::remove_file(&dir) {
                        if error.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                            first_err =
                                Some(format!("native ephemeral runtime cleanup failed: {error}"));
                        }
                    }
                }
                Ok(_) => {
                    if let Err(error) = std::fs::remove_dir_all(&dir) {
                        if error.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                            first_err =
                                Some(format!("native ephemeral runtime cleanup failed: {error}"));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if first_err.is_none() => {
                    first_err = Some(format!("native ephemeral runtime cleanup failed: {error}"));
                }
                Err(_) => {}
            }
        }
        #[cfg(windows)]
        if let Some(parent) = &self.parent {
            use crate::managed_run_control::windows_status::{
                delete_by_handle, open_relative, validate_regular,
            };
            use windows_sys::Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_OPEN};
            use windows_sys::Win32::Storage::FileSystem::DELETE;
            let mut failure = None;
            for name in NATIVE_AUTH_FILES {
                let file = open_relative(
                    parent.directory(),
                    name.to_str().expect("ASCII credential name").as_ref(),
                    DELETE,
                    0,
                    FILE_OPEN,
                    FILE_NON_DIRECTORY_FILE,
                    None,
                );
                let result = match file {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => Err(e.to_string()),
                    Ok(file) => validate_regular(&file).and_then(|info| {
                        if info.nNumberOfLinks != 1 {
                            return Err("native credential hard link refused".into());
                        }
                        delete_by_handle(&file).map_err(|e| e.to_string())
                    }),
                };
                if let Err(e) = result {
                    failure = Some(e);
                }
            }
            if let Some(e) = failure {
                return Err(format!("native provider auth cleanup failed: {e}"));
            }
            self.parent = None;
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn allocate_grok_socket_dir(cleanup: &mut NativeAuthCleanup) -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let tmp_root = std::fs::canonicalize("/tmp")
        .map_err(|e| format!("resolve canonical /tmp for grok socket dir: {e}"))?;
    let hex = uuid::Uuid::new_v4().simple().to_string();
    let dir = tmp_root.join(format!("tg-{}", &hex[..16]));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("create private grok socket dir {}: {e}", dir.display()))?;
    cleanup.ephemeral_dirs.push(dir.clone());
    let sock = dir.join("h.sock");
    if sock.as_os_str().len() >= 100 {
        return Err(format!(
            "grok socket path '{}' exceeds Unix SUN_LEN safety budget",
            sock.display()
        ));
    }
    Ok(dir)
}
impl Drop for NativeAuthCleanup {
    fn drop(&mut self) {
        // Cancellation/panic fallback only; every ordinary return explicitly
        // propagates this obligation to the canonical terminal finalizer.
        let _ = self.cleanup();
    }
}

fn native_command(
    spec: &NativeAcpRunSpec,
    run_dir: &Path,
) -> Result<(Command, NativeAuthCleanup), String> {
    let mut cleanup = NativeAuthCleanup::default();
    if spec.managed
        && !matches!(
            spec.metadata["profile_contract"]["dialect"].as_str(),
            Some("acp" | "codex_app_server")
        )
    {
        return Err(
            "native profile has no supported session dialect; no adapter process was spawned"
                .into(),
        );
    }
    let mut command = if spec.managed {
        let runtime = run_dir
            .canonicalize()
            .map_err(|e| format!("resolve private native run directory: {e}"))?
            .join("runtime");
        std::fs::create_dir_all(&runtime)
            .map_err(|e| format!("create private native runtime: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let cwd = spec
            .sandbox_cwd
            .as_deref()
            .ok_or("native profile has no managed sandbox workspace")?;
        let mut sandbox_options = spec.sandbox_options.clone();
        #[cfg(unix)]
        let grok_socket_path =
            if spec.metadata["profile_contract"]["backend"].as_str() == Some("grok") {
                let dir = allocate_grok_socket_dir(&mut cleanup)?;
                let sock = dir.join("h.sock");
                sandbox_options.extra_writable_paths.push(dir);
                Some(sock)
            } else {
                None
            };
        let invocation = tachi_dispatch::native_sandbox_command_with_options(
            std::ffi::OsStr::new(&spec.command),
            &spec
                .args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
            cwd,
            &runtime,
            spec.metadata["profile_contract"]["writable"] == true,
            &sandbox_options,
        )?;
        let mut command = Command::new(invocation.program);
        command.args(invocation.args).env_clear();
        for key in [
            "PATH",
            "LANG",
            "LC_ALL",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "NO_PROXY",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        // On macOS, `com.apple.SecurityServer` is denied by default to isolate
        // the user's Keychain; provide the system root CA bundle explicitly so
        // `rustls-native-certs` / OpenSSL / Go verify TLS without querying
        // `SecurityServer` when no custom `SSL_CERT_FILE` is configured.
        #[cfg(target_os = "macos")]
        if std::env::var_os("SSL_CERT_FILE").is_none() && Path::new("/etc/ssl/cert.pem").is_file() {
            command.env("SSL_CERT_FILE", "/etc/ssl/cert.pem");
        }
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        // Isolation variables are server-owned and cannot be widened by a profile's credentials.
        for (key, value) in invocation.env {
            command.env(key, value);
        }
        snapshot_provider_auth(spec, &runtime, &mut command, &mut cleanup)?;
        #[cfg(unix)]
        if let Some(sock) = grok_socket_path {
            command.env("GROK_AGENT_HOST_SOCKET", sock);
        }
        command
    } else {
        let mut command = Command::new(&spec.command);
        command.args(&spec.args);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        // An unmanaged adapter still runs with this process's environment.
        memcore::child_env::withhold_process_marker(command.as_std_mut());
        command
    };
    if spec.cwd_authority.is_none() {
        command.current_dir(&spec.cwd);
    }
    for key in &spec.env_remove {
        command.env_remove(key);
    }
    Ok((command, cleanup))
}

#[cfg(windows)]
fn pin_provider_file(
    path: &Path,
) -> Result<
    (
        crate::managed_run_control::windows_status::DirectoryAuthority,
        std::fs::File,
    ),
    String,
> {
    use crate::managed_run_control::windows_status::{
        open_relative, validate_regular, DirectoryAuthority,
    };
    use windows_sys::Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_OPEN};
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    let parent = DirectoryAuthority::open(path.parent().ok_or("invalid provider directory")?, 0)
        .map_err(|e| e.to_string())?;
    let file = open_relative(
        parent.directory(),
        path.file_name().ok_or("missing provider file")?,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
        None,
    )
    .map_err(|e| e.to_string())?;
    if validate_regular(&file)?.nNumberOfLinks != 1 {
        return Err("native credential hard link refused".into());
    }
    Ok((parent, file))
}

#[cfg(windows)]
fn write_windows_snapshot(
    runtime: &Path,
    destination: &Path,
    body: &[u8],
    cleanup: &mut NativeAuthCleanup,
) -> Result<(), String> {
    use crate::managed_run_control::windows_status::{
        open_relative, validate_directory, DirectoryAuthority,
    };
    use std::io::Write;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_IF,
    };
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    let dir = destination.parent().ok_or("missing snapshot parent")?;
    let root = DirectoryAuthority::open(runtime, 0).map_err(|e| e.to_string())?;
    let mut pins: Vec<std::fs::File> = Vec::new();
    for name in dir.strip_prefix(runtime).map_err(|e| e.to_string())?.iter() {
        let parent = pins.last().unwrap_or_else(|| root.directory());
        let next = open_relative(
            parent,
            name,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_OPEN_IF,
            FILE_DIRECTORY_FILE,
            None,
        )
        .map_err(|e| e.to_string())?;
        validate_directory(&next).map_err(|e| e.to_string())?;
        pins.push(next);
    }
    let parent = DirectoryAuthority::open(dir, 0).map_err(|e| e.to_string())?;
    // Inherit the runtime DACL (gateway and this run's restricting SID).
    let mut file = open_relative(
        parent.directory(),
        "auth.json".as_ref(),
        GENERIC_WRITE,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
        None,
    )
    .map_err(|e| e.to_string())?;
    cleanup.parent = Some(parent);
    file.write_all(body)
        .and_then(|_| file.sync_all())
        .map_err(|e| e.to_string())
}

/// The fixed native credential policy snapshots one provider credential, never a
/// host config, history, MCP definition or writable provider home. Refreshed
/// tokens stay private and are removed with the run.
fn snapshot_provider_auth(
    spec: &NativeAcpRunSpec,
    runtime: &Path,
    command: &mut Command,
    cleanup: &mut NativeAuthCleanup,
) -> Result<(), String> {
    let env_dir = |key: &str| {
        spec.env
            .get(key)
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os(key).map(std::path::PathBuf::from))
    };
    let host_home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    #[cfg(windows)]
    let host_home = env_dir("USERPROFILE").or(host_home);
    let contract = &spec.metadata["profile_contract"];
    let backend = contract["backend"].as_str().unwrap_or("");
    let unavailable = || {
        format!("native {backend} authentication snapshot is unavailable; configure the provider account before starting; no adapter process was spawned")
    };
    let (source, destination) = match backend {
        "codex" => {
            let source = env_dir("CODEX_HOME")
                .or_else(|| host_home.as_ref().map(|home| home.join(".codex")));
            let target = runtime.join("home/.codex");
            command.env("CODEX_HOME", &target);
            (
                source.map(|dir| SnapshotSource::CodexFile(dir.join("auth.json"))),
                target.join("auth.json"),
            )
        }
        "opencode" => {
            let store = env_dir("XDG_DATA_HOME").map(|dir| dir.join("opencode"));
            #[cfg(windows)]
            let store = env_dir("OPENCODE_DATA_DIR").or(store).or_else(|| {
                ["LOCALAPPDATA", "APPDATA"]
                    .into_iter()
                    .filter_map(env_dir)
                    .map(|dir| dir.join("opencode"))
                    .find(|dir| {
                        dir.join("opencode.db").is_file() || dir.join("auth.json").is_file()
                    })
            });
            let store = store.or_else(|| {
                host_home
                    .as_ref()
                    .map(|home| home.join(".local/share/opencode"))
            });
            // opencode v2 keeps the live (refreshed) credentials in its db and
            // leaves a migrated auth.json behind, so a credential db wins. Older
            // releases keep sessions in the same db file and auth in auth.json.
            let source = store.map(|store| {
                let db = store.join("opencode.db");
                SnapshotSource::Opencode {
                    db: db.is_file().then_some(db),
                    legacy: store.join("auth.json"),
                }
            });
            (source, runtime.join("data/opencode/auth.json"))
        }
        "grok" => {
            let source = env_dir("GROK_HOME")
                .or_else(|| host_home.as_ref().map(|home| home.join(".grok")));
            let target = runtime.join("home/.grok");
            // Ensure test/host GROK_HOME overrides never leak into the child;
            // the confined worker resolves `$HOME/.grok/auth.json` inside runtime.
            command.env_remove("GROK_HOME");
            (
                source.map(|dir| SnapshotSource::CodexFile(dir.join("auth.json"))),
                target.join("auth.json"),
            )
        }
        _ => return Err("native profile has no declared credential policy".into()),
    };
    #[cfg(not(windows))]
    std::fs::create_dir_all(destination.parent().expect("provider auth parent"))
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let parent = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(destination.parent().expect("provider auth parent"))
            .map_err(|e| e.to_string())?;
        cleanup.parents.push(parent);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = cleanup;
    #[cfg(windows)]
    let read_file = |source: &Path| -> Result<Vec<u8>, String> {
        use std::io::Read;
        let (_parent, file) = pin_provider_file(source).map_err(|_| unavailable())?;
        let mut bytes = Vec::new();
        file.take(NATIVE_AUTH_SNAPSHOT_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "native provider auth snapshot is unreadable")?;
        Ok(bytes)
    };
    #[cfg(not(windows))]
    let read_file = |source: &Path| -> Result<Vec<u8>, String> {
        if !source.is_file() {
            return Err(unavailable());
        }
        let metadata = std::fs::metadata(source).map_err(|e| e.to_string())?;
        if metadata.len() > NATIVE_AUTH_SNAPSHOT_MAX_BYTES as u64 {
            return Err("native provider auth snapshot exceeds 1 MiB".into());
        }
        std::fs::read(source).map_err(|_| "native provider auth snapshot is unreadable".into())
    };
    let body = match source.ok_or_else(unavailable)? {
        SnapshotSource::CodexFile(source) => read_file(&source)?,
        SnapshotSource::Opencode { db, legacy } => {
            let model = contract["model"].as_str().unwrap_or("");
            let lifetime = contract["lifetime_timeout_secs"].as_u64().unwrap_or(0);
            let now_secs = jiff::Timestamp::now().as_second();
            match db
                .as_deref()
                .map(|db| opencode_db_auth_snapshot(db, model, lifetime, now_secs))
                .transpose()?
                .flatten()
            {
                Some(body) => body,
                None => {
                    let raw = read_file(&legacy)?;
                    opencode_legacy_auth_snapshot(&raw, model, lifetime, now_secs)?
                }
            }
        }
    };
    if body.len() > NATIVE_AUTH_SNAPSHOT_MAX_BYTES {
        return Err("native provider auth snapshot exceeds 1 MiB".into());
    }
    if !serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .is_some_and(|value| value.as_object().is_some_and(|object| !object.is_empty()))
    {
        return Err("native provider auth snapshot is not a nonempty JSON object; no adapter process was spawned".into());
    }
    #[cfg(windows)]
    write_windows_snapshot(runtime, &destination, &body, cleanup)?;
    #[cfg(not(windows))]
    crate::utils::write_owner_only_file_atomic(&destination, &body)?;
    Ok(())
}

enum SnapshotSource {
    CodexFile(std::path::PathBuf),
    Opencode {
        db: Option<std::path::PathBuf>,
        legacy: std::path::PathBuf,
    },
}

const NATIVE_AUTH_SNAPSHOT_MAX_BYTES: usize = 1024 * 1024;

/// Refuse OAuth snapshots whose access token could expire mid-run: a refresh
/// inside the sandbox may rotate the refresh token and sign out the host copy.
const OAUTH_EXPIRY_MARGIN_SECS: i64 = 600;

fn opencode_provider_prefix(model: &str) -> Result<&str, String> {
    model
        .split_once('/')
        .map(|(provider, _)| provider)
        .filter(|provider| !provider.is_empty())
        .ok_or_else(|| {
            "native opencode profile model has no provider prefix; no adapter process was spawned"
                .to_string()
        })
}

fn encode_opencode_auth_snapshot(
    provider: &str,
    stored: &serde_json::Map<String, serde_json::Value>,
    lifetime_secs: u64,
    now_secs: i64,
) -> Result<Vec<u8>, String> {
    use serde_json::Value;

    let text = |field: &str| {
        stored
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(|value| Value::String(value.to_string()))
    };
    let malformed = || {
        format!("native opencode {provider} credential is incomplete; re-authenticate on the host before starting; no adapter process was spawned")
    };
    let entry = match stored.get("type").and_then(Value::as_str) {
        Some("key" | "api") => {
            serde_json::json!({"type": "api", "key": text("key").ok_or_else(malformed)?})
        }
        Some("oauth") => {
            let expires_ms = stored
                .get("expires")
                .and_then(Value::as_i64)
                .ok_or_else(malformed)?;
            let required_secs = i64::try_from(lifetime_secs)
                .unwrap_or(i64::MAX)
                .saturating_add(OAUTH_EXPIRY_MARGIN_SECS);
            if expires_ms / 1000 - now_secs < required_secs {
                return Err(format!("native opencode {provider} OAuth access token expires before the run lifetime ends; refresh it by using opencode on the host before starting; no adapter process was spawned"));
            }
            let mut entry = serde_json::json!({
                "type": "oauth",
                "refresh": text("refresh").ok_or_else(malformed)?,
                "access": text("access").ok_or_else(malformed)?,
                "expires": expires_ms,
            });
            if let Some(account) = stored
                .get("accountId")
                .and_then(Value::as_str)
                .or_else(|| {
                    stored
                        .get("metadata")
                        .and_then(|metadata| metadata.get("accountID"))
                        .and_then(Value::as_str)
                })
                .filter(|account| !account.is_empty())
            {
                entry["accountId"] = Value::String(account.to_string());
            }
            entry
        }
        _ => return Err(format!("native opencode {provider} credential type is unsupported; no adapter process was spawned")),
    };
    serde_json::to_vec(&serde_json::json!({ provider: entry }))
        .map_err(|e| format!("encode native opencode auth snapshot: {e}"))
}

/// Filter legacy multi-provider `auth.json` to only the pinned provider's entry
/// while preserving the same completeness and OAuth expiry checks as the DB path.
fn opencode_legacy_auth_snapshot(
    raw: &[u8],
    model: &str,
    lifetime_secs: u64,
    now_secs: i64,
) -> Result<Vec<u8>, String> {
    let provider = opencode_provider_prefix(model)?;
    let providers: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(raw)
        .map_err(|_| {
            "native provider auth snapshot is not a nonempty JSON object; no adapter process was spawned"
                .to_string()
        })?;
    let entry = providers
        .get(provider)
        .ok_or_else(|| {
            format!("native opencode authentication snapshot has no active {provider} credential; run `opencode auth login` on the host before starting; no adapter process was spawned")
        })?
        .as_object()
        .ok_or_else(|| {
            format!("native opencode {provider} credential is not a JSON object; no adapter process was spawned")
        })?;
    encode_opencode_auth_snapshot(provider, entry, lifetime_secs, now_secs)
}

/// Transcode the pinned provider's single active opencode v2 credential into the
/// legacy auth.json shape, which opencode imports into the private runtime store.
/// `None` means the db predates the credential store (auth lives in auth.json).
/// Error text never includes credential material.
fn opencode_db_auth_snapshot(
    db: &Path,
    model: &str,
    lifetime_secs: u64,
    now_secs: i64,
) -> Result<Option<Vec<u8>>, String> {
    use rusqlite::{Connection, OpenFlags};
    use serde_json::{Map, Value};

    let provider = opencode_provider_prefix(model)?;
    let store_error = |_| {
        "native opencode credential store is unreadable or has an unsupported layout; no adapter process was spawned".to_string()
    };
    #[cfg(windows)]
    let _pins = {
        let mut pins = vec![pin_provider_file(db)?];
        for name in ["opencode.db-shm", "opencode.db-wal", "opencode.db-journal"] {
            let path = db.with_file_name(name);
            if path.try_exists().map_err(|e| e.to_string())? {
                pins.push(pin_provider_file(&path)?);
            }
        }
        pins
    };
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(store_error)?;
    let has_credential_store: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'credential')",
            [],
            |row| row.get(0),
        )
        .map_err(store_error)?;
    if !has_credential_store {
        return Ok(None);
    }
    let has_any_credential: bool = connection
        .query_row("SELECT EXISTS (SELECT 1 FROM credential)", [], |row| {
            row.get(0)
        })
        .map_err(store_error)?;
    if !has_any_credential {
        return Ok(None);
    }
    // Oversized values come back NULL so they are never materialized.
    let mut statement = connection
        .prepare(
            "SELECT CASE WHEN length(CAST(value AS BLOB)) <= ?2 THEN value END FROM credential \
             WHERE integration_id = ?1 AND (active = 1 OR active IS NULL) LIMIT 2",
        )
        .map_err(store_error)?;
    let rows = statement
        .query_map(
            rusqlite::params![provider, NATIVE_AUTH_SNAPSHOT_MAX_BYTES as i64],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(store_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(store_error)?;
    let value = match rows.as_slice() {
        [] => return Err(format!("native opencode authentication snapshot has no active {provider} credential; run `opencode auth login` on the host before starting; no adapter process was spawned")),
        [Some(value)] => value,
        [None] => return Err("native provider auth snapshot exceeds 1 MiB".into()),
        _ => return Err(format!("native opencode credential store has several active {provider} credentials; keep exactly one active account before starting; no adapter process was spawned")),
    };
    let stored: Map<String, Value> = serde_json::from_str(value)
        .map_err(|_| format!("native opencode {provider} credential is not a JSON object; no adapter process was spawned"))?;
    encode_opencode_auth_snapshot(provider, &stored, lifetime_secs, now_secs).map(Some)
}

#[cfg(test)]
pub(in crate::dispatch_ops) async fn run_native_acp_dispatch(
    spec: NativeAcpRunSpec,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    timeout: Duration,
) -> Result<DispatchResult, String> {
    run_native_acp_dispatch_with_liveness(
        spec,
        run_dir,
        trajectory_path,
        dispatch_id,
        agent,
        timeout,
        false,
    )
    .await
    .result
}

pub(in crate::dispatch_ops) async fn run_native_acp_dispatch_with_liveness(
    spec: NativeAcpRunSpec,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    timeout: Duration,
    defer_artifacts: bool,
) -> DispatchRunOutcome {
    // The inner runner owns the timeout after it has spawned the adapter, so a
    // timeout cannot drop the future before the parent retains its process
    // group identity for postflight liveness probing.
    run_native_acp_dispatch_inner(
        spec,
        run_dir,
        trajectory_path,
        dispatch_id,
        agent,
        timeout,
        defer_artifacts,
        None,
        None,
        &mut None,
    )
    .await
}

pub(in crate::dispatch_ops) async fn run_managed_native_acp(
    spec: NativeAcpRunSpec,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    timeout: Duration,
    defer_artifacts: bool,
    mut control: crate::managed_run_control::native_session::NativeSessionControl,
) -> (
    DispatchRunOutcome,
    Option<crate::managed_run_control::ManagedCancelCommand>,
    Option<&'static str>,
) {
    let initial = super::supervised::initial_projection(&spec);
    let initialized =
        crate::utils::write_owner_only_file_atomic(&run_dir.join("events.jsonl"), b"").and_then(
            |()| {
                crate::managed_run_control::native_session::update_phase(
                    &control.server,
                    dispatch_id,
                    None,
                    initial,
                )
                .map(|_| ())
            },
        );
    if let Err(error) = initialized {
        return (
            DispatchRunOutcome::failure(
                error,
                crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
            ),
            None,
            Some("spawn_suppressed"),
        );
    }
    let failure_server = control.server.clone();
    let mut receiver = control
        .cancellation
        .take()
        .expect("registered native cancellation receiver");
    let mut cancelled = None;
    let result = run_native_acp_dispatch_inner(
        spec,
        run_dir,
        trajectory_path,
        dispatch_id,
        agent,
        timeout,
        defer_artifacts,
        Some(control),
        Some(&mut receiver),
        &mut cancelled,
    )
    .await;
    #[cfg(unix)]
    if let Err(error) = &result.result {
        if let Some(status) = failure_server
            .managed_run_controls
            .accepted_status_anchor(dispatch_id)
            .and_then(|anchor| anchor.read_json().ok().flatten())
        {
            let mut projection = status["native_session"].clone();
            if projection["phase"] != "failed" && projection["phase"] != "cancelled" {
                projection["phase"] = json!(if cancelled.is_some() {
                    "cancelled"
                } else {
                    "failed"
                });
                projection["failure_class"] = json!(super::supervised::classify_failure(error));
                projection["failure"] = json!(error);
                let _ = crate::managed_run_control::native_session::update_phase(
                    &failure_server,
                    dispatch_id,
                    None,
                    projection,
                );
            }
        }
    }
    let proof = match &result.liveness {
        crate::exec_env_postflight::RunnerLivenessEvidence::ConfirmedReaped { .. } => {
            // The existing cancellation vocabulary names the proven owned
            // group fact. Detailed confinement proof remains in liveness.
            Some("unix_process_group_absent")
        }
        crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned => {
            Some("spawn_suppressed")
        }
        _ => None,
    };
    (result, cancelled, proof)
}

async fn run_native_acp_dispatch_inner(
    spec: NativeAcpRunSpec,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    timeout: Duration,
    defer_artifacts: bool,
    control: Option<crate::managed_run_control::native_session::NativeSessionControl>,
    cancels: Option<
        &mut tokio::sync::mpsc::Receiver<crate::managed_run_control::ManagedCancelCommand>,
    >,
    cancelled: &mut Option<crate::managed_run_control::ManagedCancelCommand>,
) -> DispatchRunOutcome {
    // The single research turn shares its grant with setup and teardown. Leave
    // room for stdin close, TERM/KILL escalation, reaping and postflight.
    const RESEARCH_SHUTDOWN_RESERVE: Duration = Duration::from_secs(10);
    let research_deadline = (spec.metadata["requested_profile"] == "codex_sol_research")
        .then(|| tokio::time::Instant::now() + timeout.saturating_sub(RESEARCH_SHUTDOWN_RESERVE));
    let (cmd, mut auth_cleanup) = match native_command(&spec, run_dir) {
        Ok(command) => command,
        Err(error) => {
            return DispatchRunOutcome::failure(
                error,
                crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
            )
        }
    };
    let server = control.as_ref().map(|control| control.server.clone());
    let mut outcome = run_native_acp_command_inner(
        spec,
        cmd,
        run_dir,
        trajectory_path,
        dispatch_id,
        agent,
        timeout,
        research_deadline,
        defer_artifacts,
        control,
        cancels,
        cancelled,
    )
    .await;
    if let Err(error) = auth_cleanup.cleanup() {
        outcome.credential_cleanup_error = Some(error.clone());
        if cancelled.is_none() {
            outcome.result = Err(error.clone());
        }
        #[cfg(unix)]
        if let Some(server) = server.as_ref() {
            if let Some(mut status) = server
                .managed_run_controls
                .accepted_status_anchor(dispatch_id)
                .and_then(|anchor| anchor.read_json().ok().flatten())
            {
                let mut projection = status["native_session"].take();
                if projection.is_object() {
                    projection["phase"] = json!("failed");
                    projection["failure_class"] = json!("credential_cleanup");
                    projection["failure"] = json!(error);
                    let _ = crate::managed_run_control::native_session::update_phase(
                        server,
                        dispatch_id,
                        None,
                        projection,
                    );
                }
            }
        }
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_native_acp_command_inner(
    spec: NativeAcpRunSpec,
    mut cmd: Command,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    timeout: Duration,
    research_deadline: Option<tokio::time::Instant>,
    defer_artifacts: bool,
    mut control: Option<crate::managed_run_control::native_session::NativeSessionControl>,
    mut cancels: Option<
        &mut tokio::sync::mpsc::Receiver<crate::managed_run_control::ManagedCancelCommand>,
    >,
    cancelled: &mut Option<crate::managed_run_control::ManagedCancelCommand>,
) -> DispatchRunOutcome {
    let escape_contained = spec.managed
        || (defer_artifacts
            && crate::dispatch_ops::subprocess::configure_required_postflight_containment(
                &mut cmd,
            ));
    if let Some(authority) = spec.cwd_authority.as_ref() {
        if let Err(error) = authority.anchor_command_cwd(cmd.as_std_mut()) {
            return DispatchRunOutcome::failure(
                format!("pin native ACP child cwd after containment wrapping: {error}"),
                crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
            );
        }
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.kill_on_drop(false);
    #[cfg(not(unix))]
    cmd.kill_on_drop(true);
    crate::dispatch_ops::subprocess::configure_process_group(&mut cmd);
    #[cfg(unix)]
    if spec.managed {
        // Must run after the descriptor-bound fchdir hook. CLOEXEC preserves
        // Rust's spawn-error pipe until exec and removes ambient writable FDs.
        unsafe {
            cmd.pre_exec(tachi_dispatch::mark_native_inherited_fds_cloexec);
        }
    }

    if let Some(receiver) = cancels.as_mut() {
        match receiver.try_recv() {
            Ok(command) => {
                *cancelled = Some(command);
                return DispatchRunOutcome::failure(
                    "managed_cancelled",
                    crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
                );
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                return DispatchRunOutcome::failure(
                    "native controller lost before spawn",
                    crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
                );
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
        }
    }
    const RESEARCH_TIMEOUT: &str =
        "Native ACP research timed out; remaining budget reserved for shutdown";
    if research_deadline.is_some_and(|end| end <= tokio::time::Instant::now()) {
        return DispatchRunOutcome::failure(
            RESEARCH_TIMEOUT,
            crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
        );
    }
    let mut child = match crate::dispatch_ops::credential_handoff::admit(|| cmd.spawn()) {
        Ok(child) => child,
        Err(error) => {
            return DispatchRunOutcome::failure(
                format!("Failed to spawn native ACP adapter: {error}"),
                crate::exec_env_postflight::RunnerLivenessEvidence::NoWorkerSpawned,
            )
        }
    };
    crate::staffing_ops::presence::worker_event("starting", "acp_process_spawned");
    let child_pid = child.id();
    let _active_worker_pid_guard = if spec.managed {
        child_pid
            .zip(control.as_ref())
            .map(|(pid, ctrl)| ctrl.server.register_managed_worker_pid(pid))
    } else {
        None
    };
    #[cfg(unix)]
    let mut process_group =
        crate::dispatch_ops::subprocess::ManagedProcessGroupGuard::arm(child_pid);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Native ACP adapter stdin was not piped".to_string());
    let stdin = match stdin {
        Ok(stdin) => stdin,
        Err(error) => {
            #[cfg(unix)]
            let (_, liveness) = crate::dispatch_ops::subprocess::terminate_reap_and_prove(
                &mut child,
                &mut process_group,
                escape_contained,
            )
            .await;
            #[cfg(not(unix))]
            let liveness =
                crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child).await;
            return DispatchRunOutcome::failure(error, liveness);
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Native ACP adapter stdout was not piped".to_string());
    let stdout = match stdout {
        Ok(stdout) => stdout,
        Err(error) => {
            #[cfg(unix)]
            let (_, liveness) = crate::dispatch_ops::subprocess::terminate_reap_and_prove(
                &mut child,
                &mut process_group,
                escape_contained,
            )
            .await;
            #[cfg(not(unix))]
            let liveness =
                crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child).await;
            return DispatchRunOutcome::failure(error, liveness);
        }
    };
    let stderr = match child
        .stderr
        .take()
        .ok_or_else(|| "Native ACP adapter stderr was not piped".to_string())
    {
        Ok(stderr) => stderr,
        Err(error) => {
            #[cfg(unix)]
            let (_, liveness) = crate::dispatch_ops::subprocess::terminate_reap_and_prove(
                &mut child,
                &mut process_group,
                escape_contained,
            )
            .await;
            #[cfg(not(unix))]
            let liveness =
                crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child).await;
            return DispatchRunOutcome::failure(error, liveness);
        }
    };
    let (stderr_task, stderr_tail) = spawn_stderr_drain(stderr);

    let mut connection = NativeDriver::new(
        stdin,
        stdout,
        &spec,
        dispatch_id,
        agent,
        run_dir,
        trajectory_path,
        defer_artifacts,
    );
    let outcome = {
        let work_budget = research_deadline.map_or(timeout, |end| {
            end.saturating_duration_since(tokio::time::Instant::now())
        });
        let work = async {
            if research_deadline.is_some() && work_budget.is_zero() {
                return Err(RESEARCH_TIMEOUT.into());
            }
            if let Some(control) = control.as_mut() {
                super::supervised::run_supervised(&mut connection, &spec, control, run_dir).await
            } else {
                connection.run_turn(&spec, None).await
            }
        };
        tokio::select! {
            biased;
            command = async { match cancels.as_mut() {
                Some(receiver) => receiver.recv().await,
                None => std::future::pending().await,
            }} => {
                *cancelled = command;
                Err(if cancelled.is_some() {"managed_cancelled"} else {"native controller lost; no automatic retry"}.to_string())
            },
            result = tokio::time::timeout(work_budget, work) => result.unwrap_or_else(|_| {
                if research_deadline.is_some() {
                    Err(RESEARCH_TIMEOUT.into())
                } else {
                    Err(format!("Native ACP dispatch timed out after {}s", timeout.as_secs()))
                }
            }),
        }
    };
    if let (Err(error), Some(control)) = (&outcome, control.as_ref()) {
        let phase = if cancelled.is_some() {
            "cancelled"
        } else {
            "failed"
        };
        let mut projection = super::supervised::projection(
            &connection,
            &spec,
            connection.turn_number(),
            phase,
            None,
        );
        projection["failure_class"] = json!(if cancelled.is_some() {
            "cancelled"
        } else {
            super::supervised::classify_failure(error)
        });
        projection["failure"] = json!(error);
        let _ = crate::managed_run_control::native_session::update_phase(
            &control.server,
            dispatch_id,
            None,
            projection,
        );
    }
    if cancelled.is_some() {
        let _ = tokio::time::timeout(Duration::from_secs(2), connection.cancel_session()).await;
    }
    let close_result = connection.close_stdin().await;

    #[cfg(unix)]
    let root_exit = crate::dispatch_ops::subprocess::wait_for_owned_root_exit(
        child_pid,
        Duration::from_millis(1500),
    )
    .await;
    #[cfg(unix)]
    let (status, liveness) = crate::dispatch_ops::subprocess::terminate_reap_and_prove(
        &mut child,
        &mut process_group,
        escape_contained,
    )
    .await;
    #[cfg(unix)]
    let (process_exit_code, process_exit_error, runner_terminated_session) =
        match (root_exit, status) {
            (Ok(true), Ok(status)) => (status.code(), None, false),
            (Err(err), _) | (_, Err(err)) => {
                append_trajectory_event(
                    trajectory_path,
                    json!({
                        "event": "acp_native_process_wait_failed",
                        "dispatch_id": dispatch_id,
                        "agent": agent,
                        "error": err.to_string(),
                        "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                    }),
                );
                (
                    None,
                    Some(format!("Native ACP adapter wait failed: {err}")),
                    false,
                )
            }
            (Ok(false), Ok(status))
                if spec.managed
                    && outcome.is_ok()
                    && matches!(
                        liveness,
                        crate::exec_env_postflight::RunnerLivenessEvidence::ConfirmedReaped { .. }
                    ) =>
            {
                use std::os::unix::process::ExitStatusExt;
                match (status.code(), status.signal()) {
                    (Some(0), _) => (Some(0), None, false),
                    (None, Some(sig)) if matches!(sig, libc::SIGTERM | libc::SIGKILL) => {
                        append_trajectory_event(
                            trajectory_path,
                            json!({
                                "event": "acp_native_session_server_reaped_after_finish",
                                "dispatch_id": dispatch_id,
                                "agent": agent,
                                "termination_signal": sig,
                                "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                            }),
                        );
                        (None, None, true)
                    }
                    (Some(code), _) => (
                        Some(code),
                        Some(format!(
                            "Native ACP adapter exited with status Some({code})"
                        )),
                        false,
                    ),
                    (None, sig) => (
                        None,
                        Some(format!(
                            "Native ACP adapter terminated with unexpected signal {sig:?}"
                        )),
                        false,
                    ),
                }
            }
            (Ok(false), Ok(_)) => {
                append_trajectory_event(
                    trajectory_path,
                    json!({
                        "event": "acp_native_process_killed_after_turn",
                        "dispatch_id": dispatch_id,
                        "agent": agent,
                        "reason": "adapter did not exit after stdin close",
                        "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
                    }),
                );
                (
                    None,
                    Some("Native ACP adapter did not exit after stdin close".to_string()),
                    false,
                )
            }
        };
    #[cfg(not(unix))]
    let (process_exit_code, process_exit_error, liveness, runner_terminated_session) = {
        let graceful_exit = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await;
        match graceful_exit {
            Ok(Ok(status)) => (
                status.code(),
                None,
                crate::exec_env_postflight::RunnerLivenessEvidence::indeterminate(
                    "native ACP root child was reaped; descendant containment is unavailable on this platform",
                ),
                false,
            ),
            Ok(Err(err)) => {
                let liveness =
                    crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child)
                        .await;
                (
                    None,
                    Some(format!("Native ACP adapter wait failed: {err}")),
                    liveness,
                    false,
                )
            }
            Err(_) => {
                let liveness =
                    crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child)
                        .await;
                (
                    None,
                    Some("Native ACP adapter did not exit after stdin close".to_string()),
                    liveness,
                    false,
                )
            }
        }
    };
    let (stderr_output, stderr_held_open) =
        collect_stderr(stderr_task, &stderr_tail, STDERR_DRAIN_TIMEOUT).await;
    if stderr_held_open {
        append_trajectory_event(
            trajectory_path,
            json!({
                "event": "acp_native_stderr_held_open",
                "dispatch_id": dispatch_id,
                "agent": agent,
                "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            }),
        );
    }

    if outcome.is_ok() {
        let error = process_exit_error.or_else(|| {
            (!runner_terminated_session && process_exit_code != Some(0))
                .then(|| format!("Native ACP adapter exited with status {process_exit_code:?}"))
        });
        if let Some(error) = error {
            return DispatchRunOutcome::failure(error, liveness);
        }
    }

    if let Err(err) = close_result {
        append_trajectory_event(
            trajectory_path,
            json!({
                "event": "acp_native_stdin_close_failed",
                "dispatch_id": dispatch_id,
                "agent": agent,
                "error": err,
                "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            }),
        );
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            if err == "managed_cancelled" {
                return DispatchRunOutcome::failure(err, liveness);
            }
            let stderr_tail = crate::dispatch_ops::subprocess::tail_chars(&stderr_output, 4000);
            let suffix = if stderr_tail.is_empty() {
                String::new()
            } else {
                format!("; adapter stderr: {stderr_tail}")
            };
            return DispatchRunOutcome::failure(format!("{err}{suffix}"), liveness);
        }
    };

    let result = DispatchResult {
        output: outcome.output.clone(),
        exit_code: process_exit_code,
        observed_model: outcome.observed_model.clone(),
        runner_terminated_session,
    };
    let deferred = NativeAcpDeferredArtifacts {
        spec,
        outcome,
        process_exit_code,
    };
    if defer_artifacts {
        DispatchRunOutcome {
            result: Ok(result),
            liveness,
            deferred_native_acp: Some(deferred),
            credential_cleanup_error: None,
        }
    } else if let Err(error) =
        publish_native_acp_artifacts(deferred, run_dir, trajectory_path, dispatch_id, agent, true)
    {
        DispatchRunOutcome::failure(error, liveness)
    } else {
        DispatchRunOutcome::success(result, liveness)
    }
}

pub(in crate::dispatch_ops) fn publish_native_acp_artifacts(
    deferred: NativeAcpDeferredArtifacts,
    run_dir: &Path,
    trajectory_path: &Path,
    dispatch_id: &str,
    agent: &str,
    publish_worker_mappings: bool,
) -> Result<(), String> {
    let NativeAcpDeferredArtifacts {
        spec,
        outcome,
        process_exit_code,
    } = deferred;
    let stream_path = run_dir.join(ACP_STREAM_FILE);

    // Required-postflight publication makes the raw stream its sole atomic
    // worker-authored artifact. Session continuity metadata is deliberately
    // stripped of prompt/output material and written first, so a later raw
    // stream failure cannot leave carrier output visible.
    if !publish_worker_mappings {
        if let Some(record_path) = spec.session_record_path.as_ref() {
            write_native_acp_session_record(
                &spec,
                record_path,
                spec.session_distill_path.as_ref(),
                &outcome,
                &stream_path,
                dispatch_id,
                false,
            )?;
        }
    }
    persist_raw_stream(&outcome, run_dir)?;
    if publish_worker_mappings {
        if let Some(record_path) = spec.session_record_path.as_ref() {
            write_native_acp_session_record(
                &spec,
                record_path,
                spec.session_distill_path.as_ref(),
                &outcome,
                &stream_path,
                dispatch_id,
                true,
            )?;
        }
    }
    for event in &outcome.staged_events {
        if publish_worker_mappings
            || matches!(event.target, NativeAcpEventTarget::PostflightReceipt)
        {
            let target = match event.target {
                NativeAcpEventTarget::Progress => run_dir.join("progress.jsonl"),
                NativeAcpEventTarget::Trajectory | NativeAcpEventTarget::PostflightReceipt => {
                    trajectory_path.to_path_buf()
                }
            };
            append_trajectory_event(&target, event.payload.clone());
        }
    }
    append_trajectory_event(
        trajectory_path,
        json!({
            "event": "acp_native_turn_finished",
            "dispatch_id": dispatch_id,
            "agent": agent,
            "session_id": outcome.session_id,
            "agent_session_id": outcome.agent_session_id,
            "used_existing_session": outcome.used_existing_session,
            "mapped_events": outcome.mapped_events,
            "raw_stream": stream_path.to_string_lossy(),
            "process_exit_code": process_exit_code,
            "worker_mappings_published": publish_worker_mappings,
            "timestamp": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        }),
    );
    Ok(())
}

fn persist_raw_stream(
    outcome: &NativeAcpPromptOutcome,
    run_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    let stream_path = run_dir.join(ACP_STREAM_FILE);
    let lines = outcome
        .raw_messages
        .iter()
        .map(|message| {
            serde_json::to_string(message)
                .map_err(|err| format!("serialize ACP stream message: {err}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let payload = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    crate::utils::write_owner_only_file_atomic(&stream_path, payload.as_bytes())
        .map_err(|err| format!("write {ACP_STREAM_FILE}: {err}"))?;
    Ok(stream_path)
}

/// The managed run owns exactly one adapter process speaking its profile's dialect.
enum NativeDriver {
    Acp(NativeAcpConnection),
    CodexAppServer(CodexAppServerConnection),
}

impl NativeDriver {
    #[allow(clippy::too_many_arguments)]
    fn new(
        stdin: impl tokio::io::AsyncWrite + Send + Sync + Unpin + 'static,
        stdout: impl tokio::io::AsyncRead + Send + Sync + Unpin + 'static,
        spec: &NativeAcpRunSpec,
        dispatch_id: &str,
        agent: &str,
        run_dir: &Path,
        trajectory_path: &Path,
        defer_artifacts: bool,
    ) -> Self {
        if spec.metadata["profile_contract"]["dialect"] == "codex_app_server" {
            Self::CodexAppServer(CodexAppServerConnection::new(
                Box::new(stdin),
                Box::new(stdout),
                spec,
                dispatch_id,
                agent,
                run_dir,
                trajectory_path,
                defer_artifacts,
            ))
        } else {
            Self::Acp(NativeAcpConnection::new(
                Box::new(stdin),
                Box::new(stdout),
                spec,
                dispatch_id,
                agent,
                run_dir,
                trajectory_path,
                defer_artifacts,
            ))
        }
    }
}

macro_rules! each_driver {
    ($self:expr, $driver:ident => $body:expr) => {
        match $self {
            NativeDriver::Acp($driver) => $body,
            NativeDriver::CodexAppServer($driver) => $body,
        }
    };
}

impl SessionDriver for NativeDriver {
    type IdleMessage = serde_json::Value;

    fn dispatch_id(&self) -> &str {
        each_driver!(self, driver => SessionDriver::dispatch_id(driver))
    }

    fn session_id(&self) -> Option<&str> {
        each_driver!(self, driver => SessionDriver::session_id(driver))
    }

    fn observed(&self) -> serde_json::Value {
        each_driver!(self, driver => SessionDriver::observed(driver))
    }

    fn turn_number(&self) -> u64 {
        each_driver!(self, driver => SessionDriver::turn_number(driver))
    }

    fn set_turn_number(&mut self, turn: u64) {
        each_driver!(self, driver => SessionDriver::set_turn_number(driver, turn))
    }

    fn check_profile(&self, spec: &NativeAcpRunSpec) -> Result<(), String> {
        each_driver!(self, driver => SessionDriver::check_profile(driver, spec))
    }

    fn record_raw(&self, direction: &str, message: &serde_json::Value) -> Result<(), String> {
        each_driver!(self, driver => SessionDriver::record_raw(driver, direction, message))
    }

    async fn run_turn(
        &mut self,
        spec: &NativeAcpRunSpec,
        control: Option<&mut crate::managed_run_control::native_session::NativeSessionControl>,
    ) -> Result<NativeAcpPromptOutcome, String> {
        each_driver!(self, driver => SessionDriver::run_turn(driver, spec, control).await)
    }

    async fn next_idle_message(&mut self) -> Result<serde_json::Value, String> {
        each_driver!(self, driver => SessionDriver::next_idle_message(driver).await)
    }

    async fn handle_idle_message(
        &mut self,
        message: serde_json::Value,
        spec: &NativeAcpRunSpec,
    ) -> Result<(), String> {
        each_driver!(self, driver => SessionDriver::handle_idle_message(driver, message, spec).await)
    }

    async fn cancel_session(&mut self) -> Result<(), String> {
        each_driver!(self, driver => SessionDriver::cancel_session(driver).await)
    }

    async fn close_stdin(&mut self) -> Result<(), String> {
        each_driver!(self, driver => SessionDriver::close_stdin(driver).await)
    }
}

pub(crate) enum RemoteNativeReviewOutcome {
    Completed {
        output: String,
        reaped: bool,
    },
    Canceled {
        reaped: bool,
    },
    Failed {
        error_class: &'static str,
        reaped: bool,
    },
}

#[cfg(windows)]
use crate::remote_a2a::JobChild as RemoteChild;
#[cfg(not(windows))]
use tokio::process::Child as RemoteChild;

/// Runs a single bounded native turn for `remote_a2a` using
/// the canonical `NativeDriver` (`CodexAppServerConnection` / `NativeAcpConnection`),
/// provider credential snapshotting (`snapshot_provider_auth` + `NativeAuthCleanup`),
/// and full process-group reap verification.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_remote_native_review<F, Fut, G, SpawnedFut>(
    profile_name: &str,
    workspace_write: Option<bool>,
    mut cmd: Command,
    worktree: &Path,
    run_root: &Path,
    runtime_dir: &Path,
    dispatch_id: &str,
    prompt: String,
    deadline: impl std::future::Future<Output = ()>,
    wall_deadline: jiff::Timestamp,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    spawn: F,
    on_spawned: G,
) -> RemoteNativeReviewOutcome
where
    F: FnOnce(Command) -> Fut,
    Fut: std::future::Future<Output = Result<RemoteChild, (&'static str, bool)>>,
    G: FnOnce() -> SpawnedFut,
    SpawnedFut: std::future::Future<Output = Result<(), &'static str>>,
{
    let Some(profile) = tachi_dispatch::native_session_profile(profile_name) else {
        return RemoteNativeReviewOutcome::Failed {
            error_class: if workspace_write.is_some() {
                "invalid_workspace_profile"
            } else {
                "invalid_review_profile"
            },
            reaped: true,
        };
    };
    let writable = workspace_write.unwrap_or(false);
    if (workspace_write.is_none() && profile.writable) || (writable && !profile.writable) {
        return RemoteNativeReviewOutcome::Failed {
            error_class: if workspace_write.is_some() {
                "invalid_workspace_profile"
            } else {
                "invalid_review_profile"
            },
            reaped: true,
        };
    }
    let spec = NativeAcpRunSpec {
        managed: true,
        sandbox_cwd: Some(worktree.to_path_buf()),
        sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
        #[cfg(any(unix, windows))]
        approval: None,
        mcp_servers: Vec::new(),
        command: String::new(),
        args: Vec::new(),
        cwd: worktree.to_path_buf(),
        cwd_authority: None,
        prompt,
        mode: super::NativeAcpRunMode::Session,
        permission_label: if writable {
            "server-workspace-write"
        } else {
            "server-read-only"
        }
        .to_owned(),
        session: None,
        session_record_path: None,
        session_distill_path: None,
        metadata: json!({
            "profile_contract": {
                "profile": profile_name,
                "backend": profile.backend,
                "dialect": profile.dialect,
                "model": profile.model,
                "writable": writable,
                "max_turns": 1,
                "lifetime_timeout_secs": profile.lifetime_timeout_secs,
            }
        }),
        env: std::collections::HashMap::new(),
        env_remove: std::collections::HashSet::new(),
    };
    let mut auth_cleanup = NativeAuthCleanup::default();
    if snapshot_provider_auth(&spec, runtime_dir, &mut cmd, &mut auth_cleanup).is_err() {
        let _ = auth_cleanup.cleanup();
        return RemoteNativeReviewOutcome::Failed {
            error_class: "provider_auth_unavailable",
            reaped: true,
        };
    }

    #[cfg(unix)]
    let escape_contained = true;
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.kill_on_drop(false);
    #[cfg(not(unix))]
    cmd.kill_on_drop(true);
    crate::dispatch_ops::subprocess::configure_process_group(&mut cmd);
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(tachi_dispatch::mark_native_inherited_fds_cloexec);
    }

    let mut child = match spawn(cmd).await {
        Ok(child) => child,
        Err((error_class, reaped)) => {
            let _ = auth_cleanup.cleanup();
            return if *cancel_rx.borrow() {
                RemoteNativeReviewOutcome::Canceled { reaped }
            } else {
                RemoteNativeReviewOutcome::Failed {
                    error_class,
                    reaped,
                }
            };
        }
    };
    #[cfg(unix)]
    let mut process_group =
        crate::dispatch_ops::subprocess::ManagedProcessGroupGuard::arm(child.id());

    tokio::pin!(deadline);
    let started = tokio::select! {
        biased;
        () = &mut deadline => Err("execution_timeout"),
        _ = cancel_rx.changed() => Err("execution_interrupted"),
        result = on_spawned() => result,
    };
    #[cfg(not(windows))]
    let io = child
        .stdin
        .take()
        .zip(child.stdout.take())
        .zip(child.stderr.take())
        .map(|(pipes, stderr)| (pipes, spawn_stderr_drain(stderr).0));
    #[cfg(not(windows))]
    let (pipes, stderr_task) = io.unzip();
    #[cfg(windows)]
    let pipes = child.native.take();

    enum TurnOutcome {
        Ok(String),
        Canceled,
        Timeout,
        Failed(&'static str),
    }

    let turn_result = if let Err(error) = started {
        if *cancel_rx.borrow() {
            TurnOutcome::Canceled
        } else {
            TurnOutcome::Failed(error)
        }
    } else if let Some((stdin, stdout)) = pipes {
        let trajectory_path = run_root.join("trajectory.jsonl");
        let mut driver = NativeDriver::new(
            stdin,
            stdout,
            &spec,
            dispatch_id,
            profile.backend,
            run_root,
            &trajectory_path,
            true,
        );

        let turn_result = tokio::select! {
            biased;
            () = &mut deadline => TurnOutcome::Timeout,
            res = driver.run_turn(&spec, None) => match res {
                _ if jiff::Timestamp::now() >= wall_deadline => TurnOutcome::Timeout,
                Ok(outcome) if !outcome.output.trim().is_empty() => TurnOutcome::Ok(outcome.output),
                _ => TurnOutcome::Failed("adapter_turn_failed"),
            },
            changed = cancel_rx.changed() => {
                if changed.is_ok() && *cancel_rx.borrow() {
                    TurnOutcome::Canceled
                } else {
                    TurnOutcome::Failed("adapter_turn_failed")
                }
            }
        };

        #[cfg(not(windows))]
        let _ = driver.close_stdin().await;
        drop(driver);
        turn_result
    } else {
        TurnOutcome::Failed("adapter_io_error")
    };
    #[cfg(unix)]
    let (_, liveness) = crate::dispatch_ops::subprocess::terminate_reap_and_prove(
        &mut child,
        &mut process_group,
        escape_contained,
    )
    .await;
    #[cfg(not(any(unix, windows)))]
    let liveness =
        crate::dispatch_ops::subprocess::terminate_reap_uncontained_child(&mut child).await;
    #[cfg(windows)]
    let reaped = child.reap().await.is_ok();
    #[cfg(not(windows))]
    if let Some(task) = stderr_task {
        task.abort();
    }
    let auth_err = auth_cleanup.cleanup().err();
    #[cfg(not(windows))]
    let reaped = matches!(
        liveness,
        crate::exec_env_postflight::RunnerLivenessEvidence::ConfirmedReaped { .. }
    );

    match turn_result {
        TurnOutcome::Ok(output) if auth_err.is_none() => {
            RemoteNativeReviewOutcome::Completed { output, reaped }
        }
        TurnOutcome::Ok(_) => RemoteNativeReviewOutcome::Failed {
            error_class: "credential_cleanup_failed",
            reaped,
        },
        TurnOutcome::Canceled => RemoteNativeReviewOutcome::Canceled { reaped },
        TurnOutcome::Timeout => RemoteNativeReviewOutcome::Failed {
            error_class: "execution_timeout",
            reaped,
        },
        TurnOutcome::Failed(error_class) => RemoteNativeReviewOutcome::Failed {
            error_class,
            reaped,
        },
    }
}

#[cfg(test)]
mod auth_snapshot_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn store(rows: &[(&str, Option<i64>, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE credential (id text PRIMARY KEY, \
                 integration_id text, label text NOT NULL, value text NOT NULL, connector_id text, \
                 method_id text, active integer, time_created integer NOT NULL, \
                 time_updated integer NOT NULL);",
            )
            .unwrap();
        for (index, (provider, active, value)) in rows.iter().enumerate() {
            connection
                .execute(
                    "INSERT INTO credential VALUES (?1, ?2, 'label', ?3, NULL, NULL, ?4, 0, 0)",
                    rusqlite::params![index.to_string(), provider, value, active],
                )
                .unwrap();
        }
        (dir, db)
    }

    fn snapshot(db: &Path, model: &str) -> Result<serde_json::Value, String> {
        opencode_db_auth_snapshot(db, model, 1200, NOW)
            .map(|body| serde_json::from_slice(&body.expect("credential store")).unwrap())
    }

    #[test]
    fn exports_only_the_pinned_provider_in_legacy_shape() {
        let oauth = format!(
            r#"{{"type":"oauth","methodID":"chatgpt-headless","refresh":"r","access":"a","expires":{},"metadata":{{"accountID":"acct"}}}}"#,
            (NOW + 86_400) * 1000
        );
        let (_dir, db) = store(&[
            ("openai", Some(1), &oauth),
            ("deepseek", Some(1), r#"{"type":"key","key":"k"}"#),
            ("google", Some(0), r#"{"type":"key","key":"old"}"#),
            ("google", Some(1), r#"{"type":"key","key":"new"}"#),
        ]);
        assert_eq!(
            snapshot(&db, "openai/gpt-6.1-sol").unwrap(),
            serde_json::json!({"openai": {
                "type": "oauth", "refresh": "r", "access": "a",
                "expires": (NOW + 86_400) * 1000, "accountId": "acct"
            }})
        );
        assert_eq!(
            snapshot(&db, "google/gemini").unwrap(),
            serde_json::json!({"google": {"type": "api", "key": "new"}})
        );
    }

    #[test]
    fn refuses_ambiguous_missing_or_expiring_credentials_without_leaking_material() {
        let expiring = format!(
            r#"{{"type":"oauth","refresh":"secret-r","access":"secret-a","expires":{}}}"#,
            (NOW + 1500) * 1000
        );
        let (_dir, db) = store(&[
            ("openai", Some(1), &expiring),
            ("deepseek", Some(1), r#"{"type":"key","key":"secret-1"}"#),
            ("deepseek", None, r#"{"type":"key","key":"secret-2"}"#),
        ]);
        for (model, expected) in [
            ("openai/gpt-6.1-sol", "expires before the run lifetime ends"),
            ("deepseek/v4", "several active deepseek credentials"),
            ("xai/grok", "no active xai credential"),
            ("gpt-6.1-sol", "no provider prefix"),
        ] {
            let error = snapshot(&db, model).unwrap_err();
            assert!(error.contains(expected), "{model}: {error}");
            assert!(!error.contains("secret"), "{model}: {error}");
        }
    }

    #[test]
    fn pre_credential_store_db_defers_to_auth_json_and_oversized_rows_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("opencode.db");
        rusqlite::Connection::open(&sessions)
            .unwrap()
            .execute_batch("CREATE TABLE session (id text PRIMARY KEY);")
            .unwrap();
        assert_eq!(
            opencode_db_auth_snapshot(&sessions, "openai/gpt-6.1-sol", 1200, NOW),
            Ok(None)
        );

        let huge = format!(
            r#"{{"type":"key","key":"{}"}}"#,
            "k".repeat(NATIVE_AUTH_SNAPSHOT_MAX_BYTES)
        );
        let (_dir, db) = store(&[("openai", Some(1), &huge)]);
        let error = snapshot(&db, "openai/gpt-6.1-sol").unwrap_err();
        assert!(error.contains("exceeds 1 MiB"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_cleanup_refuses_reparse_points_and_removes_refreshed_auth() {
        use std::fs;
        use std::os::windows::fs::symlink_file;
        let temp = tempfile::tempdir().unwrap();
        let auth = temp.path().join("data/opencode/auth.json");
        let store = auth.parent().unwrap();
        let host = temp.path().join("keep");
        fs::write(&host, b"host").unwrap();
        let mut cleanup = NativeAuthCleanup::default();
        write_windows_snapshot(temp.path(), &auth, b"snapshot", &mut cleanup).unwrap();
        assert!(fs::rename(store, temp.path().join("moved")).is_err());
        fs::remove_file(&auth).unwrap();
        symlink_file(&host, &auth).unwrap();
        fs::write(store.join("opencode.db"), b"imported").unwrap();
        assert!(cleanup.cleanup().is_err());
        assert_eq!(fs::read(&host).unwrap(), b"host");
        assert!(!store.join("opencode.db").exists());
        fs::remove_file(&auth).unwrap();
        fs::write(&auth, b"refresh").unwrap();
        cleanup.cleanup().unwrap();
        assert!(!auth.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_removes_the_imported_credential_store() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "auth.json",
            "opencode.db",
            "opencode.db-wal",
            "opencode.db-shm",
            "log",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let mut cleanup = NativeAuthCleanup {
            parents: vec![std::fs::File::open(dir.path()).unwrap()],
            ephemeral_dirs: Vec::new(),
        };
        cleanup.cleanup().unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["log"]);
    }

    #[test]
    fn legacy_auth_json_exports_only_pinned_provider_and_enforces_oauth_lifetime() {
        let valid_oauth = serde_json::json!({
            "type": "oauth",
            "refresh": "secret-r",
            "access": "secret-a",
            "expires": (NOW + 86_400) * 1000,
            "accountId": "acct-1"
        });
        let expiring_oauth = serde_json::json!({
            "type": "oauth",
            "refresh": "secret-exp-r",
            "access": "secret-exp-a",
            "expires": (NOW + 1500) * 1000
        });
        let raw = serde_json::to_vec(&serde_json::json!({
            "openai": valid_oauth,
            "deepseek": {"type": "api", "key": "secret-ds"},
            "google": {"type": "key", "key": "secret-google"},
            "anthropic": expiring_oauth,
            "xai": {"type": "api"}
        }))
        .unwrap();

        let ds: serde_json::Value = serde_json::from_slice(
            &opencode_legacy_auth_snapshot(&raw, "deepseek/deepseek-flash", 1200, NOW).unwrap(),
        )
        .unwrap();
        assert_eq!(
            ds,
            serde_json::json!({"deepseek": {"type": "api", "key": "secret-ds"}})
        );

        let oa: serde_json::Value = serde_json::from_slice(
            &opencode_legacy_auth_snapshot(&raw, "openai/gpt-6.1-sol", 1200, NOW).unwrap(),
        )
        .unwrap();
        assert_eq!(oa, serde_json::json!({"openai": valid_oauth}));

        for (model, expected) in [
            ("anthropic/sonnet", "expires before the run lifetime ends"),
            ("kimi/k3", "no active kimi credential"),
            ("xai/grok", "credential is incomplete"),
            ("deepseek-flash", "no provider prefix"),
        ] {
            let error = opencode_legacy_auth_snapshot(&raw, model, 1200, NOW).unwrap_err();
            assert!(error.contains(expected), "{model}: {error}");
            assert!(!error.contains("secret"), "{model}: {error}");
        }
    }

    #[test]
    fn snapshot_provider_auth_filters_legacy_opencode_file_when_db_lacks_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let xdg = dir.path().join("xdg");
        let store = xdg.join("opencode");
        std::fs::create_dir_all(&store).unwrap();
        rusqlite::Connection::open(store.join("opencode.db"))
            .unwrap()
            .execute_batch("CREATE TABLE session (id text PRIMARY KEY);")
            .unwrap();
        std::fs::write(
            store.join("auth.json"),
            serde_json::to_vec(&serde_json::json!({
                "openai": {"type": "api", "key": "secret-openai"},
                "deepseek": {"type": "api", "key": "k-ds"}
            }))
            .unwrap(),
        )
        .unwrap();

        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let spec = super::super::NativeAcpRunSpec {
            managed: true,
            sandbox_cwd: None,
            sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "opencode".to_string(),
            args: vec!["acp".to_string()],
            cwd: dir.path().to_path_buf(),
            cwd_authority: None,
            prompt: String::new(),
            mode: super::super::NativeAcpRunMode::Session,
            permission_label: "server-read-only".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: serde_json::json!({
                "profile_contract": {
                    "backend": "opencode",
                    "model": "deepseek/deepseek-v4-pro",
                    "lifetime_timeout_secs": 1200
                }
            }),
            env: std::collections::HashMap::from([(
                "XDG_DATA_HOME".to_string(),
                xdg.to_string_lossy().into_owned(),
            )]),
            env_remove: std::collections::HashSet::new(),
        };
        let mut command = Command::new("opencode");
        let mut cleanup = NativeAuthCleanup::default();
        snapshot_provider_auth(&spec, &runtime, &mut command, &mut cleanup).unwrap();

        let exported: serde_json::Value = serde_json::from_slice(
            &std::fs::read(runtime.join("data/opencode/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            exported,
            serde_json::json!({"deepseek": {"type": "api", "key": "k-ds"}})
        );
    }

    #[test]
    fn empty_credential_table_falls_back_to_auth_json_while_non_empty_table_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let xdg = dir.path().join("xdg");
        let store_dir = xdg.join("opencode");
        std::fs::create_dir_all(&store_dir).unwrap();
        let db = store_dir.join("opencode.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE credential (id text PRIMARY KEY, \
                 integration_id text, label text NOT NULL, value text NOT NULL, connector_id text, \
                 method_id text, active integer, time_created integer NOT NULL, \
                 time_updated integer NOT NULL);",
            )
            .unwrap();
        std::fs::write(
            store_dir.join("auth.json"),
            serde_json::to_vec(&serde_json::json!({
                "openai": {"type": "api", "key": "secret-openai"},
                "deepseek": {"type": "api", "key": "k-ds"}
            }))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            opencode_db_auth_snapshot(&db, "deepseek/deepseek-v4-pro", 1200, NOW),
            Ok(None)
        );

        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let spec = super::super::NativeAcpRunSpec {
            managed: true,
            sandbox_cwd: None,
            sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "opencode".to_string(),
            args: vec!["acp".to_string()],
            cwd: dir.path().to_path_buf(),
            cwd_authority: None,
            prompt: String::new(),
            mode: super::super::NativeAcpRunMode::Session,
            permission_label: "server-read-only".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: serde_json::json!({
                "profile_contract": {
                    "backend": "opencode",
                    "model": "deepseek/deepseek-v4-pro",
                    "lifetime_timeout_secs": 1200
                }
            }),
            env: std::collections::HashMap::from([(
                "XDG_DATA_HOME".to_string(),
                xdg.to_string_lossy().into_owned(),
            )]),
            env_remove: std::collections::HashSet::new(),
        };
        let mut command = Command::new("opencode");
        let mut cleanup = NativeAuthCleanup::default();
        snapshot_provider_auth(&spec, &runtime, &mut command, &mut cleanup).unwrap();
        let exported: serde_json::Value = serde_json::from_slice(
            &std::fs::read(runtime.join("data/opencode/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            exported,
            serde_json::json!({"deepseek": {"type": "api", "key": "k-ds"}})
        );

        // Once the DB holds at least one credential row, missing providers
        // must fail closed rather than falling back to legacy auth.json.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO credential VALUES ('1', 'openai', 'label', '{\"type\":\"key\",\"key\":\"k\"}', NULL, NULL, 1, 0, 0)",
                [],
            )
            .unwrap();
        let err =
            opencode_db_auth_snapshot(&db, "deepseek/deepseek-v4-pro", 1200, NOW).unwrap_err();
        assert!(err.contains("no active deepseek credential"), "{err}");
    }

    #[test]
    fn snapshot_provider_auth_copies_grok_auth_into_private_home_and_strips_grok_home_env() {
        let dir = tempfile::tempdir().unwrap();
        let grok_home = dir.path().join("host-grok");
        std::fs::create_dir_all(&grok_home).unwrap();
        std::fs::write(
            grok_home.join("auth.json"),
            serde_json::to_vec(&serde_json::json!({
                "https://auth.x.ai::acct": {"key": "tok-grok", "auth_mode": "oidc"}
            }))
            .unwrap(),
        )
        .unwrap();

        let runtime = dir.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let spec = super::super::NativeAcpRunSpec {
            managed: true,
            sandbox_cwd: None,
            sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
            #[cfg(any(unix, windows))]
            approval: None,
            mcp_servers: Vec::new(),
            command: "grok".to_string(),
            args: vec![
                "agent".to_string(),
                "--no-leader".to_string(),
                "stdio".to_string(),
            ],
            cwd: dir.path().to_path_buf(),
            cwd_authority: None,
            prompt: String::new(),
            mode: super::super::NativeAcpRunMode::Session,
            permission_label: "server-read-only".to_string(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: serde_json::json!({
                "profile_contract": {
                    "backend": "grok",
                    "dialect": "acp",
                    "model": "grok-4.7",
                    "lifetime_timeout_secs": 1200
                }
            }),
            env: std::collections::HashMap::from([(
                "GROK_HOME".to_string(),
                grok_home.to_string_lossy().into_owned(),
            )]),
            env_remove: std::collections::HashSet::new(),
        };
        let mut command = Command::new("grok");
        command.env("GROK_HOME", &grok_home);
        let mut cleanup = NativeAuthCleanup::default();
        snapshot_provider_auth(&spec, &runtime, &mut command, &mut cleanup).unwrap();

        let snap_path = runtime.join("home/.grok/auth.json");
        assert!(snap_path.is_file());
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(k, v)| k == "GROK_HOME" && v.is_none()),
            "host/fixture GROK_HOME must be scrubbed from child env"
        );
        cleanup.cleanup().unwrap();
        assert!(!snap_path.exists());

        #[cfg(unix)]
        {
            let mut cleanup = NativeAuthCleanup::default();
            let sock_dir = allocate_grok_socket_dir(&mut cleanup).unwrap();
            assert!(sock_dir.is_dir());
            assert!(sock_dir.join("h.sock").as_os_str().len() < 100);
            cleanup.cleanup().unwrap();
            assert!(!sock_dir.exists());
        }
    }
}

#[cfg(test)]
mod inherited_env_tests {
    use super::*;

    // An unmanaged adapter runs with this process's environment, but the daemon
    // marker describes the daemon: an adapter that inherited it would stop
    // forwarding its own writes to the daemon.
    #[test]
    fn unmanaged_native_adapter_does_not_inherit_the_daemon_marker() {
        let spec = NativeAcpRunSpec {
            managed: false,
            sandbox_cwd: None,
            sandbox_options: tachi_dispatch::NativeSandboxOptions::default(),
            approval: None,
            mcp_servers: Vec::new(),
            command: "/bin/sh".into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            cwd_authority: None,
            prompt: String::new(),
            mode: super::super::NativeAcpRunMode::OneShot,
            permission_label: "approve-reads".into(),
            session: None,
            session_record_path: None,
            session_distill_path: None,
            metadata: serde_json::json!({}),
            env: std::collections::HashMap::new(),
            env_remove: std::collections::HashSet::new(),
        };
        let (command, _cleanup) =
            native_command(&spec, &std::env::temp_dir()).expect("unmanaged command");
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(name, value)| name == "TACHI_DAEMON" && value.is_none()),
            "the daemon marker must be explicitly withheld"
        );
    }
}

#[cfg(all(test, unix))]
mod stderr_tests {
    use super::*;

    async fn child_stderr(script: &str) -> (tokio::process::Child, ChildStderr) {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn stderr fixture");
        let stderr = child.stderr.take().expect("piped stderr");
        (child, stderr)
    }

    #[test]
    fn stderr_tail_keeps_the_last_bytes_on_a_character_boundary() {
        let mut stream = Vec::new();
        for line in 0..5000 {
            stream.extend_from_slice(format!("line-{line}-é\n").as_bytes());
        }
        let mut tail = Vec::new();
        for chunk in stream.chunks(8192) {
            append_stderr_tail(&mut tail, chunk);
        }
        assert_eq!(tail.len(), STDERR_TAIL_BYTES);
        let kept = std::str::from_utf8(&tail).expect("cut on a character boundary");
        assert!(stream.ends_with(kept.as_bytes()), "the exact tail is kept");
        assert!(kept.ends_with("line-4999-é\n"), "{kept}");
    }

    // Reading as text stops at the first invalid byte and leaves the pipe
    // undrained; the adapter then blocks and the useful lines never arrive.
    #[tokio::test]
    async fn stderr_is_drained_to_eof_whatever_its_encoding() {
        let (mut child, stderr) = child_stderr(
            r#"head -c 200000 /dev/zero | tr '\0' x >&2; printf '\377\376 not utf-8\n' >&2; printf 'useful-after-garbage\n' >&2"#,
        )
        .await;
        let (task, tail) = spawn_stderr_drain(stderr);
        child.wait().await.expect("fixture exits");
        let (output, held_open) = collect_stderr(task, &tail, STDERR_DRAIN_TIMEOUT).await;

        assert!(!held_open);
        // Lossy decoding widens invalid bytes, so the bound is on what is kept, in bytes.
        assert_eq!(
            tail.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            STDERR_TAIL_BYTES,
            "only the tail is kept"
        );
        assert!(output.chars().count() <= STDERR_TAIL_BYTES);
        assert!(
            output.starts_with("xxxx"),
            "the flood before the marker is what got trimmed: {output:?}"
        );
        assert!(
            // Each invalid byte decodes to one replacement character.
            output.ends_with("\u{fffd}\u{fffd} not utf-8\nuseful-after-garbage\n"),
            "the stream is drained to EOF: {output:?}"
        );
    }

    // A pipe still held open once the adapter exited must not stall the
    // dispatch: the auth snapshot is removed only after this step returns.
    #[tokio::test]
    async fn a_pipe_held_open_past_the_adapter_does_not_stall_the_dispatch() {
        let (_child, stderr) = child_stderr(r#"printf 'last words\n' >&2; sleep 30"#).await;
        let (task, tail) = spawn_stderr_drain(stderr);
        let started = std::time::Instant::now();
        let (output, held_open) = collect_stderr(task, &tail, Duration::from_millis(200)).await;

        assert!(held_open, "sleep still holds the write end");
        assert_eq!(output, "last words\n");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the drain must return at its limit"
        );
    }
}
