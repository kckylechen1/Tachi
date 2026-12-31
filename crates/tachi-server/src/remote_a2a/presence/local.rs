//! Only the operator gateway can translate a local project key into a pinned
//! destination. The MCP process never opens an enrollment file or private key.
use super::{pull_presence, GatewayConfig, Observation, MAX_BYTES};
use serde_json::{json, Value};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

const SOCKET: &str = "presence.sock";
const BUDGET: Duration = Duration::from_secs(3);

fn operator(stream: &UnixStream) -> bool {
    // Same operator as the trusted local daemon. Worker isolation is a
    // separate deployment requirement, not something this check provides.
    stream
        .peer_cred()
        .is_ok_and(|c| c.uid() == unsafe { libc::geteuid() })
}

/// Called with the gateway supervisor lock held in a private operator home.
pub(in crate::remote_a2a) async fn listen(config: Arc<GatewayConfig>) -> io::Result<JoinSet<()>> {
    let mut service = JoinSet::new();
    if config.peers.iter().all(|p| p.presence_import.is_empty()) {
        return Ok(service);
    }
    let path = config.canonical_home.join(SOCKET);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket()
            || meta.uid() != unsafe { libc::geteuid() }
            || !matches!(UnixStream::connect(&path).await, Err(e) if e.kind() == io::ErrorKind::ConnectionRefused)
        {
            return Err(io::ErrorKind::AddrInUse.into());
        }
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    service.spawn(async move {
        let mut requests = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = requests.join_next(), if !requests.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) if requests.len() < 4 && operator(&stream) => {
                        let config = config.clone();
                        requests.spawn(async move {
                            let _ = timeout(BUDGET, answer(stream, &config)).await;
                        });
                    }
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        }
    });
    Ok(service)
}

async fn answer(mut stream: UnixStream, config: &Arc<GatewayConfig>) -> Option<()> {
    let mut key = String::new();
    (&mut stream)
        .take(257)
        .read_to_string(&mut key)
        .await
        .ok()?;
    if key.len() > 256 || !crate::path_utils::is_canonical_project_identity(&key) {
        return None;
    }
    let snapshot = pull_presence(config, None, &key).await.ok()?;
    let bytes = serde_json::to_vec(&snapshot).ok()?;
    stream.write_all(&bytes).await.ok()
}

// Explicit null denotes an unmapped project. A failed query has no frame.
async fn query(path: &Path, project: &str) -> io::Result<Option<Observation>> {
    let mut stream = UnixStream::connect(path).await?;
    if !operator(&stream) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.write_all(project.as_bytes()).await?;
    stream.shutdown().await?;
    let mut bytes = Vec::new();
    stream
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) async fn observation(
    server: &crate::MemoryServer,
    project: Option<&str>,
) -> Option<Value> {
    use crate::claims_ops::project_ownership::LocalProject;
    use crate::peer_ops::PeerPublicationRead;
    let path = server.tachi_home_dir().join(SOCKET);
    if !std::fs::symlink_metadata(&path)
        .ok()?
        .file_type()
        .is_socket()
    {
        return None;
    }
    let local = LocalProject::capture(server)?;
    if project.is_some_and(|p| p != local.project) || !PeerPublicationRead::current(server, &local)
    {
        return None;
    }
    let snapshot = match timeout(BUDGET, query(&path, &local.project)).await {
        Ok(Ok(value)) => Some(value?),
        _ => None,
    };
    if LocalProject::capture(server).as_ref() != Some(&local)
        || !PeerPublicationRead::current(server, &local)
    {
        return None;
    }
    Some(
        snapshot
            .filter(|s| s.local_project == local.project)
            .and_then(Observation::render)
            .unwrap_or_else(|| json!({"advisory":true,"status":"unknown"})),
    )
}
