//! Server-owned filesystem write confinement for native ACP children; on
//! macOS the host services a confined child may reach as well. This is not
//! network isolation or a claim that all host files are unreadable.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub struct NativeSandboxCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// Final pre-exec hook, after fchdir and process-group setup. CLOEXEC preserves
/// Rust's spawn-error pipe until exec; closing descriptors here would hide an
/// exec failure. The child paths use fixed stack buffers, descriptor syscalls,
/// and allocation-free OS errors; neither lowered limits nor parent snapshots
/// are used as a bound on inherited descriptors.
#[cfg(unix)]
pub fn mark_native_inherited_fds_cloexec() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return Err(error);
        }
        mark_linux_fds_cloexec()
    }
    #[cfg(target_os = "macos")]
    {
        mark_macos_fds_cloexec()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mark_fd_cloexec(fd: libc::c_int) -> std::io::Result<()> {
    if fd < 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EIO));
    }
    if fd < 3 {
        return Ok(());
    }
    let flags = loop {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags != -1 {
            break flags;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    };
    loop {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != -1 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

#[cfg(target_os = "macos")]
fn mark_macos_fds_cloexec() -> std::io::Result<()> {
    // libproc's proc_pidinfo is a thin __proc_info wrapper in Apple XNU.
    // PROC_PIDLISTFDS silently truncates, so a full buffer is never success.
    // This is a count bound, not a bound on the numeric value of a descriptor.
    let mut entries = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; 4096];
    let capacity = std::mem::size_of_val(&entries);
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            entries.as_mut_ptr().cast(),
            capacity as libc::c_int,
        )
    };
    if bytes <= 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(std::io::Error::from_raw_os_error(if errno == 0 {
            libc::EIO
        } else {
            errno
        }));
    }
    let count = complete_fd_list_len(
        bytes as usize,
        capacity,
        std::mem::size_of::<libc::proc_fdinfo>(),
    )?;
    for entry in &entries[..count] {
        mark_fd_cloexec(entry.proc_fd)?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn complete_fd_list_len(
    bytes: usize,
    capacity: usize,
    entry_size: usize,
) -> std::io::Result<usize> {
    if bytes >= capacity {
        return Err(std::io::Error::from_raw_os_error(libc::EOVERFLOW));
    }
    if bytes == 0 || !bytes.is_multiple_of(entry_size) {
        return Err(std::io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(bytes / entry_size)
}

#[cfg(target_os = "linux")]
fn mark_linux_fds_cloexec() -> std::io::Result<()> {
    let directory = unsafe {
        libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if directory == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let result = (|| {
        let mut filesystem = std::mem::MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::fstatfs(directory, filesystem.as_mut_ptr()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { filesystem.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        // u64 storage keeps the kernel dirent buffer aligned without allocation.
        let mut storage = [0_u64; 512];
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(
                storage.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(&storage),
            )
        };
        let mut last_offset = 0;
        loop {
            let bytes = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    directory,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                )
            };
            if bytes == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(error);
            }
            if bytes == 0 {
                return Ok(());
            }
            if bytes < 0 || bytes as usize > buffer.len() {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            visit_linux_fd_entries(&buffer[..bytes as usize], &mut last_offset, mark_fd_cloexec)?;
        }
    })();
    // Only this private enumeration descriptor is closed. In particular, the
    // Rust spawn-error pipe stays usable if enumeration or exec fails.
    let close_result = unsafe { libc::close(directory) };
    match result {
        Err(error) => Err(error),
        Ok(()) if close_result == -1 => Err(std::io::Error::last_os_error()),
        Ok(()) => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn visit_linux_fd_entries(
    buffer: &[u8],
    last_offset: &mut i64,
    mut visit: impl FnMut(libc::c_int) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let invalid = || std::io::Error::from_raw_os_error(libc::EIO);
    let mut cursor = 0;
    while cursor < buffer.len() {
        let remaining = &buffer[cursor..];
        // linux_dirent64 has a 19-byte header followed by a NUL-terminated name.
        if remaining.len() < 20 {
            return Err(invalid());
        }
        let record_len = u16::from_ne_bytes([remaining[16], remaining[17]]) as usize;
        if record_len < 20 || record_len > remaining.len() || !record_len.is_multiple_of(8) {
            return Err(invalid());
        }
        let offset = i64::from_ne_bytes(remaining[8..16].try_into().map_err(|_| invalid())?);
        // procfs enumerates FD numbers in increasing order. Replayed offsets
        // would otherwise make an interrupted or malformed stream look complete.
        if offset <= *last_offset {
            return Err(invalid());
        }
        *last_offset = offset;
        let name_field = &remaining[19..record_len];
        let terminator = name_field
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(invalid)?;
        let name = &name_field[..terminator];
        if name != b"." && name != b".." {
            if name.is_empty() {
                return Err(invalid());
            }
            let mut fd: libc::c_int = 0;
            for byte in name {
                if !byte.is_ascii_digit() {
                    return Err(invalid());
                }
                fd = fd
                    .checked_mul(10)
                    .and_then(|fd| fd.checked_add((byte - b'0') as libc::c_int))
                    .ok_or_else(invalid)?;
            }
            visit(fd)?;
        }
        cursor += record_len;
    }
    Ok(())
}

pub fn native_sandbox_provider() -> Option<&'static str> {
    match std::env::consts::OS {
        "linux" => Some("bubblewrap"),
        "macos" => Some("sandbox-exec"),
        _ => None,
    }
}

/// Extra host-isolation constraints supplied by the caller when wrapping a
/// managed native Staff worker process.
#[derive(Debug, Clone, Default)]
pub struct NativeSandboxOptions {
    /// Additional host directories or files to deny reading and writing
    /// (for example the server's `TACHI_HOME` containing `daemon-*.pid` and
    /// SQLite stores).
    pub extra_protected_paths: Vec<PathBuf>,
    /// Additional run-owned private directories (such as a short `/private/tmp`
    /// Unix socket directory below `SUN_LEN`) granted read/write and local
    /// Unix-socket connect inside the sandbox.
    pub extra_writable_paths: Vec<PathBuf>,
    /// Loopback TCP ports the confined worker must not connect to (for example
    /// the daemon's main owner/leader HTTP port on macOS).
    pub denied_loopback_ports: Vec<u16>,
    /// Allow `com.apple.SecurityServer` Mach lookups on macOS. Disabled by
    /// default because managed native profiles receive snapshotted file
    /// credentials and TLS trust evaluation uses `com.apple.trustd.agent`,
    /// whereas `SecurityServer` exposes the host user's Keychain items.
    pub allow_macos_security_server: bool,
}

/// Probe the actual isolation primitive, not just executable discovery. A
/// failed host stays unavailable for this daemon lifetime; there is no bypass.
pub fn native_sandbox_available() -> bool {
    probe_native_sandbox_cached().is_ok()
}

/// Bounded, sanitized diagnostic explaining why [`native_sandbox_available`]
/// returned `false` on this host, if preflight failed.
pub fn native_sandbox_probe_error() -> Option<&'static str> {
    probe_native_sandbox_cached()
        .as_ref()
        .err()
        .map(String::as_str)
}

fn probe_native_sandbox_cached() -> &'static Result<(), String> {
    static RESULT: OnceLock<Result<(), String>> = OnceLock::new();
    RESULT.get_or_init(probe_native_sandbox)
}

fn sanitize_probe_stderr(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let collapsed: String = text
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() || ch == ' ' {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let trimmed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_LEN: usize = 200;
    if trimmed.len() <= MAX_LEN {
        trimmed
    } else {
        format!("{}...", &trimmed[..MAX_LEN])
    }
}

fn probe_native_sandbox() -> Result<(), String> {
    let mut command = match std::env::consts::OS {
        "linux" => {
            let mut command = Command::new("/usr/bin/bwrap");
            command.args(linux_base_args());
            command.args(["--", "/bin/true"]);
            command
        }
        "macos" => {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            let policy = format!(
                "(version 1)(allow default)(deny file-write*)(deny process-info-setcontrol){MACOS_DEVICE_SINKS}{MACOS_IPC_BROKERS}{MACOS_UNIX_SOCKET_DENY}"
            );
            command.args(["-p", &policy, "/usr/bin/true"]);
            command
        }
        other => {
            return Err(format!(
                "unsupported OS '{other}' for native sandbox confinement"
            ));
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(mark_native_inherited_fds_cloexec);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn preflight failed ({})", error.kind()))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut stderr_buf = Vec::new();
                if let Some(mut stderr) = child.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.by_ref().take(512).read_to_end(&mut stderr_buf);
                }
                let detail = sanitize_probe_stderr(&stderr_buf);
                return Err(if detail.is_empty() {
                    format!("preflight exited with status {:?}", status.code())
                } else {
                    format!("preflight exited with status {:?}: {detail}", status.code())
                });
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("preflight wait failed ({})", error.kind()));
            }
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("preflight timed out after 3s".into())
}

fn linux_base_args() -> &'static [&'static str] {
    &[
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
    ]
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(format!(
            "native sandbox {label} must be an existing absolute directory"
        ));
    }
    let actual = std::fs::canonicalize(path)
        .map_err(|error| format!("native sandbox resolve {label}: {error}"))?;
    if actual != path {
        return Err(format!(
            "native sandbox {label} must use its canonical physical path"
        ));
    }
    Ok(actual)
}

