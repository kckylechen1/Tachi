//! One non-cacheable advisory snapshot. The gateway attests what it saw,
//! not the authority or identity proof of any individual claim holder.
use super::admission::Connection;
use super::config::{identifier, public_key_digest, GatewayConfig, Peer};
use super::transport;
use crate::claims_ops::project_ownership::LocalProject;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::STANDARD, Engine};
use jiff::{SignedDuration, Timestamp};
use memcore::db::session_claims::{list_current_project_work_claims_bounded, WorkClaim};
use rusqlite::OpenFlags;
use rustls::crypto::{ring, verify_tls13_signature};
use rustls::internal::msgs::codec::Codec;
use rustls::pki_types::CertificateDer;
use rustls::DigitallySignedStruct;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};

#[cfg(unix)]
pub(super) mod local;

const SCHEMA: &str = "tachi.presence_sync/v1";
const DOMAIN: &[u8] = b"Tachi\0tachi.presence_sync/v1\0mtls-peer/v1\0";
const MAX_ROWS: usize = 32;
const MAX_BYTES: usize = 32 * 1024;
const TTL: SignedDuration = SignedDuration::from_secs(30);
const SKEW: SignedDuration = SignedDuration::from_secs(5);
const HEARTBEAT_TTL: SignedDuration = SignedDuration::from_mins(5);
const UNAVAILABLE: &str = "remote presence unavailable";

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Gateway {
    agent_identity_id: String,
    host_id: String,
    public_key_sha256: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Challenge {
    schema_version: String,
    trust_domain: String,
    source: Gateway,
    recipient: Gateway,
    canonical_project: String,
    nonce: String,
}

fn challenge(
    config: &GatewayConfig,
    peer: &Peer,
    project: &str,
    importing: bool,
) -> Option<Challenge> {
    let local = Gateway {
        agent_identity_id: config.agent_identity_id.clone(),
        host_id: config.host_id.clone(),
        public_key_sha256: public_key_digest(config.certificates().ok()?.first()?).ok()?,
    };
    let remote = Gateway {
        agent_identity_id: peer.agent_identity_id.clone(),
        host_id: peer.host_id.clone(),
        public_key_sha256: peer.public_key_sha256.clone(),
    };
    let (source, recipient) = if importing {
        (remote, local)
    } else {
        (local, remote)
    };
    Some(Challenge {
        schema_version: SCHEMA.into(),
        trust_domain: config.trust_domain.clone(),
        source,
        recipient,
        canonical_project: project.to_owned(),
        nonce: uuid::Uuid::new_v4().to_string(),
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    claim_id: String,
    agent_identity_id: String,
    branch: Option<String>,
    expected_head: Option<String>,
    mode: String,
    state: String,
    heartbeat_at: Timestamp,
    lease_expires_at: Timestamp,
}

fn branch_allowed(branch: &str) -> bool {
    identifier(branch)
        && !branch.starts_with('/')
        && !branch.contains("..")
        && !branch.contains(':')
        && branch.len() <= 128
}

fn full_head(head: &str) -> bool {
    matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Claim {
    fn project(row: WorkClaim, now: Timestamp) -> Option<Self> {
        let claim = Self {
            claim_id: row.claim_id,
            agent_identity_id: row.agent_identity_id?,
            branch: branch_allowed(&row.branch).then_some(row.branch),
            expected_head: row.expected_head.filter(|head| full_head(head)),
            mode: row.mode?.as_str().into(),
            state: row.state.as_str().into(),
            heartbeat_at: memcore::time_compat::parse_rfc3339_strict(&row.heartbeat_at)?,
            lease_expires_at: memcore::time_compat::parse_rfc3339_strict(&row.lease_expires_at?)?,
        };
        claim.valid(now).then_some(claim)
    }

    fn valid(&self, now: Timestamp) -> bool {
        identifier(&self.claim_id)
            && self.claim_id.len() <= 128
            && !self.claim_id.contains('/')
            && crate::session_identity::valid_agent_identity_assertion(&self.agent_identity_id)
            && identifier(&self.agent_identity_id)
            && self.branch.as_deref().is_none_or(branch_allowed)
            && self.expected_head.as_deref().is_none_or(full_head)
            && self.state == "active"
            && matches!(self.mode.as_str(), "read_only" | "writable")
            && self.heartbeat_at <= now + SKEW
            && self.heartbeat_at > now - HEARTBEAT_TTL
            && self.lease_expires_at > now
            && self.lease_expires_at > self.heartbeat_at
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    challenge: Challenge,
    issued_at: Timestamp,
    expires_at: Timestamp,
    truncated: bool,
    claims: Vec<Claim>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    snapshot: Snapshot,
    signature: String,
}

impl Snapshot {
    fn deadline(issued: Timestamp, claims: &[Claim]) -> Timestamp {
        claims.iter().fold(issued + TTL, |until, row| {
            until
                .min(row.lease_expires_at)
                .min(row.heartbeat_at + HEARTBEAT_TTL)
        })
    }

    fn message(&self) -> Option<Vec<u8>> {
        let mut bytes = DOMAIN.to_vec();
        serde_json::to_writer(&mut bytes, self).ok()?;
        Some(bytes)
    }

    fn sign(self, config: &GatewayConfig) -> Option<Vec<u8>> {
        let key = ring::sign::any_supported_type(&config.key().ok()?).ok()?;
        let algorithms = ring::default_provider().signature_verification_algorithms;
        let signer = key.choose_scheme(&algorithms.supported_schemes())?;
        let signature = signer.sign(&self.message()?).ok()?;
        // TLS DigitallySigned encoding, parsed and verified by rustls.
        let mut wire = signer.scheme().get_encoding();
        u16::try_from(signature.len()).ok()?.encode(&mut wire);
        wire.extend(signature);
        let body = serde_json::to_vec(&Signed {
            snapshot: self,
            signature: STANDARD.encode(wire),
        })
        .ok()?;
        (body.len() <= MAX_BYTES).then_some(body)
    }

    fn current(&self, now: Timestamp) -> bool {
        if self.challenge.schema_version != SCHEMA
            || !identifier(&self.challenge.source.host_id)
            || !crate::session_identity::valid_agent_identity_assertion(
                &self.challenge.source.agent_identity_id,
            )
            || !crate::path_utils::is_canonical_project_identity(&self.challenge.canonical_project)
            || self.issued_at > now + SKEW
            || self.issued_at <= now - TTL
            || self.expires_at <= now
            || self.claims.len() > MAX_ROWS
            || !self
                .claims
                .windows(2)
                .all(|w| w[0].claim_id < w[1].claim_id)
            || !self
                .claims
                .iter()
                .all(|c| c.valid(now) && c.valid(self.issued_at))
            || self.expires_at != Self::deadline(self.issued_at, &self.claims)
        {
            return false;
        }
        true
    }

    fn accept(self, expected: &Challenge, now: Timestamp) -> Option<Self> {
        (self.challenge == *expected && self.current(now)).then_some(self)
    }
}

// Private gateway-to-daemon frame. The MCP projection is rebuilt from the
// closed schema so that enrollment material never becomes a tool result.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    local_project: String,
    snapshot: Snapshot,
}

impl Observation {
    pub(super) fn render(self, now: Timestamp) -> Option<Value> {
        let row = self.snapshot;
        if !row.current(now) {
            return None;
        }
        let source = row.challenge.source;
        Some(json!({
            "schema_version": SCHEMA, "advisory": true, "status":"observed",
            "source": {"agent_identity_id": source.agent_identity_id, "host_id": source.host_id},
            "canonical_project": row.challenge.canonical_project, "local_project": self.local_project,
            "issued_at": row.issued_at, "expires_at": row.expires_at,
            "truncated": row.truncated, "claims": row.claims
        }))
    }
}

/// Keep the typed response until local board assembly has finished. Both
/// the reader's admission and the remote lease can expire during that read.
pub(crate) struct PendingObservation {
    local: LocalProject,
    snapshot: Option<Observation>,
}

impl PendingObservation {
    pub(crate) fn render(self, server: &crate::MemoryServer) -> Option<Value> {
        if LocalProject::capture(server).as_ref() != Some(&self.local)
            || !crate::peer_ops::PeerPublicationRead::current(server, &self.local)
        {
            return None;
        }
        Some(
            self.snapshot
                .filter(|s| s.local_project == self.local.project)
                .and_then(|s| s.render(Timestamp::now()))
                .unwrap_or_else(|| json!({"advisory":true,"status":"unknown"})),
        )
    }
}

// Neither the CLI nor the HTTP handler may create a missing store or migrate
// an old one. Both ledgers must answer, including on a dual-store installation.
fn checked_origin(config: &GatewayConfig, peer: &Peer) -> Option<rusqlite::Connection> {
    let open = |path: &Path| {
        let db = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .ok()?;
        db.busy_timeout(Duration::from_millis(250)).ok()?;
        if memcore::db::migrations::read_schema_version(&db).ok()?
            != memcore::db::migrations::EXPECTED_SCHEMA_VERSION
        {
            return None;
        }
        let evidence = format!("attestation:mtls-peer:{}", peer.public_key_sha256);
        let revoked =
            memcore::verified_mtls_key_is_revoked(&db, &config.issuer_id, &evidence).ok()?;
        (!revoked).then_some(db)
    };
    let authority = open(&config.canonical_home.join("global.db"))?;
    match config.canonical_origin_db.as_deref() {
        Some(origin) => open(origin),
        None => Some(authority),
    }
}

fn export(connection: &Connection, request: Challenge) -> Option<Vec<u8>> {
    connection.current().ok()?;
    let (config, peer) = (&connection.config, &connection.peer);
    if !peer.presence_export.contains(&request.canonical_project) {
        return None;
    }
    let mut expected = challenge(config, peer, &request.canonical_project, false)?;
    let nonce = uuid::Uuid::parse_str(&request.nonce).ok()?;
    if nonce.get_version_num() != 4 {
        return None;
    }
    expected.nonce = nonce.to_string();
    if request != expected {
        return None;
    }
    let db = checked_origin(config, peer)?;
    let now = Timestamp::now();
    let rows = list_current_project_work_claims_bounded(
        &db,
        &request.canonical_project,
        &now.to_string(),
        None,
        MAX_ROWS + 1,
    )
    .ok()?;
    let total = rows.len();
    let claims: Vec<_> = rows
        .into_iter()
        .filter_map(|row| Claim::project(row, now))
        .take(MAX_ROWS)
        .collect();
    let body = Snapshot {
        challenge: request,
        issued_at: now,
        expires_at: Snapshot::deadline(now, &claims),
        truncated: total > claims.len(),
        claims,
    }
    .sign(config)?;
    checked_origin(config, peer)?;
    connection.current().ok()?;
    Some(body)
}

pub(super) async fn handle(
    State(connection): State<Arc<Connection>>,
    request: Request,
) -> Response {
    if connection.peer.presence_export.is_empty()
        || request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            != Some("application/json")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(Ok(bytes)) =
        tokio::time::timeout(Duration::from_secs(5), to_bytes(request.into_body(), 4096)).await
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(query) = serde_json::from_slice(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match tokio::task::spawn_blocking(move || export(&connection, query)).await {
        Ok(Some(body)) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        _ => StatusCode::FORBIDDEN.into_response(),
    }
}

// SQLite may wait for a writer in either ledger. Never block the gateway's
// transport workers while resolving the current retirement status.
async fn check_peer(config: &Arc<GatewayConfig>, peer: &Peer) -> Result<(), &'static str> {
    let config = config.clone();
    let peer = peer.clone();
    tokio::task::spawn_blocking(move || checked_origin(&config, &peer).map(drop))
        .await
        .ok()
        .flatten()
        .ok_or(UNAVAILABLE)
}

pub(super) async fn pull_presence(
    config: &Arc<GatewayConfig>,
    agent: Option<&str>,
    local_project: &str,
) -> Result<Option<Observation>, &'static str> {
    let Some((peer, project)) = config
        .peers
        .iter()
        .filter(|p| agent.is_none_or(|id| id == p.agent_identity_id))
        .find_map(|p| {
            p.presence_import
                .iter()
                .find(|g| g.local_project == local_project)
                .map(|g| (p, g.remote_project.as_str()))
        })
    else {
        return Ok(None);
    };
    let client = transport::pinned_client(config, peer).map_err(|_| UNAVAILABLE)?;
    check_peer(config, peer).await?;
    transport::probe_with_client(config, peer, &client)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let query = challenge(config, peer, project, true).ok_or(UNAVAILABLE)?;
    let endpoint = url::Url::parse(peer.endpoint.as_deref().ok_or(UNAVAILABLE)?)
        .and_then(|url| url.join("/presence"))
        .map_err(|_| UNAVAILABLE)?;
    check_peer(config, peer).await?;
    let mut response = client
        .post(endpoint)
        .json(&query)
        .send()
        .await
        .map_err(|_| UNAVAILABLE)?;
    if response.status() != StatusCode::OK {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err(UNAVAILABLE);
        }
        bytes.extend_from_slice(&chunk);
    }
    let cert = CertificateDer::from(
        response
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(|tls| tls.peer_certificate())
            .ok_or(UNAVAILABLE)?,
    );
    let signed: Signed = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
    let signature = STANDARD.decode(signed.signature).map_err(|_| UNAVAILABLE)?;
    let dss = DigitallySignedStruct::read_bytes(&signature).map_err(|_| UNAVAILABLE)?;
    verify_tls13_signature(
        &signed.snapshot.message().ok_or(UNAVAILABLE)?,
        &cert,
        &dss,
        &ring::default_provider().signature_verification_algorithms,
    )
    .map_err(|_| UNAVAILABLE)?;
    check_peer(config, peer).await?;
    let snapshot = signed
        .snapshot
        .accept(&query, Timestamp::now())
        .ok_or(UNAVAILABLE)?;
    Ok(Some(Observation {
        local_project: local_project.to_owned(),
        snapshot,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advisory_rejects_replay_misrouting_expiry_and_unsafe_claims() {
        let now = Timestamp::now();
        let query = json!({
            "schema_version": SCHEMA, "trust_domain":"crew", "canonical_project":"project",
            "source":{"agent_identity_id":"gateway", "host_id":"mac", "public_key_sha256":"a".repeat(64)},
            "recipient":{"agent_identity_id":"reader", "host_id":"linux", "public_key_sha256":"b".repeat(64)},
            "nonce":uuid::Uuid::new_v4().to_string()
        });
        let expected = serde_json::from_value(query.clone()).unwrap();
        let snapshot = json!({
            "challenge":query, "issued_at":now, "expires_at":now + TTL, "truncated":false,
            "claims":[{"agent_identity_id":"owner", "claim_id":"claim-1", "mode":"writable",
                    "branch":"feature/1171", "expected_head":"c".repeat(40), "state":"active",
                    "heartbeat_at":now, "lease_expires_at":now + SignedDuration::from_mins(2)}]
        });
        let read = |value: Value, at| {
            let snapshot = serde_json::from_value::<Snapshot>(value)
                .ok()?
                .accept(&expected, at)?;
            Observation {
                local_project: "local".into(),
                snapshot,
            }
            .render(at)
        };
        let advisory = read(snapshot.clone(), now).unwrap();
        assert_eq!(advisory["claims"][0]["agent_identity_id"], "owner");
        assert_eq!(advisory["source"]["agent_identity_id"], "gateway");
        assert!(advisory["source"].get("public_key_sha256").is_none());
        assert!(read(snapshot.clone(), now + TTL).is_none());
        for (field, instant) in [
            ("heartbeat_at", now - HEARTBEAT_TTL + SKEW),
            ("lease_expires_at", now + SKEW),
        ] {
            let mut near_expiry = snapshot.clone();
            near_expiry["claims"][0][field] = json!(instant);
            assert!(read(near_expiry.clone(), now).is_none());
            near_expiry["expires_at"] = json!(now + SKEW);
            assert!(read(near_expiry.clone(), now).is_some());
            // Valid on receipt, expired when the local publication is ready.
            let received = serde_json::from_value::<Snapshot>(near_expiry.clone())
                .unwrap()
                .accept(&expected, now)
                .unwrap();
            let delayed = Observation {
                local_project: "local".into(),
                snapshot: received,
            };
            assert!(delayed.render(now + SKEW).is_none());
            assert!(read(near_expiry, now + SKEW).is_none());
        }
        let mut repeated = snapshot.clone();
        repeated["claims"] = json!([snapshot["claims"][0], snapshot["claims"][0]]);
        assert!(read(repeated, now).is_none());
        for (path, replacement) in [
            ("/challenge/nonce", json!(uuid::Uuid::new_v4().to_string())),
            ("/challenge/canonical_project", json!("other")),
            ("/challenge/trust_domain", json!("other")),
            ("/challenge/source/agent_identity_id", json!("impostor")),
            (
                "/challenge/recipient/public_key_sha256",
                json!("d".repeat(64)),
            ),
            ("/challenge/recipient/host_id", json!("wrong-host")),
            (
                "/claims/0/heartbeat_at",
                json!(now - SignedDuration::from_mins(6)),
            ),
            ("/claims/0/lease_expires_at", json!(now)),
            (
                "/claims/0/branch",
                json!("feat/ghp_123456789012345678901234"),
            ),
            ("/claims/0/state", json!("released")),
        ] {
            let mut invalid = snapshot.clone();
            *invalid.pointer_mut(path).unwrap() = replacement;
            assert!(read(invalid, now).is_none(), "{path}");
        }
    }

    #[test]
    fn either_ledger_can_retire_the_key_and_missing_ledger_is_not_created() {
        let home = tempfile::tempdir().unwrap();
        let mut config: GatewayConfig = serde_json::from_value(json!({
            "schema_version":"tachi.remote_gateway.v1", "agent_identity_id":"gateway",
            "host_id":"mac", "issuer_id":"issuer", "trust_domain":"crew", "home":home.path(),
            "bind":"127.0.0.1:443", "private_key":"unused", "certificate":"unused", "peer_ca":"unused",
            "peers":[{"agent_identity_id":"reader","host_id":"linux","public_key_sha256":"a".repeat(64)}]
        })).unwrap();
        config.canonical_home = home.path().canonicalize().unwrap();
        let origin = config.canonical_home.join("origin.db");
        config.canonical_origin_db = Some(origin.clone());
        let current = || checked_origin(&config, &config.peers[0]).is_some();
        let create = |path| {
            let db = rusqlite::Connection::open(path).unwrap();
            db.pragma_update(
                None,
                "user_version",
                memcore::db::migrations::EXPECTED_SCHEMA_VERSION,
            )
            .unwrap();
            db.execute_batch("CREATE TABLE identity_admission_verification_receipts(admission_id,issuer_id,verification_method,evidence_ref);
                              CREATE TABLE identity_admission_verification_revocations(admission_id);").unwrap();
            db.execute(
                "INSERT INTO identity_admission_verification_receipts VALUES(1,'issuer',?1,?2)",
                rusqlite::params![
                    memcore::VERIFIED_ADMISSION_MTLS_METHOD,
                    format!("attestation:mtls-peer:{}", "a".repeat(64))
                ],
            )
            .unwrap();
            db
        };
        let authority = create(config.canonical_home.join("global.db"));
        assert!(!current());
        assert!(!origin.exists());
        let claims = create(origin);
        assert!(current());
        for db in [claims, authority] {
            db.execute_batch("INSERT INTO identity_admission_verification_revocations VALUES(1)")
                .unwrap();
            assert!(!current());
            db.execute_batch("DELETE FROM identity_admission_verification_revocations")
                .unwrap();
            assert!(current());
        }
    }
}
