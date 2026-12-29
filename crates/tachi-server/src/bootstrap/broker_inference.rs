//! Opt-in local inference transport. The daemon owns its listener and the Vault session.
use super::broker_inference_catalog::{self as catalog, InferenceProfile};
use crate::history::settlements::{SettlementLedger, SettlementRecord};
use crate::server_state::MemoryServer;
use crate::vault_crypto::ZeroizingString;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use upstream::Outcome;
use uuid::Uuid;
use wire::{Call, Envelope, Request, Scope};

#[cfg(test)]
mod tests;
mod upstream;
mod wire;

const MAX_REQUEST: usize = 256 * 1024;
const MAX_RECEIPTS: usize = 256;
const TTL: u64 = 300;
const CONNECTIONS: usize = 32;
const INFLIGHT: usize = 4;

trait Credentials: Send + Sync + 'static {
    fn resolve(
        &self,
        alias: &str,
        agent: &str,
        purpose: &str,
    ) -> Result<InferenceProfile, catalog::ResolveError>;
    fn routes(&self) -> Vec<Value>;
    fn lease(&self, profile: &InferenceProfile, attempt: Uuid) -> Result<ZeroizingString, String>;
}
impl Credentials for MemoryServer {
    fn resolve(
        &self,
        alias: &str,
        agent: &str,
        purpose: &str,
    ) -> Result<InferenceProfile, catalog::ResolveError> {
        self.with_global_store_read_identity_checked(|s| {
            catalog::resolve_scoped(s, alias, agent, purpose).map_err(|e| match e {
                catalog::ResolveError::Denied => "route_denied".to_owned(),
                catalog::ResolveError::Unavailable(msg) => msg,
            })
        })
        .map_err(|e| {
            if e == "route_denied" {
                catalog::ResolveError::Denied
            } else {
                catalog::ResolveError::Unavailable(e)
            }
        })
    }
    fn routes(&self) -> Vec<Value> {
        self.with_global_store_read_identity_checked(|s| Ok(catalog::list_routes(s)))
            .unwrap_or_default()
    }
    fn lease(&self, p: &InferenceProfile, attempt: Uuid) -> Result<ZeroizingString, String> {
        catalog::lease(self, p, attempt)
    }
}

struct Entry {
    scope: Scope,
    digest: String,
    admitted_at: String,
    settled_at: Option<Instant>,
    binding: Uuid,
    expires: u64,
    profile: Arc<InferenceProfile>,
    attempt: Option<Uuid>,
    outcome: Outcome,
    cancel: CancellationToken,
}

impl Entry {
    fn active(&self) -> bool {
        matches!(self.outcome.state, "leasing" | "running")
            || self.outcome.delivery == Some("pending")
    }

    fn receipt(&self, id: &str) -> Value {
        let mut receipt = json!({"v":1,"id":id,"binding":self.binding,"alias":self.profile.alias,"recipient":"api.openai.com","model":self.profile.model,
            "alias_revision":self.profile.alias_revision,"deployment_revision":self.profile.deployment_revision,
            "pricing":{"revision":self.profile.pricing_revision,"context_tokens":self.profile.context_tokens,"prompt_micros_per_mtok":self.profile.prompt_micros_per_mtok,"completion_micros_per_mtok":self.profile.completion_micros_per_mtok},
            "attempt":self.attempt,"state":self.outcome.state,"detail":self.outcome.detail,"retry_after_secs":self.outcome.retry_after_secs,
            "served_model":self.outcome.served_model,"usage":self.outcome.usage,"provider_state":self.outcome.provider_state,"delivery":self.outcome.delivery});
        if let Some(rate) = self.profile.cached_prompt_micros_per_mtok {
            receipt["pricing"]["cached_prompt_micros_per_mtok"] = json!(rate);
        }
        receipt
    }
}
struct Broker {
    epoch: Uuid,
    started: Instant,
    entries: Mutex<HashMap<String, Entry>>,
    settlements: SettlementLedger,
    calls: Arc<Semaphore>,
    credentials: Arc<dyn Credentials>,
    client: reqwest::Client,
    endpoint: String,
    pause: PathBuf,
    stop: CancellationToken,
}
fn digest(call: &Call) -> Result<String, &'static str> {
    let mut canonical = serde_json::to_value(call).map_err(|_| "invalid_call")?;
    canonical.sort_all_objects();
    let bytes = serde_json::to_vec(&canonical).map_err(|_| "invalid_call")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