fn private_directory(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let path = parent.join(name);
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("create native sandbox {name}: {error}")),
    }
    canonical_directory(&path, name)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("protect native sandbox {name}: {error}"))?;
    }
    Ok(path)
}

#[cfg(unix)]
fn reject_shared_inodes(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0_usize;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)
            .map_err(|error| format!("inspect native writable workspace: {error}"))?
        {
            count += 1;
            if count > 500_000 {
                return Err(
                    "native writable workspace exceeds bounded hard-link inspection".into(),
                );
            }
            let entry = entry.map_err(|error| error.to_string())?;
            let metadata =
                std::fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() && metadata.nlink() > 1 {
                return Err("native writable workspace contains a shared hard-linked file; use an isolated managed worktree".into());
            }
        }
    }
    Ok(())
}

/// Sensitive subpaths under a Grok home directory (`~/.grok` or `GROK_HOME`).
/// Kept narrow rather than masking the entire `.grok` root because Grok's
/// standard installer places `~/.grok/bin/grok` as a symlink to
/// `~/.grok/downloads/agent-host-*`.
const PROTECTED_GROK_SUBPATHS: &[&str] = &[
    "auth.json",
    "auth.json.lock",
    "auth.json.commit.lock",
    "sessions",
    "memory-v2",
];

/// Host credential and Tachi state subpaths relative to the user's `HOME`
/// that a confined native Staff worker must never read or write.
const PROTECTED_HOME_RELATIVE_PATHS: &[&str] = &[
    ".tachi",
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".config/gh",
    ".codex",
    ".claude",
    ".grok/auth.json",
    ".grok/auth.json.lock",
    ".grok/auth.json.commit.lock",
    ".grok/sessions",
    ".grok/memory-v2",
    ".local/share/opencode",
    ".npmrc",
    ".netrc",
    ".git-credentials",
    "Library/Keychains",
];

/// Resolve a candidate host path to its canonical physical path even when the
/// leaf does not exist yet (needed on macOS where `/var` resolves to
/// `/private/var` and Seatbelt matches canonical physical paths).
fn resolve_canonical_target(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut missing_tail = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(canonical_ancestor) = std::fs::canonicalize(cursor) {
            let mut resolved = canonical_ancestor;
            for component in missing_tail.into_iter().rev() {
                resolved.push(component);
            }
            return Some(resolved);
        }
        let name = cursor.file_name()?;
        missing_tail.push(name.to_os_string());
        cursor = cursor.parent()?;
    }
}

fn collect_protected_host_paths(
    cwd: &Path,
    runtime: &Path,
    options: &NativeSandboxOptions,
) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = options.extra_protected_paths.clone();
    if let Some(host_home) = std::env::var_os("HOME").map(PathBuf::from) {
        if host_home.is_absolute() {
            for relative in PROTECTED_HOME_RELATIVE_PATHS {
                candidates.push(host_home.join(relative));
            }
        }
    }
    for key in ["TACHI_HOME", "SIGIL_HOME", "TACHI_APP_HOME", "CODEX_HOME"] {
        if let Some(value) = std::env::var_os(key).map(PathBuf::from) {
            if value.is_absolute() {
                candidates.push(value);
            }
        }
    }
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        if xdg_data.is_absolute() {
            candidates.push(xdg_data.join("opencode"));
        }
    }
    if let Some(grok_home) = std::env::var_os("GROK_HOME").map(PathBuf::from) {
        if grok_home.is_absolute() {
            for relative in PROTECTED_GROK_SUBPATHS {
                candidates.push(grok_home.join(relative));
            }
        }
    }

    let mut resolved = Vec::new();
    for candidate in candidates {
        let Some(canonical) = resolve_canonical_target(&candidate) else {
            continue;
        };
        // Never deny the granted runtime or workspace itself, nor anything
        // strictly nested inside them. (Ancestors of runtime/cwd such as
        // `~/.tachi` ARE kept in `resolved`; platform policies re-allow
        // `runtime` and `cwd` after masking the enclosing directory.)
        if canonical == runtime
            || canonical == cwd
            || canonical.starts_with(runtime)
            || canonical.starts_with(cwd)
        {
            continue;
        }
        if !resolved.contains(&canonical) {
            resolved.push(canonical);
        }
    }
    resolved.sort();
    resolved
}

