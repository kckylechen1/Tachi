//! Opt-in local inference transport. The daemon owns its listener and the Vault session.
use super::broker_inference_catalog::{self as catalog, InferenceProfile};
use crate::server_state::MemoryServer;
use crate::vault_crypto::ZeroizingString;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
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
    digest: [u8; 32],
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

    fn duplicate(&self, id: &str, scope: &Scope, digest: &[u8; 32]) -> Result<Value, &'static str> {
        if self.scope != *scope {
            return Err("scope_denied");
        }
        if self.digest != *digest {
            return Err("id_conflict");
        }
        Ok(self.receipt(id))
    }
    fn receipt(&self, id: &str) -> Value {
        json!({"v":1,"id":id,"binding":self.binding,"alias":self.profile.alias,"recipient":"api.openai.com","model":self.profile.model,
            "alias_revision":self.profile.alias_revision,"deployment_revision":self.profile.deployment_revision,
            "pricing":{"revision":self.profile.pricing_revision,"context_tokens":self.profile.context_tokens,"prompt_micros_per_mtok":self.profile.prompt_micros_per_mtok,"completion_micros_per_mtok":self.profile.completion_micros_per_mtok},
            "attempt":self.attempt,"state":self.outcome.state,"detail":self.outcome.detail,"retry_after_secs":self.outcome.retry_after_secs,
            "served_model":self.outcome.served_model,"usage":self.outcome.usage,"provider_state":self.outcome.provider_state,"delivery":self.outcome.delivery})
    }
}
struct Broker {
    epoch: Uuid,
    started: Instant,
    entries: Mutex<HashMap<String, Entry>>,
    calls: Arc<Semaphore>,
    credentials: Arc<dyn Credentials>,
    client: reqwest::Client,
    endpoint: String,
    pause: PathBuf,
    stop: CancellationToken,
}
fn digest(call: &Call) -> Result<[u8; 32], &'static str> {
    let mut canonical = serde_json::to_value(call).map_err(|_| "invalid_call")?;
    canonical.sort_all_objects();
    Ok(Sha256::digest(serde_json::to_vec(&canonical).map_err(|_| "invalid_call")?).into())
}
fn uid() -> u32 {
    // SAFETY: geteuid has no arguments, memory accesses, or preconditions.
    unsafe { libc::geteuid() }
}

struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl Drop for SocketFile {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.dev() == self.dev && m.ino() == self.ino && m.file_type().is_socket())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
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
    if !m.is_dir() || m.uid() != uid() || m.mode() & 0o077 != 0 {
        return Err("Inference directory requires owner-only access.".into());
    }
    let path = dir.join("v1.sock");
    let listener = UnixListener::bind(&path)?;
    let m = fs::symlink_metadata(&path)?;
    let file = SocketFile {
        path: path.clone(),
        dev: m.dev(),
        ino: m.ino(),
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let broker = Arc::new(Broker {
        epoch: Uuid::new_v4(),
        started: Instant::now(),
        entries: Mutex::default(),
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
                ()=stop.cancelled()=>break,
                Some(_)=jobs.join_next(), if !jobs.is_empty()=>{},
                accepted=listener.accept()=>match accepted {
                    Ok((s,_)) if jobs.len()<CONNECTIONS && s.peer_cred().is_ok_and(|c|c.uid()==uid())=>{
                        let broker=broker.clone();jobs.spawn(async move {broker.connection(s).await;});
                    },
                    Ok(_)=>{},
                    Err(_)=>break,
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
        match request {
            Request::Hello {} => {
                let entries = self.entries.lock().await;
                let active = entries.values().filter(|e| e.active()).count();
                drop(entries);
                let creds = self.credentials.clone();
                let routes = tokio::task::spawn_blocking(move || creds.routes())
                    .await
                    .unwrap_or_default();
                Ok(json!({
                    "v":1, "epoch":self.epoch,"tick":self.started.elapsed().as_secs(),
                    "paused":self.paused(),"active":active,"alias":catalog::ALIAS,"routes":routes,"wire":"responses",
                    "capabilities":["text","function_tools","stream","cancel","uncapped_calls"],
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
                if let Some(existing) = self.entries.lock().await.get(&id) {
                    return existing.duplicate(&id, &scope, &hash);
                }
                if self.paused() {
                    return Err("admission_paused");
                }
                let creds = self.credentials.clone();
                let agent = scope.agent().to_owned();
                let purpose = scope.purpose().to_owned();
                let profile =
                    tokio::task::spawn_blocking(move || creds.resolve(&alias, &agent, &purpose))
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
                if let Some(existing) = entries.get(&id) {
                    return existing.duplicate(&id, &scope, &hash);
                }
                if self.paused() {
                    return Err("admission_paused");
                }
                if self.started.elapsed().as_secs() >= expires {
                    return Err("expired_id");
                }
                if entries.len() >= MAX_RECEIPTS {
                    return Err("saturated");
                }
                let entry = Entry {
                    scope,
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
            Request::Cancel { id, scope, binding } => {
                let mut entries = self.entries.lock().await;
                let entry = lookup(
                    &mut entries,
                    &id,
                    &scope,
                    binding,
                    self.started.elapsed().as_secs(),
                )?;
                entry.cancel.cancel();
                if entry.outcome.state == "admitted" {
                    entry.outcome = Outcome::new("cancelled");
                }
                Ok(entry.receipt(&id))
            }
            Request::Receipt { id, scope, binding } => {
                let mut entries = self.entries.lock().await;
                Ok(lookup(
                    &mut entries,
                    &id,
                    &scope,
                    binding,
                    self.started.elapsed().as_secs(),
                )?
                .receipt(&id))
            }
            Request::Invoke {
                id,
                scope,
                binding,
                call,
            } => {
                let hash = digest(&call)?;
                let mut entries = self.entries.lock().await;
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
                    return Ok(entry.receipt(&id));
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
                let (key, _permit) = match admitted {
                    Ok(lease) => lease,
                    Err(state) => {
                        entry.outcome = Outcome::new(state);
                        return Ok(entry.receipt(&id));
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
                let mut end = tokio::select! {biased;
                    ()=cancel.cancelled()=>Outcome::new("cancelled"),
                    _=r.read(&mut b)=>Outcome::unknown("consumer_lost"),
                    ()=tokio::time::sleep_until(deadline)=>Outcome::unknown("deadline"),
                    end=upstream::run(request,call.stream,&profile.model,rates,w)=>end
                };
                let mut entries = self.entries.lock().await;
                let entry = entries.get_mut(&id).ok_or("expired_id")?;
                let output = end.output_frame.take();
                end.delivery = output.as_ref().map(|_| "pending");
                entry.outcome = end;
                let Some(output) = output else {
                    return Ok(entry.receipt(&id));
                };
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
                Ok(entry.receipt(&id))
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