fn uid() -> u32 {
    // SAFETY: geteuid has no arguments, memory accesses, or preconditions.
    unsafe { libc::geteuid() }
}

struct SocketFile {
    path: PathBuf,
    identity: Option<(u64, u64)>,
    lock_file: fs::File,
}
impl Drop for SocketFile {
    fn drop(&mut self) {
        if self.identity.is_some_and(|id| {
            fs::symlink_metadata(&self.path)
                .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == id)
        }) {
            let _ = fs::remove_file(&self.path);
        }
        // Closing the file releases flock only after socket and PID cleanup.
        let _ = self.lock_file.set_len(0);
    }
}

pub(super) enum UnixSocketProbe {
    Listening,
    Busy,
    Refused,
    Other(io::Error),
}

pub(super) fn probe_unix_socket_nonblocking(path: &Path) -> UnixSocketProbe {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zero-initialized sockaddr_un is valid for AF_UNIX and populated below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return UnixSocketProbe::Other(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid unix socket path",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    // SAFETY: creates a fresh local Unix socket descriptor with no memory pointers.
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return UnixSocketProbe::Other(io::Error::last_os_error());
    }
    // SAFETY: raw_fd was just returned by socket(2) and is owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: fcntl on an owned fd with integer flags only.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return UnixSocketProbe::Other(io::Error::last_os_error());
    }
    // SAFETY: fcntl(F_GETFL) on an owned fd.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return UnixSocketProbe::Other(io::Error::last_os_error());
    }
    // SAFETY: fcntl(F_SETFL, O_NONBLOCK) on an owned fd.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return UnixSocketProbe::Other(io::Error::last_os_error());
    }
    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: addr is a valid initialized sockaddr_un of length addr_len.
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    if rc == 0 {
        return UnixSocketProbe::Listening;
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ECONNREFUSED) => UnixSocketProbe::Refused,
        Some(code)
            if code == libc::EAGAIN || code == libc::EWOULDBLOCK || code == libc::EINPROGRESS =>
        {
            UnixSocketProbe::Busy
        }
        _ => UnixSocketProbe::Other(err),
    }
}

fn read_lock_socket_identity(lock_file: &mut fs::File) -> io::Result<Option<(u64, u64)>> {
    lock_file.seek(SeekFrom::Start(0))?;
    let mut contents = String::new();
    Read::by_ref(lock_file)
        .take(256)
        .read_to_string(&mut contents)?;
    let mut dev = None;
    let mut ino = None;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("dev=") {
            dev = rest.trim().parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("ino=") {
            ino = rest.trim().parse::<u64>().ok();
        }
    }
    Ok(dev.zip(ino))
}

fn write_lock_owner(lock_file: &mut fs::File, identity: (u64, u64)) -> io::Result<()> {
    lock_file.seek(SeekFrom::Start(0))?;
    lock_file.set_len(0)?;
    writeln!(
        lock_file,
        "pid={}\ndev={}\nino={}",
        std::process::id(),
        identity.0,
        identity.1
    )?;
    lock_file.flush()
}

fn recover_orphan(
    path: &Path,
    recorded_socket: Option<(u64, u64)>,
) -> Result<(), Box<dyn std::error::Error>> {
    let original = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if !original.file_type().is_socket() || original.uid() != uid() {
        return Err("Inference socket path must be a socket owned by the current user.".into());
    }
    let live_identity = (original.dev(), original.ino());
    match probe_unix_socket_nonblocking(path) {
        UnixSocketProbe::Listening | UnixSocketProbe::Busy => {
            return Err("Inference socket already has an active listener.".into());
        }
        UnixSocketProbe::Refused => {}
        UnixSocketProbe::Other(e) => return Err(e.into()),
    }
    if recorded_socket != Some(live_identity) {
        return Err(
            "Inference socket exists without matching home lock ownership; verify any older listener has exited before moving it aside."
                .into(),
        );
    }
    let current = fs::symlink_metadata(path)?;
    if !current.file_type().is_socket()
        || current.uid() != uid()
        || (current.dev(), current.ino()) != live_identity
    {
        return Err("Inference socket changed during recovery.".into());
    }
    fs::remove_file(path)?;
    Ok(())
}

fn transient_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::WouldBlock
    ) || matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