/// Canonicalize and deduplicate Linux `bwrap` mask targets so symlinked
/// parent directories (such as `/var/run -> /run`) resolve to their physical
/// path once and never ask `bwrap` to create a mountpoint through a symlink.
/// Also skips missing/inaccessible targets and anything resolving inside
/// `cwd` or `runtime`.
#[cfg(any(target_os = "linux", test))]
fn canonicalize_linux_mask_paths(
    candidates: impl IntoIterator<Item = PathBuf>,
    cwd: &Path,
    runtime: &Path,
) -> Vec<PathBuf> {
    let mut canonical_masks = std::collections::BTreeSet::new();
    for candidate in candidates {
        let Ok(canonical) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if canonical == runtime
            || canonical == cwd
            || canonical.starts_with(runtime)
            || canonical.starts_with(cwd)
        {
            continue;
        }
        canonical_masks.insert(canonical);
    }
    canonical_masks.into_iter().collect()
}

#[cfg(target_os = "linux")]
fn collect_linux_socket_broker_masks(cwd: &Path, runtime: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/run/user"),
        PathBuf::from("/run/docker.sock"),
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/podman/podman.sock"),
        PathBuf::from("/var/run/podman/podman.sock"),
    ];
    if let Some(ssh_sock) = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from) {
        if ssh_sock.is_absolute() {
            candidates.push(ssh_sock);
        }
    }
    if let Ok(entries) = std::fs::read_dir("/tmp") {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("tmux-") {
                    candidates.push(entry.path());
                }
            }
        }
    }
    let mut out = Vec::new();
    for candidate in candidates {
        if candidate.starts_with(runtime) || candidate.starts_with(cwd) {
            continue;
        }
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// Build an invocation before applying stdio, env_clear, process-group and
/// anchored-cwd hooks. The caller must fchdir/current_dir to the granted `cwd`
/// before exec and close every non-stdio inherited descriptor. Runtime is the
/// server-created `<run>/runtime`, never the run receipt directory itself.
pub fn native_sandbox_command(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    runtime_dir: &Path,
    writable: bool,
) -> Result<NativeSandboxCommand, String> {
    native_sandbox_command_with_options(
        program,
        args,
        cwd,
        runtime_dir,
        writable,
        &NativeSandboxOptions::default(),
    )
}

/// Same as [`native_sandbox_command`], with caller-supplied extra protected
/// host paths (e.g. `TACHI_HOME`) and denied loopback TCP ports (e.g. the
/// daemon's main owner/leader MCP listener port on macOS).
pub fn native_sandbox_command_with_options(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    runtime_dir: &Path,
    writable: bool,
    options: &NativeSandboxOptions,
) -> Result<NativeSandboxCommand, String> {
    if !native_sandbox_available() {
        let detail = native_sandbox_probe_error()
            .map(|error| format!(" ({error})"))
            .unwrap_or_default();
        return Err(format!(
            "native Session filesystem confinement is unavailable on this host{detail}"
        ));
    }
    let cwd = canonical_directory(cwd, "cwd")?;
    let runtime = canonical_directory(runtime_dir, "runtime")?;
    let run_dir = runtime
        .parent()
        .ok_or("native sandbox runtime has no run parent")?;
    if runtime.file_name() != Some(OsStr::new("runtime"))
        || runtime.starts_with(&cwd)
        || cwd.starts_with(run_dir)
        || cwd.parent().is_none()
    {
        return Err("native sandbox requires a separate managed workspace and run-owned runtime subdirectory".into());
    }
    #[cfg(unix)]
    {
        reject_shared_inodes(&runtime)?;
        if writable {
            reject_shared_inodes(&cwd)?;
        }
    }
    let protected_paths = collect_protected_host_paths(&cwd, &runtime, options);
    let mut extra_writable = Vec::new();
    for candidate in &options.extra_writable_paths {
        let canon = canonical_directory(candidate, "extra_writable")?;
        if canon.parent().is_none()
            || canon == cwd
            || canon.starts_with(&cwd)
            || cwd.starts_with(&canon)
            || canon == runtime
            || canon.starts_with(&runtime)
            || runtime.starts_with(&canon)
            || protected_paths.iter().any(|prot| {
                canon == *prot || canon.starts_with(prot) || prot.starts_with(&canon)
            })
        {
            return Err(
                "native sandbox extra_writable_paths overlaps workspace, runtime, or protected host state"
                    .into(),
            );
        }
        #[cfg(unix)]
        reject_shared_inodes(&canon)?;
        if !extra_writable.contains(&canon) {
            extra_writable.push(canon);
        }
    }
    let home = private_directory(&runtime, "home")?;
    let tmp = private_directory(&runtime, "tmp")?;
    let config = private_directory(&runtime, "config")?;
    let cache = private_directory(&runtime, "cache")?;
    let data = private_directory(&runtime, "data")?;
    let mut invocation = NativeSandboxCommand {
        program: OsString::new(),
        args: Vec::new(),
        env: [
            ("HOME", home),
            ("TMPDIR", tmp),
            ("XDG_CONFIG_HOME", config),
            ("XDG_CACHE_HOME", cache),
            ("XDG_DATA_HOME", data),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into_os_string()))
        .collect(),
    };
    match std::env::consts::OS {
        "linux" => {
            invocation.program = "/usr/bin/bwrap".into();
            invocation
                .args
                .extend(linux_base_args().iter().map(OsString::from));
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::FileTypeExt;
                let masks = canonicalize_linux_mask_paths(
                    protected_paths
                        .into_iter()
                        .chain(collect_linux_socket_broker_masks(&cwd, &runtime)),
                    &cwd,
                    &runtime,
                );
                for mask_path in masks {
                    let Ok(meta) = std::fs::metadata(&mask_path) else {
                        continue;
                    };
                    if meta.is_dir() {
                        invocation
                            .args
                            .extend(["--tmpfs".into(), mask_path.into_os_string()]);
                    } else if meta.is_file() || meta.file_type().is_socket() {
                        invocation.args.extend([
                            "--ro-bind".into(),
                            "/dev/null".into(),
                            mask_path.into_os_string(),
                        ]);
                    }
                }
            }
            invocation.args.extend([
                "--bind".into(),
                runtime.clone().into_os_string(),
                runtime.into_os_string(),
            ]);
            for dir in &extra_writable {
                invocation.args.extend([
                    "--bind".into(),
                    dir.clone().into_os_string(),
                    dir.clone().into_os_string(),
                ]);
            }
            invocation.args.extend([
                if writable {
                    "--bind".into()
                } else {
                    "--ro-bind".into()
                },
                "/proc/self/cwd".into(),
                cwd.clone().into_os_string(),
                "--chdir".into(),
                cwd.into_os_string(),
                "--".into(),
                program.to_os_string(),
            ]);
        }
        "macos" => {
            invocation.program = "/usr/bin/sandbox-exec".into();
            let mut policy = format!(
                "(version 1)(allow default)(deny file-write*)(deny process-info-setcontrol){MACOS_DEVICE_SINKS}{MACOS_IPC_BROKERS}"
            );
            if options.allow_macos_security_server {
                policy.push_str(
                    r#"(allow mach-lookup (global-name "com.apple.SecurityServer"))"#,
                );
            }
            if !protected_paths.is_empty() {
                let mut deny_clause = String::from("(deny file-read* file-write*");
                for path in &protected_paths {
                    deny_clause.push_str(&format!(" (subpath {})", sbpl_path(path)?));
                }
                deny_clause.push(')');
                policy.push_str(&deny_clause);

                // When `runtime` or `cwd` lives underneath a denied host
                // directory (such as `~/.tachi/runs/<id>/runtime`), allow
                // `stat`/`lstat` (`file-read-metadata`) ONLY on the exact
                // ancestor directory nodes so `realpathSync` in Node/Python
                // succeeds while `readdir` and sibling files (`daemon-*.pid`)
                // remain denied.
                let mut ancestor_meta = Vec::new();
                for target in [&runtime, &cwd] {
                    for protected in &protected_paths {
                        if target.starts_with(protected) {
                            let mut cur = target.parent();
                            while let Some(dir) = cur {
                                if !dir.starts_with(protected) {
                                    break;
                                }
                                let owned = dir.to_path_buf();
                                if !ancestor_meta.contains(&owned) {
                                    ancestor_meta.push(owned);
                                }
                                if dir == protected {
                                    break;
                                }
                                cur = dir.parent();
                            }
                        }
                    }
                }
                if !ancestor_meta.is_empty() {
                    let mut meta_clause = String::from("(allow file-read-metadata");
                    for dir in &ancestor_meta {
                        meta_clause.push_str(&format!(" (literal {})", sbpl_path(dir)?));
                    }
                    meta_clause.push(')');
                    policy.push_str(&meta_clause);
                }
            }
            policy.push_str(&format!(
                "(allow file-read* file-write* (subpath {}))",
                sbpl_path(&runtime)?
            ));
            for dir in &extra_writable {
                policy.push_str(&format!(
                    "(allow file-read* file-write* (subpath {}))",
                    sbpl_path(dir)?
                ));
            }
            if writable {
                policy.push_str(&format!(
                    "(allow file-read* file-write* (subpath {}))",
                    sbpl_path(&cwd)?
                ));
            } else {
                policy.push_str(&format!(
                    "(allow file-read* (subpath {}))",
                    sbpl_path(&cwd)?
                ));
            }
            // Confine outbound Unix-domain sockets to DNS resolution and the
            // run's own private runtime (plus writable workspace when granted).
            policy.push_str(MACOS_UNIX_SOCKET_DENY);
            policy.push_str(&format!(
                "(allow network-outbound (literal \"/private/var/run/mDNSResponder\") (literal \"/var/run/mDNSResponder\") (subpath {})",
                sbpl_path(&runtime)?
            ));
            for dir in &extra_writable {
                policy.push_str(&format!(" (subpath {})", sbpl_path(dir)?));
            }
            if writable {
                policy.push_str(&format!(" (subpath {})", sbpl_path(&cwd)?));
            }
            policy.push(')');
            // Deny loopback TCP connections to caller-specified privileged
            // daemon ports (covers both 127.0.0.1 and [::1]).
            for port in &options.denied_loopback_ports {
                if *port > 0 {
                    policy.push_str(&format!(
                        "(deny network-outbound (remote ip \"localhost:{port}\"))"
                    ));
                }
            }
            invocation
                .args
                .extend(["-p".into(), policy.into(), program.to_os_string()]);
        }
        _ => return Err("native Session filesystem confinement has no host implementation".into()),
    }
    invocation.args.extend_from_slice(args);
    Ok(invocation)
}