pub(super) fn start(
    home: &Path,
    server: MemoryServer,
    stop: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>, Box<dyn std::error::Error>> {
    let parent = fs::metadata(home)?;
    if !parent.is_dir() || parent.uid() != uid() || parent.mode() & 0o022 != 0 {
        return Err("Inference requires a Tachi home writable only by its owner.".into());
    }
    let dir = home.join("inference");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let m = fs::symlink_metadata(&dir)?;
    if !m.is_dir() || m.uid() != uid() || m.mode() & 0o777 != 0o700 {
        return Err("Inference directory requires owner-only access.".into());
    }
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join("v1.lock"))?;
    let m = lock_file.metadata()?;
    if !m.is_file() || m.uid() != uid() || m.nlink() != 1 {
        return Err(
            "Inference lock must be a single-link regular file owned by the current user.".into(),
        );
    }
    if m.mode() & 0o077 != 0 {
        lock_file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    // SAFETY: lock_file owns this open descriptor for the lifetime of the broker.
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(
                "Another Tachi inference broker is already running in this Tachi home.".into(),
            );
        }
        return Err(err.into());
    }
    let mut file = SocketFile {
        path: dir.join("v1.sock"),
        identity: None,
        lock_file,
    };
    let recorded_socket = read_lock_socket_identity(&mut file.lock_file)?;
    recover_orphan(&file.path, recorded_socket)?;
    let listener = UnixListener::bind(&file.path)?;
    let m = fs::symlink_metadata(&file.path)?;
    let identity = (m.dev(), m.ino());
    file.identity = Some(identity);
    fs::set_permissions(&file.path, fs::Permissions::from_mode(0o600))?;
    write_lock_owner(&mut file.lock_file, identity)?;
    let settlements = SettlementLedger::open(&dir)?;
    let broker = Arc::new(Broker {
        epoch: Uuid::new_v4(),
        started: Instant::now(),
        entries: Mutex::default(),
        settlements,
        calls: Arc::new(Semaphore::new(INFLIGHT)),
        credentials: Arc::new(server),
        client: upstream::client()?,
        endpoint: catalog::ENDPOINT.to_owned(),
        pause: dir.join("paused"),
        stop: stop.clone(),
    });
    Ok(tokio::spawn(async move {
        let _file = file;
        let mut jobs = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
                accepted = listener.accept() => match accepted {
                    Ok((s, _)) if jobs.len() < CONNECTIONS && s.peer_cred().is_ok_and(|c| c.uid() == uid()) => {
                        let broker = broker.clone();
                        jobs.spawn(async move { broker.connection(s).await; });
                    }
                    Ok(_) => {}
                    Err(err) if transient_accept_error(&err) => {
                        eprintln!("[inference-broker] WARN: accept failed: {err}");
                        tokio::select! {
                            () = stop.cancelled() => break,
                            () = tokio::time::sleep(Duration::from_millis(50)) => {}
                        }
                    }
                    Err(err) => {
                        eprintln!("[inference-broker] ERROR: listener exited: {err}");
                        break;
                    }
                }
            }
        }
        jobs.shutdown().await;
    }))
}

// Cancellation can drop write_all between bytes. Only append a terminal receipt
// if the previous NDJSON frame reached its LF on the transport.
struct FrameWriter<W> {
    inner: W,
    boundary: bool,
}
impl<W: AsyncWrite + Unpin> AsyncWrite for FrameWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = std::task::ready!(Pin::new(&mut self.inner).poll_write(cx, bytes))?;
        if written > 0 {
            self.boundary = bytes[written - 1] == b'\n';
        }
        Poll::Ready(Ok(written))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn frame<W: AsyncWrite + Unpin>(w: &mut W, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    timeout(Duration::from_secs(3), w.write_all(&bytes)).await?
}

impl SettlementRecord {
    fn matches_scope(&self, scope: &Scope) -> bool {
        self.agent == scope.agent()
            && self.purpose == scope.purpose()
            && self.conversation == scope.conversation.to_string()
            && self.turn == scope.turn
    }
}