/// Standard device sinks: `/dev/fd` reopens an already-held descriptor with its
/// existing access mode, so none of these widens file-system writes.
const MACOS_DEVICE_SINKS: &str = "(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/stdout\") (literal \"/dev/stderr\") (subpath \"/dev/fd\"))";

/// Host services are refused unless a native adapter needs one: account
/// lookups, directory change notifications, and the certificate trust evaluator
/// behind HTTPS (`trustd.agent`). `SecurityServer` (Keychain lookups),
/// cfprefsd, LaunchServices and launchd stay refused by default; the pasteboard
/// and notification services carry the owner's desktop state. Apple Events are
/// refused by name: denying their service lookup leaves the send itself allowed.
const MACOS_IPC_BROKERS: &str = r#"(deny appleevent-send)(deny mach-lookup)(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo") (global-name "com.apple.FSEvents") (global-name "com.apple.trustd.agent"))"#;

/// Block arbitrary outbound Unix-domain sockets (e.g. ssh-agent, Docker,
/// tmux, launchd listeners); callers explicitly re-allow mDNSResponder and the
/// worker's own runtime directory.
const MACOS_UNIX_SOCKET_DENY: &str = "(deny network-outbound (remote unix-socket))";

fn sbpl_path(path: &Path) -> Result<String, String> {
    let path = path
        .to_str()
        .ok_or("native macOS sandbox requires a UTF-8 canonical path")?;
    if path.chars().any(char::is_control) {
        return Err("native macOS sandbox path contains a control character".into());
    }
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local hosts without the primitive may skip; a macOS CI runner must not
    /// turn the confinement probes green by skipping them.
    fn sandbox_for_test() -> bool {
        if native_sandbox_available() {
            return true;
        }
        assert!(
            !(cfg!(target_os = "macos") && std::env::var_os("CI").is_some()),
            "native sandbox unavailable on a macOS CI runner; confinement tests cannot be skipped"
        );
        eprintln!("native sandbox unavailable; host probe refused");
        false
    }

    struct Fixture {
        root: PathBuf,
        cwd: PathBuf,
        runtime: PathBuf,
        outside: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("tachi-native-sandbox-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("run/runtime")).unwrap();
            std::fs::create_dir(root.join("workspace")).unwrap();
            let root = root.canonicalize().unwrap();
            let outside = root.join("outside");
            std::fs::write(&outside, "owner").unwrap();
            Self {
                cwd: root.join("workspace"),
                runtime: root.join("run/runtime"),
                root,
                outside,
            }
        }
        fn command(&self, writable: bool, script: &str) -> Command {
            let args = [
                OsString::from("-c"),
                OsString::from(script),
                OsString::from("probe"),
                self.outside.clone().into_os_string(),
            ];
            let wrapper = native_sandbox_command(
                OsStr::new("/bin/sh"),
                &args,
                &self.cwd,
                &self.runtime,
                writable,
            )
            .unwrap();
            let mut command = Command::new(wrapper.program);
            command
                .args(wrapper.args)
                .envs(wrapper.env)
                .current_dir(&self.cwd);
            #[cfg(unix)]
            unsafe {
                use std::os::unix::process::CommandExt;
                command.pre_exec(mark_native_inherited_fds_cloexec);
            }
            command.stdout(Stdio::null()).stderr(Stdio::null());
            command
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn child_cannot_write_outside_but_can_write_declared_workspace() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&f.outside, f.cwd.join("escape")).unwrap();
        let status = f.command(true, "printf own > allowed && printf tmp > \"$TMPDIR/probe\" && printf sink > /dev/null && printf out > /dev/stdout && ! (printf bad > \"$1\") && ! (printf bad > escape) && ! (ln \"$1\" \"$HOME/new-link\" && printf bad > \"$HOME/new-link\")").status().unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&f.outside).unwrap(), "owner");
        assert_eq!(
            std::fs::read_to_string(f.cwd.join("allowed")).unwrap(),
            "own"
        );
        assert_eq!(
            std::fs::read_to_string(f.runtime.join("tmp/probe")).unwrap(),
            "tmp"
        );
    }

    #[test]
    fn read_only_child_cannot_write_its_own_cwd() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        assert!(f
            .command(
                false,
                "! (printf bad > denied) && printf sink > /dev/null && printf ok > \"$HOME/allowed\" && ! (ln \"$1\" \"$HOME/new-link\" && printf bad > \"$HOME/new-link\")"
            )
            .status()
            .unwrap()
            .success());
        assert!(!f.cwd.join("denied").exists());
        assert_eq!(std::fs::read_to_string(&f.outside).unwrap(), "owner");
        assert_eq!(
            std::fs::read_to_string(f.runtime.join("home/allowed")).unwrap(),
            "ok"
        );
    }

    /// A background-only application that records one line when launched and
    /// exits at once.
    #[cfg(target_os = "macos")]
    fn launch_probe_app(root: &Path, marker: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let contents = root.join("Launch Probe.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Probe</string>
<key>CFBundleIdentifier</key><string>local.tachi.sandbox-launch-probe</string>
<key>CFBundleName</key><string>TachiSandboxLaunchProbe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#,
        )
        .unwrap();
        let executable = contents.join("MacOS/Probe");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\n/bin/echo launched > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        root.join("Launch Probe.app")
    }

    // `open` hands a launch to LaunchServices, which starts the application
    // outside Seatbelt. A confined child could use it to write where the
    // profile denies.
    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_launch_an_unconfined_helper() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let marker = f.root.join("launched-outside");
        let app = launch_probe_app(&f.root, &marker);
        // Control: the same launch reaches the helper without the profile. A
        // host without a GUI session cannot run this probe.
        let control = Command::new("/usr/bin/open")
            .args(["-n", "-W", "-g"])
            .arg(&app)
            .status()
            .unwrap();
        if std::fs::remove_file(&marker).is_err() {
            eprintln!("open launched nothing on this host ({control:?}); probe skipped");
            return;
        }

        let args = ["-n", "-W", "-g"].map(OsString::from);
        let wrapper = native_sandbox_command(
            OsStr::new("/usr/bin/open"),
            &[args.as_slice(), &[app.into_os_string()]].concat(),
            &f.cwd,
            &f.runtime,
            true,
        )
        .unwrap();
        let status = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .current_dir(&f.cwd)
            .status()
            .unwrap();
        let launched = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(
            !launched,
            "a confined child launched an unconfined helper ({status:?})"
        );
    }

    // cfprefsd writes preference plists for its client under the user's
    // Library, wherever that client is allowed to write.
    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_write_preferences_outside_the_runtime() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let domain = format!(
            "local.tachi.sandbox-probe.{}",
            uuid::Uuid::new_v4().simple()
        );
        let plist =
            PathBuf::from(std::env::var_os("HOME").expect("HOME locates the user's preferences"))
                .join("Library/Preferences")
                .join(format!("{domain}.plist"));
        let status = f
            .command(
                true,
                &format!("/usr/bin/defaults write {domain} probe -string from-sandbox"),
            )
            .status()
            .unwrap();
        let written = plist.exists();
        let _ = std::fs::remove_file(&plist);
        assert!(
            !written,
            "a confined child wrote {plist:?} through cfprefsd ({status:?})"
        );
    }

    /// A JavaScript for Automation script, built the way the runner builds a
    /// confined child when a fixture is given.
    #[cfg(target_os = "macos")]
    fn automation(fixture: Option<&Fixture>, script: &str) -> std::process::Output {
        let mut command = match fixture {
            None => {
                let mut command = Command::new("/usr/bin/osascript");
                command.args(["-l", "JavaScript", "-e", script]);
                command
            }
            Some(f) => {
                let args = ["-l", "JavaScript", "-e", script].map(OsString::from);
                let wrapper = native_sandbox_command(
                    OsStr::new("/usr/bin/osascript"),
                    &args,
                    &f.cwd,
                    &f.runtime,
                    true,
                )
                .unwrap();
                let mut command = Command::new(wrapper.program);
                command
                    .args(wrapper.args)
                    .envs(wrapper.env)
                    .current_dir(&f.cwd);
                command
            }
        };
        command.output().unwrap()
    }

    // AppKit reads the pasteboard through a host service, outside the
    // filesystem rules: a confined child could read what the owner copied.
    // The canary sits on a board of its own, so the owner's is not touched.
    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_read_the_pasteboard() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let board = format!(
            "local.tachi.sandbox-probe.{}",
            uuid::Uuid::new_v4().simple()
        );
        const CANARY: &str = "TACHI-PASTEBOARD-CANARY";
        const FILL: &str = "ObjC.import('AppKit'); var board = $.NSPasteboard.pasteboardWithName('BOARD'); board.clearContents; board.setStringForType($('CANARY'), $.NSPasteboardTypeString);";
        const READ: &str = "ObjC.import('AppKit'); var board = $.NSPasteboard.pasteboardWithName('BOARD'); board.stringForType($.NSPasteboardTypeString).js";
        const CLEAR: &str = "ObjC.import('AppKit'); var board = $.NSPasteboard.pasteboardWithName('BOARD'); board.clearContents;";
        let on_board = |script: &str| {
            script
                .replace("BOARD", &board)
                .replace("CANARY'", &format!("{CANARY}'"))
        };
        assert!(automation(None, &on_board(FILL)).status.success());
        // Control: the same reader reaches the board without the profile. A
        // host without a GUI session has no pasteboard server.
        let control = String::from_utf8_lossy(&automation(None, &on_board(READ)).stdout)
            .trim()
            .to_string();
        if control != CANARY {
            eprintln!("no pasteboard on this host ({control:?}); probe skipped");
            return;
        }

        let confined = automation(Some(&f), &on_board(READ));
        let read = String::from_utf8_lossy(&confined.stdout).trim().to_string();
        let _ = automation(None, &on_board(CLEAR));
        assert!(
            read != CANARY,
            "a confined child read the pasteboard ({:?}): {read:?}",
            confined.status
        );
    }

    // Denying the lookup of the Apple Events service does not make the kernel
    // refuse the send, and a sent event leaves the sandbox, held back only by
    // the host's consent for the calling app. The child asks the kernel for
    // its own decision, so no consent dialog is involved.
    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_send_apple_events() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        const ASK: &str = "ObjC.bindFunction('getpid', ['int', []]); ObjC.bindFunction('sandbox_check', ['int', ['int', 'char *', 'int', 'void *']]); $.sandbox_check($.getpid(), 'appleevent-send', 0, null)";
        // An unconfined child is allowed the send.
        assert_eq!(
            String::from_utf8_lossy(&automation(None, ASK).stdout).trim(),
            "0"
        );
        // 1 is a refusal; -1 would mean the kernel does not know the operation.
        let confined = automation(Some(&f), ASK);
        assert_eq!(
            String::from_utf8_lossy(&confined.stdout).trim(),
            "1",
            "{confined:?}"
        );
    }

    /// Services a confined child must not reach. None is one a native adapter
    /// was measured to need, and a denylist leaves each of them open.
    #[cfg(target_os = "macos")]
    const UNREACHABLE_SERVICES: [&str; 4] = [
        "com.apple.tccd.system",
        "com.apple.system.notification_center",
        "com.apple.windowserver.active",
        "com.apple.dock.server",
    ];
    #[cfg(target_os = "macos")]
    const SERVICE_PROBE: &str = "TACHI_NATIVE_SANDBOX_SERVICE_PROBE";

    /// Two roles. Started by the test below with `SERVICE_PROBE` set, this is
    /// a confined child that asks the kernel which host services it may reach
    /// and prints one `<service>=<decision>` line per service. Started on its
    /// own, it does nothing.
    #[test]
    #[cfg(target_os = "macos")]
    fn host_service_decisions() {
        use std::io::Write;
        if std::env::var_os(SERVICE_PROBE).is_none() {
            return;
        }
        extern "C" {
            // Variadic: the kernel's own declaration, and on this ABI the
            // fourth argument only arrives through the variadic call.
            fn sandbox_check(
                pid: libc::pid_t,
                operation: *const libc::c_char,
                filter: libc::c_int,
                ...
            ) -> libc::c_int;
        }
        let operation = c"mach-lookup";
        for service in UNREACHABLE_SERVICES {
            let name = std::ffi::CString::new(service).expect("a service name");
            // 2 is the kernel's name filter: the decision for that one service.
            let decision =
                unsafe { sandbox_check(libc::getpid(), operation.as_ptr(), 2, name.as_ptr()) };
            writeln!(std::io::stdout(), "{service}={decision}").expect("report");
        }
    }

    /// The profile rests on its default refusal: a service is reachable only
    /// when it is named. The child asks the kernel, so no desktop service has
    /// to be running for the answer.
    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_reaches_no_host_service_that_is_not_named() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let executable = std::env::current_exe().expect("the test binary");
        let args = [
            "--exact".into(),
            "native_sandbox::tests::host_service_decisions".into(),
            "--nocapture".into(),
        ];
        let wrapper =
            native_sandbox_command(executable.as_os_str(), &args, &f.cwd, &f.runtime, true)
                .unwrap();
        let output = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .env(SERVICE_PROBE, "1")
            .current_dir(&f.cwd)
            .output()
            .expect("start the probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        for service in UNREACHABLE_SERVICES {
            let refused = format!("{service}=1");
            assert!(
                stdout.lines().any(|line| line == refused),
                "the kernel lets a confined child reach {service}: {stdout}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_access_host_pasteboard() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let status = f
            .command(false, "/usr/bin/pbpaste >/dev/null 2>&1")
            .status()
            .unwrap();
        assert!(
            !status.success(),
            "confined child must not read host pasteboard ({status:?})"
        );
    }

    #[test]
    #[cfg(unix)]
    fn writable_shared_hard_link_is_refused_before_spawn() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        std::fs::hard_link(&f.outside, f.cwd.join("alias")).unwrap();
        let result = native_sandbox_command(OsStr::new("/bin/true"), &[], &f.cwd, &f.runtime, true);
        assert!(result.err().unwrap().contains("hard-linked"));
    }

    #[test]
    #[cfg(unix)]
    fn pre_exec_sweep_prevents_inherited_writable_fd_escape() {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&f.outside)
            .unwrap();
        let fd = file.as_raw_fd();
        let mut command = f.command(false, "! (printf bad >&9)");
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(fd, 9) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                mark_native_inherited_fds_cloexec()
            });
        }
        assert!(command.status().unwrap().success());
        assert_eq!(std::fs::read_to_string(&f.outside).unwrap(), "owner");
    }

    #[cfg(unix)]
    fn check_pipe_after_sweep(sweep: fn() -> std::io::Result<()>) -> std::io::Result<()> {
        let mut pipe = [-1; 2];
        if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            for fd in pipe {
                if unsafe { libc::fcntl(fd, libc::F_GETFD) } != 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
            }
            sweep()?;
            for fd in pipe {
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                if flags == -1 || flags & libc::FD_CLOEXEC == 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
            }
            let byte = b'x';
            let mut received = 0_u8;
            if unsafe { libc::write(pipe[1], (&byte as *const u8).cast(), 1) } != 1
                || unsafe { libc::read(pipe[0], (&mut received as *mut u8).cast(), 1) } != 1
                || received != byte
            {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        })();
        unsafe {
            libc::close(pipe[0]);
            libc::close(pipe[1]);
        }
        result
    }

    #[cfg(unix)]
    fn assert_sweep_preserves_pipe_and_exec_errors(sweep: fn() -> std::io::Result<()>) {
        use std::os::unix::process::CommandExt;

        let mut command = Command::new("/usr/bin/true");
        unsafe {
            command.pre_exec(move || check_pipe_after_sweep(sweep));
        }
        assert!(command.status().unwrap().success());

        let nonexistent =
            std::env::temp_dir().join(format!("tachi-missing-executable-{}", uuid::Uuid::new_v4()));
        let mut command = Command::new(nonexistent);
        unsafe {
            command.pre_exec(sweep);
        }
        // Closing the private Rust error pipe would turn this into an apparent
        // successful spawn instead of communicating the exec failure.
        assert_eq!(
            command.spawn().unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fd_sweep_marks_pipe_without_closing_it_or_losing_exec_errors() {
        assert_sweep_preserves_pipe_and_exec_errors(mark_native_inherited_fds_cloexec);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fd_enumeration_fallback_marks_pipe_and_preserves_exec_errors() {
        assert_sweep_preserves_pipe_and_exec_errors(mark_linux_fds_cloexec);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fd_enumeration_finds_high_inherited_fd_after_hard_limit_is_lowered() {
        use std::os::unix::process::CommandExt;

        let mut command = Command::new("/usr/bin/true");
        unsafe {
            command.pre_exec(|| {
                let mut pipe = [-1; 2];
                if libc::pipe(pipe.as_mut_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // F_DUPFD chooses an unused descriptor, so this cannot replace
                // Rust's error pipe or another inherited descriptor.
                let minimum = 256.max(pipe[0].max(pipe[1]) + 1);
                let high = libc::fcntl(pipe[1], libc::F_DUPFD, minimum);
                if high == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Free a slot below the new limit for /proc/self/fd itself.
                if libc::close(pipe[1]) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let limit = libc::rlimit {
                    rlim_cur: high as libc::rlim_t,
                    rlim_max: high as libc::rlim_t,
                };
                // Limits change only in this forked child, never in the host
                // test process. The open high FD now equals the hard limit.
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(high, libc::F_GETFD) != 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
                // Exercise the old-kernel fallback even on close_range hosts.
                mark_linux_fds_cloexec()?;
                let flags = libc::fcntl(high, libc::F_GETFD);
                if flags == -1 || flags & libc::FD_CLOEXEC == 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
                let byte = b'h';
                let mut received = 0_u8;
                if libc::write(high, (&byte as *const u8).cast(), 1) != 1
                    || libc::read(pipe[0], (&mut received as *mut u8).cast(), 1) != 1
                    || received != byte
                {
                    return Err(std::io::Error::from_raw_os_error(libc::EIO));
                }
                if libc::close(pipe[0]) != 0 || libc::close(high) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        assert!(command.status().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn fd_list_capacity_refuses_truncation_and_partial_entries() {
        const ENTRY_BYTES: usize = 8;
        const CAPACITY: usize = 4096 * ENTRY_BYTES;
        assert_eq!(complete_fd_list_len(24, CAPACITY, ENTRY_BYTES).unwrap(), 3);
        assert_eq!(
            complete_fd_list_len(CAPACITY, CAPACITY, ENTRY_BYTES)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EOVERFLOW)
        );
        assert_eq!(
            complete_fd_list_len(CAPACITY - 1, CAPACITY, ENTRY_BYTES)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EIO)
        );
    }

    #[cfg(target_os = "linux")]
    fn fd_dirent(name: &[u8], offset: i64) -> Vec<u8> {
        let length = (19 + name.len() + 1 + 7) & !7;
        let mut record = vec![0_u8; length];
        record[8..16].copy_from_slice(&offset.to_ne_bytes());
        record[16..18].copy_from_slice(&(length as u16).to_ne_bytes());
        record[19..19 + name.len()].copy_from_slice(name);
        record
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fd_directory_parser_rejects_truncated_invalid_and_replayed_records() {
        let mut offset = 0;
        let mut seen = Vec::new();
        let mut first = fd_dirent(b".", 1);
        first.extend(fd_dirent(b"..", 2));
        first.extend(fd_dirent(b"3", 7));
        visit_linux_fd_entries(&first, &mut offset, |fd| {
            seen.push(fd);
            Ok(())
        })
        .unwrap();
        visit_linux_fd_entries(&fd_dirent(b"65536", 65540), &mut offset, |fd| {
            seen.push(fd);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [3, 65536]);
        assert!(
            visit_linux_fd_entries(&fd_dirent(b"65536", 65540), &mut offset, |_| Ok(())).is_err()
        );

        let valid = fd_dirent(b"3", 7);
        let mut no_progress = valid.clone();
        no_progress[16..18].copy_from_slice(&0_u16.to_ne_bytes());
        let mut no_terminator = valid.clone();
        no_terminator[19..].fill(b'3');
        for invalid in [
            valid[..valid.len() - 1].to_vec(),
            no_progress,
            no_terminator,
            fd_dirent(b"2147483648", 7),
            fd_dirent(b"not-a-descriptor", 7),
        ] {
            let mut visited = false;
            assert!(visit_linux_fd_entries(&invalid, &mut 0, |_| {
                visited = true;
                Ok(())
            })
            .is_err());
            assert!(
                !visited,
                "invalid records must never change an unrelated descriptor"
            );
        }
    }

    #[test]
    fn child_cannot_read_protected_tachi_home_but_can_read_runtime_inside_it() {
        if !sandbox_for_test() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "tachi-native-sandbox-read-{}",
            uuid::Uuid::new_v4()
        ));
        let tachi_home = root.join("tachi_home");
        let runtime = tachi_home.join("runs/d1/runtime");
        let cwd = root.join("workspace");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let root = root.canonicalize().unwrap();
        let tachi_home = tachi_home.canonicalize().unwrap();
        let runtime = runtime.canonicalize().unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let secret_pid = tachi_home.join("daemon-6919.pid");
        std::fs::write(&secret_pid, r#"{"internal_proxy_token":"secret"}"#).unwrap();
        std::fs::write(runtime.join("allowed.txt"), "ok").unwrap();

        let options = NativeSandboxOptions {
            extra_protected_paths: vec![tachi_home.clone()],
            ..NativeSandboxOptions::default()
        };
        let args = [
            OsString::from("-c"),
            OsString::from(
                "! cat \"$1\" >/dev/null 2>&1 && test \"$(cat \"$2\")\" = \"ok\" && cd \"$HOME\" && pwd >/dev/null",
            ),
            OsString::from("probe"),
            secret_pid.into_os_string(),
            runtime.join("allowed.txt").into_os_string(),
        ];
        let wrapper = native_sandbox_command_with_options(
            OsStr::new("/bin/sh"),
            &args,
            &cwd,
            &runtime,
            false,
            &options,
        )
        .unwrap();
        let status = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .current_dir(&cwd)
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            status.success(),
            "confined child must not read protected daemon pid while reading its own runtime"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn child_cannot_connect_to_denied_loopback_port_but_can_reach_allowed_port() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let denied_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let allowed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let denied_port = denied_listener.local_addr().unwrap().port();
        let allowed_port = allowed_listener.local_addr().unwrap().port();
        let options = NativeSandboxOptions {
            denied_loopback_ports: vec![denied_port],
            ..NativeSandboxOptions::default()
        };
        let script = format!(
            "import socket, sys\n\
s1 = socket.socket()\n\
try:\n\
\ts1.connect(('127.0.0.1', {denied_port}))\n\
\tsys.exit(10)\n\
except OSError:\n\
\tpass\n\
finally:\n\
\ts1.close()\n\
s2 = socket.socket()\n\
s2.connect(('127.0.0.1', {allowed_port}))\n\
s2.close()\n"
        );
        let args = [OsString::from("-c"), OsString::from(script)];
        let wrapper = native_sandbox_command_with_options(
            OsStr::new("/usr/bin/python3"),
            &args,
            &f.cwd,
            &f.runtime,
            false,
            &options,
        )
        .unwrap();
        let status = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .current_dir(&f.cwd)
            .status()
            .unwrap();
        drop(denied_listener);
        drop(allowed_listener);
        assert!(
            status.success(),
            "confined child must be blocked from denied loopback port {denied_port} while reaching allowed port {allowed_port} ({status:?})"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn child_cannot_connect_to_external_unix_socket_but_can_connect_inside_runtime() {
        use std::os::unix::net::UnixListener;
        if !sandbox_for_test() {
            return;
        }
        // macOS sockaddr_un.sun_path is limited to 104 bytes; use a short
        // canonical directory under /private/tmp instead of the long per-user TMPDIR.
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let root = PathBuf::from(format!("/private/tmp/ts-{short_id}"));
        let cwd = root.join("w");
        let runtime = root.join("r/runtime");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();
        let outside_sock = root.join("o.sock");
        let runtime_sock = runtime.join("i.sock");
        let _outside_listener = UnixListener::bind(&outside_sock).unwrap();
        let _runtime_listener = UnixListener::bind(&runtime_sock).unwrap();
        let script = format!(
            "import socket, sys\n\
s1 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
try:\n\
\ts1.connect({outside:?})\n\
\tsys.exit(11)\n\
except OSError:\n\
\tpass\n\
finally:\n\
\ts1.close()\n\
s2 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
s2.connect({inside:?})\n\
s2.close()\n",
            outside = outside_sock.to_string_lossy().as_ref(),
            inside = runtime_sock.to_string_lossy().as_ref(),
        );
        let args = [OsString::from("-c"), OsString::from(script)];
        let wrapper =
            native_sandbox_command(OsStr::new("/usr/bin/python3"), &args, &cwd, &runtime, false)
                .unwrap();
        let status = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .current_dir(&cwd)
            .status()
            .unwrap();
        drop(_outside_listener);
        drop(_runtime_listener);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            status.success(),
            "confined child must not connect to external Unix sockets while connecting inside runtime ({status:?})"
        );
    }

    #[test]
    #[cfg(unix)]
    fn linux_mask_paths_canonicalize_and_deduplicate_symlinked_parents() {
        let f = Fixture::new();
        let run_dir = f.root.join("run_real");
        let var_run = f.root.join("var_run");
        std::fs::create_dir(&run_dir).unwrap();
        let sock_like = run_dir.join("docker.sock");
        std::fs::write(&sock_like, "placeholder").unwrap();
        std::os::unix::fs::symlink(&run_dir, &var_run).unwrap();

        let runtime_file = f.runtime.join("keep");
        std::fs::write(&runtime_file, "ok").unwrap();
        let runtime_alias = f.root.join("runtime-alias");
        std::os::unix::fs::symlink(&runtime_file, &runtime_alias).unwrap();

        let masks = canonicalize_linux_mask_paths(
            [
                sock_like.clone(),
                var_run.join("docker.sock"),
                f.root.join("missing.sock"),
                runtime_alias,
            ],
            &f.cwd,
            &f.runtime,
        );
        assert_eq!(masks, vec![sock_like]);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn confined_child_cannot_query_macos_security_server_by_default() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let probe_args = [
            OsString::from("find-generic-password"),
            OsString::from("-s"),
            OsString::from("tachi-nonexistent-keychain-probe-item"),
        ];
        // Control (or explicit opt-in): SecurityServer responds with "could not
        // be found in the keychain" rather than a broken Mach parameters error.
        let allowed_wrapper = native_sandbox_command_with_options(
            OsStr::new("/usr/bin/security"),
            &probe_args,
            &f.cwd,
            &f.runtime,
            false,
            &NativeSandboxOptions {
                allow_macos_security_server: true,
                ..NativeSandboxOptions::default()
            },
        )
        .unwrap();
        let allowed_out = Command::new(allowed_wrapper.program)
            .args(allowed_wrapper.args)
            .envs(allowed_wrapper.env)
            .current_dir(&f.cwd)
            .output()
            .unwrap();
        let allowed_stderr = String::from_utf8_lossy(&allowed_out.stderr);
        if allowed_stderr.contains("SecKeychainSearchCreateFromAttributes") {
            eprintln!("host session has no reachable SecurityServer ({allowed_stderr}); skipping");
            return;
        }

        // Default confined run: SecurityServer Mach lookup is denied.
        let denied_wrapper = native_sandbox_command(
            OsStr::new("/usr/bin/security"),
            &probe_args,
            &f.cwd,
            &f.runtime,
            false,
        )
        .unwrap();
        let denied_out = Command::new(denied_wrapper.program)
            .args(denied_wrapper.args)
            .envs(denied_wrapper.env)
            .current_dir(&f.cwd)
            .output()
            .unwrap();
        let denied_stderr = String::from_utf8_lossy(&denied_out.stderr);
        assert!(
            denied_stderr.contains("SecKeychainSearchCreateFromAttributes")
                || denied_stderr.contains("not permitted")
                || denied_out.status.code() != Some(44),
            "default macOS sandbox must block SecurityServer Keychain searches; got status={:?}, stderr={denied_stderr}",
            denied_out.status.code()
        );
    }

    #[test]
    #[cfg(unix)]
    fn extra_writable_paths_allows_short_private_socket_and_refuses_protected_overlap() {
        if !sandbox_for_test() {
            return;
        }
        let f = Fixture::new();
        let protected = f.root.join("protected");
        std::fs::create_dir_all(&protected).unwrap();
        let protected = protected.canonicalize().unwrap();
        let overlap_err = native_sandbox_command_with_options(
            OsStr::new("/bin/true"),
            &[],
            &f.cwd,
            &f.runtime,
            false,
            &NativeSandboxOptions {
                extra_protected_paths: vec![protected.clone()],
                extra_writable_paths: vec![protected],
                ..NativeSandboxOptions::default()
            },
        )
        .err()
        .expect("overlapping extra_writable_paths must fail closed");
        assert!(overlap_err.contains("overlaps"), "{overlap_err}");

        let tmp_root = std::fs::canonicalize("/tmp").unwrap();
        let sock_dir = tmp_root.join(format!("tg-test-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
        std::fs::create_dir(&sock_dir).unwrap();
        let sock_path = sock_dir.join("h.sock");
        let script = format!(
            "import socket\n\
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
srv.bind({sock:?})\n\
srv.listen(1)\n\
cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
cli.connect({sock:?})\n\
conn, _ = srv.accept()\n\
cli.close(); conn.close(); srv.close()\n",
            sock = sock_path.to_str().unwrap()
        );
        let wrapper = native_sandbox_command_with_options(
            OsStr::new("/usr/bin/python3"),
            &[OsString::from("-c"), OsString::from(script)],
            &f.cwd,
            &f.runtime,
            false,
            &NativeSandboxOptions {
                extra_writable_paths: vec![sock_dir.clone()],
                ..NativeSandboxOptions::default()
            },
        )
        .unwrap();
        let status = Command::new(wrapper.program)
            .args(wrapper.args)
            .envs(wrapper.env)
            .current_dir(&f.cwd)
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(&sock_dir);
        assert!(status.success(), "short private Unix socket dir must allow bind+connect");
    }
}