impl Broker {
    fn paused(&self) -> bool {
        match fs::symlink_metadata(&self.pause) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.stop.is_cancelled(),
            _ => true,
        }
    }
    fn expires(&self, id: &str) -> Option<u64> {
        let mut parts = id.split('.');
        if parts.next()?.parse::<Uuid>().ok()? != self.epoch {
            return None;
        }
        let issued: u64 = parts.next()?.parse().ok()?;
        let uuid = parts.next()?.parse::<Uuid>().ok()?;
        let current = self.started.elapsed().as_secs();
        (parts.next().is_none()
            && id == format!("{}.{}.{}", self.epoch, issued, uuid)
            && uuid.get_version_num() == 4
            && current.saturating_sub(issued) < TTL
            && issued <= current)
            .then(|| issued + TTL)
    }
    fn recovered(&self, id: &str) -> Option<Arc<SettlementRecord>> {
        self.expires(id)?;
        self.settlements
            .get_current_epoch(self.epoch, id)
            .filter(|r| r.expires_tick > self.started.elapsed().as_secs())
    }

    fn duplicate(
        &self,
        entries: &HashMap<String, Entry>,
        id: &str,
        scope: &Scope,
        alias: &str,
        hash: &str,
    ) -> Result<Option<Value>, &'static str> {
        if let Some(entry) = entries.get(id) {
            if entry.scope != *scope {
                return Err("scope_denied");
            }
            if entry.profile.alias != alias || entry.digest != hash {
                return Err("id_conflict");
            }
            return Ok(Some(entry.receipt(id)));
        }
        let Some(record) = self.recovered(id) else {
            return Ok(None);
        };
        if !record.matches_scope(scope) {
            return Err("scope_denied");
        }
        if record.alias != alias || record.call_digest_hex != hash {
            return Err("id_conflict");
        }
        Ok(Some(record.receipt.clone()))
    }

    fn recovered_receipt(
        &self,
        id: &str,
        scope: &Scope,
        binding: Uuid,
        hash: Option<&str>,
    ) -> Result<Value, &'static str> {
        let record = self
            .recovered(id)
            .filter(|r| scope.allowed() && r.matches_scope(scope) && r.binding == binding)
            .ok_or("binding_denied")?;
        if hash.is_some_and(|hash| hash != record.call_digest_hex) {
            return Err("id_conflict");
        }
        Ok(record.receipt.clone())
    }

    async fn settle(
        &self,
        id: &str,
        mut entries: tokio::sync::MutexGuard<'_, HashMap<String, Entry>>,
    ) -> Result<Value, &'static str> {
        let entry = entries.get_mut(id).ok_or("expired_id")?;
        let receipt = entry.receipt(id);
        let record = Arc::new(SettlementRecord {
            v: 1,
            id: id.to_owned(),
            epoch: self.epoch,
            binding: entry.binding,
            expires_tick: entry.expires,
            call_digest_hex: entry.digest.clone(),
            alias: entry.profile.alias.clone(),
            model: entry.profile.model.clone(),
            agent: entry.scope.agent().to_owned(),
            purpose: entry.scope.purpose().to_owned(),
            conversation: entry.scope.conversation.to_string(),
            turn: entry.scope.turn,
            admitted_at: entry.admitted_at.clone(),
            settled_at: jiff::Timestamp::now().to_string(),
            receipt: receipt.clone(),
        });
        if !entry.active() {
            entry.settled_at = Some(Instant::now());
            self.settlements
                .remember(record.clone(), self.started.elapsed().as_secs());
        }
        drop(entries);
        self.settlements.persist(record).await;
        Ok(receipt)
    }

    async fn connection(&self, s: impl AsyncRead + AsyncWrite + Unpin) {
        let (r, writer) = tokio::io::split(s);
        let mut w = FrameWriter {
            inner: writer,
            boundary: true,
        };
        let mut r = BufReader::new(r);
        let mut bytes = Vec::new();
        let read = timeout(
            Duration::from_secs(3),
            (&mut r)
                .take((MAX_REQUEST + 1) as u64)
                .read_until(b'\n', &mut bytes),
        )
        .await;
        let result = if matches!(read, Ok(Ok(_)))
            && bytes.len() <= MAX_REQUEST
            && bytes.last() == Some(&b'\n')
        {
            match Envelope::decode(&bytes) {
                Ok(request) => self.handle(request, &mut r, &mut w).await,
                Err(error) => Err(error),
            }
        } else {
            Err("invalid_frame")
        };
        let value = result.unwrap_or_else(|e| json!({"v":1,"error":e}));
        if w.boundary {
            let _ = frame(&mut w, &value).await;
        }
    }
    async fn handle<R: tokio::io::AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        &self,
        request: Request,
        r: &mut R,
        w: &mut W,
    ) -> Result<Value, &'static str> {
        let cancelling = matches!(request, Request::Cancel { .. });
        match request {
            Request::Hello {} => {
                let creds = self.credentials.clone();
                let routes = tokio::task::spawn_blocking(move || creds.routes())
                    .await
                    .unwrap_or_default();
                let (paused, active, tick) = {
                    let entries = self.entries.lock().await;
                    (
                        self.paused(),
                        entries.values().filter(|e| e.active()).count(),
                        self.started.elapsed().as_secs(),
                    )
                };
                Ok(json!({
                    "v":1, "epoch":self.epoch,"tick":tick,
                    "paused":paused,"active":active,"alias":catalog::ALIAS,"routes":routes,"wire":"responses",
                    "capabilities":["text","function_tools","stream","cancel","uncapped_calls","reasoning"],
                    "reasoning_limits":{"output_tokens":32768,"deadline_ms":300000,"idle_ms":120000},
                    "limits":{"frame_bytes":MAX_REQUEST,"output_tokens":8192,"deadline_ms":60000,"inflight":INFLIGHT,"ttl_seconds":TTL}
                }))
            }
            Request::Admit {
                id,
                scope,
                alias,
                call,
            } => {
                if !scope.allowed() {
                    return Err("route_denied");
                }
                let expires = self.expires(&id).ok_or("expired_id")?;
                let hash = digest(&call)?;
                {
                    let entries = self.entries.lock().await;
                    if let Some(receipt) = self.duplicate(&entries, &id, &scope, &alias, &hash)? {
                        return Ok(receipt);
                    }
                }
                if self.paused() {
                    return Err("admission_paused");
                }
                let creds = self.credentials.clone();
                let agent = scope.agent().to_owned();
                let purpose = scope.purpose().to_owned();
                let route = alias.clone();
                let profile =
                    tokio::task::spawn_blocking(move || creds.resolve(&route, &agent, &purpose))
                        .await
                        .map_err(|_| "route_unavailable")?
                        .map_err(|err| match err {
                            catalog::ResolveError::Denied => "route_denied",
                            catalog::ResolveError::Unavailable(_) => "route_unavailable",
                        })?;
                call.body(&profile.model)?;
                if call.max_output_tokens > profile.context_tokens {
                    return Err("unsupported_request");
                }
                let mut entries = self.entries.lock().await;
                entries.retain(|_, e| e.expires > self.started.elapsed().as_secs() || e.active());
                if let Some(receipt) = self.duplicate(&entries, &id, &scope, &alias, &hash)? {
                    return Ok(receipt);
                }
                if self.paused() {
                    return Err("admission_paused");
                }
                if self.started.elapsed().as_secs() >= expires {
                    return Err("expired_id");
                }
                if entries.len() >= MAX_RECEIPTS {
                    let oldest = entries
                        .iter()
                        .filter_map(|(id, e)| e.settled_at.map(|at| (at, id)))
                        .min_by_key(|(at, _)| *at)
                        .map(|(_, id)| id.clone())
                        .ok_or("saturated")?;
                    entries.remove(&oldest);
                }
                let entry = Entry {
                    scope,
                    admitted_at: jiff::Timestamp::now().to_string(),
                    settled_at: None,
                    digest: hash,
                    binding: Uuid::new_v4(),
                    expires,
                    profile: Arc::new(profile),
                    attempt: None,
                    outcome: Outcome::new("admitted"),
                    cancel: CancellationToken::new(),
                };
                let result = entry.receipt(&id);
                entries.insert(id, entry);
                Ok(result)
            }
            Request::Cancel { id, scope, binding } | Request::Receipt { id, scope, binding } => {
                let mut entries = self.entries.lock().await;
                if !entries.contains_key(&id) {
                    return self.recovered_receipt(&id, &scope, binding, None);
                }
                let entry = lookup(
                    &mut entries,
                    &id,
                    &scope,
                    binding,
                    self.started.elapsed().as_secs(),
                )?;
                if cancelling {
                    entry.cancel.cancel();
                    if entry.outcome.state == "admitted" {
                        entry.outcome = Outcome::new("cancelled");
                        return self.settle(&id, entries).await;
                    }
                }
                Ok(entry.receipt(&id))
            }
            Request::Invoke {
                id,
                scope,
                binding,
                call,
            } => {
                let hash = digest(&call)?;
                let mut entries = self.entries.lock().await;
                if !entries.contains_key(&id) {
                    return self.recovered_receipt(&id, &scope, binding, Some(&hash));
                }
                let entry = lookup(
                    &mut entries,
                    &id,
                    &scope,
                    binding,
                    self.started.elapsed().as_secs(),
                )?;
                if entry.digest != hash {
                    return Err("id_conflict");
                }
                if entry.outcome.state != "admitted" {
                    return Ok(entry.receipt(&id));
                }
                if self.paused() {
                    entry.outcome = Outcome::new("admission_paused");
                    return self.settle(&id, entries).await;
                }
                let permit = self
                    .calls
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "saturated")?;
                let profile = entry.profile.clone();
                let cancel = entry.cancel.clone();
                let body = call.body(&profile.model)?;
                entry.outcome = Outcome::new("leasing");
                drop(entries);
                let creds = self.credentials.clone();
                let p = profile.clone();
                let deadline =
                    tokio::time::Instant::now() + Duration::from_millis(call.deadline_ms);
                // A timed-out database acquisition still occupies its bounded slot until
                // the blocking closure exits. It can never submit an HTTP request.
                let attempt = Uuid::new_v4();
                let lease = tokio::task::spawn_blocking(move || {
                    creds.lease(&p, attempt).map(|key| (key, permit))
                });
                let mut byte = [0];
                let acquired = tokio::select! {biased;
                    ()=cancel.cancelled()=>Err("cancelled"),
                    _=r.read(&mut byte)=>Err("consumer_lost"),
                    ()=tokio::time::sleep_until(deadline)=>Err("deadline"),
                    lease=lease=>lease.ok().and_then(Result::ok).ok_or("credential_denied"),
                };
                let mut entries = self.entries.lock().await;
                let entry = entries.get_mut(&id).ok_or("expired_id")?;
                let admitted = acquired.and_then(|lease| {
                    if cancel.is_cancelled() {
                        Err("cancelled")
                    } else if self.paused() {
                        Err("admission_paused")
                    } else if self.started.elapsed().as_secs() >= entry.expires
                        || tokio::time::Instant::now() >= deadline
                    {
                        Err("deadline")
                    } else {
                        Ok(lease)
                    }
                });
                let (key, permit) = match admitted {
                    Ok(lease) => lease,
                    Err(state) => {
                        entry.outcome = Outcome::new(state);
                        return self.settle(&id, entries).await;
                    }
                };
                let request = self
                    .client
                    .post(&self.endpoint)
                    .bearer_auth(&*key)
                    .json(&body);
                drop(key);
                entry.attempt = Some(attempt);
                entry.outcome = Outcome::new("running");
                drop(entries);
                let mut b = [0u8; 1];
                let rates = (
                    profile.prompt_micros_per_mtok,
                    profile.completion_micros_per_mtok,
                );
                let policy = upstream::ResponsePolicy {
                    model: &profile.model,
                    rates,
                    cached_prompt_rate: profile.cached_prompt_micros_per_mtok,
                    allow_reasoning: call.reasoning.is_some(),
                };
                let mut end = tokio::select! {biased;
                    ()=cancel.cancelled()=>Outcome::new("cancelled"),
                    _=r.read(&mut b)=>Outcome::unknown("consumer_lost"),
                    ()=tokio::time::sleep_until(deadline)=>Outcome::unknown("deadline"),
                    end=upstream::run(request,call.stream,policy,w)=>end
                };
                let mut entries = self.entries.lock().await;
                let entry = entries.get_mut(&id).ok_or("expired_id")?;
                let output = end.output_frame.take();
                end.delivery = output.as_ref().map(|_| "pending");
                entry.outcome = end;
                let Some(output) = output else {
                    // A closed provider socket must free its slot before ledger I/O.
                    drop(permit);
                    return self.settle(&id, entries).await;
                };
                // Deliver the output frame and release the concurrency slot
                // before any disk ledger I/O so lock contention can never stall
                // frame delivery, cancellation, or active-slot drain.
                drop(entries);
                let delivered = tokio::select! {biased;
                    ()=cancel.cancelled()=>false,
                    _=r.read(&mut b)=>false,
                    ()=tokio::time::sleep_until(deadline)=>false,
                    sent=frame(w,&output)=>sent.is_ok()
                };
                let mut entries = self.entries.lock().await;
                let entry = entries.get_mut(&id).ok_or("expired_id")?;
                entry.outcome.delivery = Some(if delivered { "written" } else { "interrupted" });
                drop(permit);
                self.settle(&id, entries).await
            }
        }
    }
}

fn lookup<'a>(
    entries: &'a mut HashMap<String, Entry>,
    id: &str,
    scope: &Scope,
    binding: Uuid,
    current: u64,
) -> Result<&'a mut Entry, &'static str> {
    entries
        .get_mut(id)
        .filter(|e| {
            scope.allowed()
                && e.scope == *scope
                && e.binding == binding
                && (e.expires > current || e.active())
        })
        .ok_or("binding_denied")
}
