//! Operator-owned egress. Workers cannot supply local authority or a transport.
use super::config::{read_operator_file, GatewayConfig, Peer};
use super::profile::{self, RemoteJob, DELEGATION, DELEGATION_V2, PROVENANCE, PROVENANCE_V2};
use super::transport;
use memcore::db::a2a::{
    self, A2aTransitionActor, RemoteSubmission, RemoteSubmissionAttempt, RemoteSubmissionBinding,
    RemoteSubmissionResult, RemoteTaskTarget, RemoteWorkspaceOperation, RemoteWorkspaceOutput,
    REMOTE_CLOCK_SKEW_TOLERANCE_SECS,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::error::Error;
use std::path::Path;
use tachi_bootstrap::cli::RemoteA2aAction;

fn outbound_project<'a>(peer: &'a Peer, target: &RemoteTaskTarget) -> Option<&'a str> {
    match target {
        RemoteTaskTarget::WorkspaceAgent {
            workspace_id,
            enrollment_revision,
            workspace_operation,
            ..
        } => peer
            .outbound_workspaces
            .iter()
            .find(|grant| {
                grant.workspace_id == *workspace_id
                    && grant.enrollment_revision == *enrollment_revision as u64
                    && grant.operations.contains(workspace_operation)
            })
            .map(|grant| grant.canonical_project.as_str()),
        git => {
            let (repository, _) = git.git()?;
            peer.outbound
                .iter()
                .find(|grant| {
                    grant.repository == repository
                        && grant.jobs.iter().any(|job| job.as_str() == git.job())
                })
                .map(|grant| grant.canonical_project.as_str())
        }
    }
}

fn binding(
    config: &GatewayConfig,
    job: &RemoteJob,
) -> Result<RemoteSubmissionBinding, Box<dyn Error>> {
    if job.sender != config.agent_identity_id || job.trust_domain != config.trust_domain {
        return Err("remote job does not match the operator's origin identity/domain".into());
    }
    let peer = peer(config, &job.recipient)?;
    let mut target = job.payload.target();
    // Keep the persisted v1 binding unchanged. The body digest binds the PR number.
    if let RemoteTaskTarget::VerifyPr { pull_request, .. } = &mut target {
        *pull_request = None;
    }
    let project = outbound_project(peer, &target).ok_or(if target.git().is_some() {
        "remote job has no current outbound repository/job grant"
    } else {
        "remote job has no current outbound workspace grant"
    })?;
    Ok(RemoteSubmissionBinding {
        issuer_id: config.issuer_id.clone(),
        canonical_project: project.to_owned(),
        destination: peer.agent_identity_id.clone(),
        destination_host_id: peer.host_id.clone(),
        destination_key_sha256: peer.public_key_sha256.clone(),
        endpoint: peer
            .endpoint
            .clone()
            .ok_or("remote destination endpoint unavailable")?,
        target,
        origin_claim_id: job.origin_claim.claim_id.clone(),
        origin_claim_version: job.origin_claim.transition_version as i64,
    })
}

fn peer<'a>(config: &'a GatewayConfig, id: &str) -> Result<&'a Peer, Box<dyn Error>> {
    config
        .peers
        .iter()
        .find(|peer| peer.agent_identity_id == id)
        .ok_or_else(|| "remote destination is no longer enrolled".into())
}

fn actor(
    server: &crate::MemoryServer,
    config: &GatewayConfig,
) -> Result<A2aTransitionActor, Box<dyn Error>> {
    crate::claims_ops::admit_agent_connection(
        server,
        Some(config.agent_identity_id.clone()),
        true,
    )?;
    let (Some(identity), connection_id, state) = server
        .work_claim_connection()
        .ok_or("origin admission unavailable")?
    else {
        return Err("origin admission unavailable".into());
    };
    if identity != config.agent_identity_id || state != "self_asserted" {
        return Err("origin admission does not match its operator".into());
    }
    Ok(A2aTransitionActor {
        agent_identity_id: identity,
        connection_id,
    })
}

fn read(
    server: &crate::MemoryServer,
    actor: &A2aTransitionActor,
    id: &str,
) -> Result<RemoteSubmission, Box<dyn Error>> {
    Ok(server.with_global_store(|store| {
        a2a::read_remote_submission(store.connection(), actor, id)
            .map_err(|error| error.to_string())
    })?)
}

fn request_bytes(submission: &RemoteSubmission, body: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    // The business bytes remain canonical and immutable. Transport correlation
    // is also stable, but is deliberately outside the business digest.
    let request = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"SendMessage\",\"params\":{{\"message\":{{\"messageId\":{id},\"role\":\"ROLE_USER\",\"parts\":[{{\"data\":{body}}}]}},\"configuration\":{{\"returnImmediately\":true,\"historyLength\":0}}}}}}",
        id = serde_json::to_string(&submission.submission_id)?,
    ).into_bytes();
    if request.len() > profile::MAX_REQUEST_BYTES {
        return Err("remote RPC exceeds 32 KiB".into());
    }
    Ok(request)
}

pub(super) async fn run(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    config: &GatewayConfig,
    action: &RemoteA2aAction,
) -> Result<(), Box<dyn Error>> {
    let actor = actor(server, config)?;
    let mut task_output = None;
    let result = match action {
        RemoteA2aAction::Submit {
            config: path,
            request,
            prepare_only,
        } => {
            let bytes = read_operator_file(request, true)
                .map_err(|_| "remote request file unavailable or unsafe")?;
            let job =
                profile::parse_job(&bytes).map_err(|_| "invalid closed remote job profile")?;
            let body = job
                .canonical_body()
                .map_err(|_| "remote job cannot be canonicalized")?;
            let bound = binding(config, &job)?;
            require_gateway_key(authority, &bound)?;
            // Account for RPC framing before creating a durable row.
            if body.len() + 512 > profile::MAX_REQUEST_BYTES {
                return Err("remote job leaves insufficient bounded RPC space".into());
            }
            let prepared = server.with_global_store(|store| {
                a2a::prepare_remote_submission(store.connection(), &actor, &bound, &body)
                    .map_err(|error| error.to_string())
            })?;
            if *prepare_only {
                prepared
            } else {
                resume(
                    server,
                    authority,
                    config,
                    path,
                    &actor,
                    &prepared.submission_id,
                )
                .await?
            }
        }
        RemoteA2aAction::Resume {
            config: path,
            submission,
        } => resume(server, authority, config, path, &actor, submission).await?,
        RemoteA2aAction::Status {
            config: path,
            submission,
            reconcile,
        } => {
            if *reconcile {
                let (submission, output) = reconcile_via_get_task(
                    server, authority, config, path, &actor, submission, true,
                )
                .await?;
                task_output = output;
                submission
            } else {
                read(server, &actor, submission)?
            }
        }
        RemoteA2aAction::Cancel {
            config: path,
            submission,
        } => cancel_via_rpc(server, authority, config, path, &actor, submission).await?,
        _ => unreachable!(),
    };
    let mut result = serde_json::to_value(result)?;
    if let Some((key, output)) = task_output {
        result[key] = output;
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn reload(path: &Path, original: &GatewayConfig) -> Result<GatewayConfig, Box<dyn Error>> {
    let config = GatewayConfig::load(path)
        .map_err(|_| "current remote operator configuration unavailable")?;
    if config.home != original.home
        || config.origin_database != original.origin_database
        || config.agent_identity_id != original.agent_identity_id
        || config.issuer_id != original.issuer_id
        || config.trust_domain != original.trust_domain
        || config.host_id != original.host_id
    {
        return Err(
            "origin configuration changed; submission remains on its original store and principal"
                .into(),
        );
    }
    Ok(config)
}

async fn resume(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    actor: &A2aTransitionActor,
    id: &str,
) -> Result<RemoteSubmission, Box<dyn Error>> {
    loop {
        let current = read(server, actor, id)?;
        if matches!(current.current_state.as_str(), "submitted" | "working")
            && current.remote_task_id.is_some()
        {
            return reconcile_via_get_task(server, authority, original, path, actor, id, false)
                .await
                .map(|(submission, _)| submission);
        }
        if !current.retry_allowed {
            return Ok(current);
        }
        let body = current
            .body
            .as_deref()
            .ok_or("frozen remote submission body unavailable")?;
        let job = profile::parse_job(body.as_bytes())
            .map_err(|_| "frozen remote submission profile is invalid")?;
        let config = reload(path, original)?;
        let bound = binding(&config, &job)?;
        require_gateway_key(authority, &bound)?;
        let attempt = server.with_global_store(|store| {
            a2a::reserve_remote_submission(
                store.connection(),
                actor,
                &bound,
                &config.trust_domain,
                id,
            )
            .map_err(|error| error.to_string())
        })?;
        let Some(attempt) = attempt else {
            return read(server, actor, id);
        };
        let outcome = send(server, authority, original, path, actor, &config, &attempt).await;
        let finished = server.with_global_store(|store| {
            a2a::finish_remote_submission(store.connection(), actor, &attempt, &outcome)
                .map_err(|error| error.to_string())
        })?;
        if !finished.retry_allowed {
            return Ok(finished);
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

fn unknown(error_class: &'static str, retry_allowed: bool) -> RemoteSubmissionResult {
    RemoteSubmissionResult::Unknown {
        error_class,
        retry_allowed,
    }
}

/// Answer of the gateway authority ledger about the destination key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayKeyCheck {
    Current,
    /// The ledger says the key is retired; asking again cannot change that.
    Revoked,
    /// The ledger could not be read. Nothing was sent, so a later resume may
    /// ask again instead of recording a permanent authority loss.
    Unavailable,
}

/// What the origin store established about the claim and key of an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OriginAuthority {
    Current,
    /// The claim, key or attempt no longer authorizes egress.
    Changed,
    /// Storage could not answer.
    Unavailable,
}

fn revoked_key(
    store: &mut memcore::MemoryStore,
    binding: &RemoteSubmissionBinding,
) -> Result<bool, String> {
    memcore::verified_mtls_key_is_revoked(
        store.connection(),
        &binding.issuer_id,
        &format!("attestation:mtls-peer:{}", binding.destination_key_sha256),
    )
    .map_err(|error| error.to_string())
}

fn classify_key_check(answer: Result<bool, String>) -> GatewayKeyCheck {
    match answer {
        Ok(true) => GatewayKeyCheck::Revoked,
        Ok(false) => GatewayKeyCheck::Current,
        Err(_) => GatewayKeyCheck::Unavailable,
    }
}

fn gateway_key_check(
    authority: &crate::MemoryServer,
    binding: &RemoteSubmissionBinding,
) -> GatewayKeyCheck {
    classify_key_check(authority.with_global_store_read(|store| revoked_key(store, binding)))
}

fn require_gateway_key(
    authority: &crate::MemoryServer,
    binding: &RemoteSubmissionBinding,
) -> Result<(), Box<dyn Error>> {
    match gateway_key_check(authority, binding) {
        GatewayKeyCheck::Current => Ok(()),
        GatewayKeyCheck::Revoked => {
            Err("destination key is revoked by the gateway authority".into())
        }
        GatewayKeyCheck::Unavailable => Err("gateway key revocation state unavailable".into()),
    }
}

fn classify_attempt_check(answer: Result<bool, memcore::MemoryError>) -> OriginAuthority {
    match answer {
        Ok(true) => OriginAuthority::Current,
        Ok(false) => OriginAuthority::Changed,
        Err(memcore::MemoryError::InvalidArg(_)) => OriginAuthority::Changed,
        Err(_) => OriginAuthority::Unavailable,
    }
}

/// Decision of the local authority rechecks, which run after the TLS health
/// round trip and immediately before the task POST. Only an authority that
/// really changed ends the submission. A store that could not answer keeps
/// the attempt retryable, because no bytes were sent.
fn admit_egress(
    key: GatewayKeyCheck,
    origin: Result<OriginAuthority, String>,
) -> Result<(), RemoteSubmissionResult> {
    let (class, retry_allowed) = match (key, origin) {
        (GatewayKeyCheck::Current, Ok(OriginAuthority::Current)) => return Ok(()),
        (GatewayKeyCheck::Revoked, _) => ("destination_authority_changed", false),
        (GatewayKeyCheck::Unavailable, _) => ("destination_authority_unavailable", true),
        (GatewayKeyCheck::Current, Ok(OriginAuthority::Changed)) => {
            ("origin_authority_changed", false)
        }
        (GatewayKeyCheck::Current, Ok(OriginAuthority::Unavailable))
        | (GatewayKeyCheck::Current, Err(_)) => ("origin_authority_unavailable", true),
    };
    Err(unknown(class, retry_allowed))
}

async fn send(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    actor: &A2aTransitionActor,
    config: &GatewayConfig,
    attempt: &RemoteSubmissionAttempt,
) -> RemoteSubmissionResult {
    let Ok(peer) = peer(config, &attempt.submission.binding.destination) else {
        return unknown("operator_binding_changed", false);
    };
    let Ok(client) = transport::pinned_client(config, peer) else {
        return unknown("transport_configuration", false);
    };
    // A health request carries no task/context. TLS chain, hostname and enrolled
    // key are checked before even those HTTP bytes, including on a reconnect.
    if transport::probe_with_client(config, peer, &client)
        .await
        .is_err()
    {
        return unknown("destination_admission_unavailable", true);
    }
    let current_policy = reload(path, original).and_then(|config| {
        let job =
            profile::parse_job(attempt.body.as_bytes()).map_err(|_| "frozen profile invalid")?;
        binding(&config, &job)
    });
    if !current_policy.is_ok_and(|current| current == attempt.submission.binding) {
        return unknown("operator_binding_changed", false);
    }
    let key = classify_key_check(
        authority.with_global_store_read(|store| revoked_key(store, &attempt.submission.binding)),
    );
    let origin = server.with_global_store(|store| {
        Ok(classify_attempt_check(
            a2a::remote_submission_attempt_is_current(store.connection(), actor, attempt),
        ))
    });
    if let Err(result) = admit_egress(key, origin) {
        return result;
    }
    let Ok(bytes) = request_bytes(&attempt.submission, &attempt.body) else {
        return unknown("invalid_frozen_request", false);
    };
    let Ok(url) =
        url::Url::parse(&attempt.submission.binding.endpoint).and_then(|url| url.join("/rpc"))
    else {
        return unknown("transport_configuration", false);
    };
    let response = client
        .post(url)
        .header("content-type", "application/a2a+json")
        .header("a2a-version", "1.0")
        .header("a2a-extensions", extensions(&attempt.submission))
        .body(bytes)
        .send()
        .await;
    let Ok(response) = response else {
        return unknown("transport_unknown", true);
    };
    if !response.status().is_success() {
        return unknown("remote_http_refusal", response.status().is_server_error());
    }
    if !validate_rpc_headers(&response, &attempt.submission) {
        return unknown("invalid_response", false);
    }
    let bytes = match read_bounded_rpc_body(response, MAX_RECEIPT_BYTES).await {
        Ok(bytes) => bytes,
        Err(class) => return unknown(class, class == "transport_unknown"),
    };
    interpret_response(&bytes, &attempt.submission)
}

fn workspace(current: &RemoteSubmission) -> bool {
    matches!(
        current.binding.target,
        RemoteTaskTarget::WorkspaceAgent { .. }
    )
}

fn extensions(current: &RemoteSubmission) -> &'static str {
    if workspace(current) {
        profile::EXTENSIONS_V2
    } else {
        profile::EXTENSIONS_V1
    }
}

fn validate_rpc_headers(response: &reqwest::Response, current: &RemoteSubmission) -> bool {
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    header("a2a-version") == Some("1.0")
        && header("content-type").and_then(|value| value.split(';').next())
            == Some("application/a2a+json")
        && header("a2a-extensions").is_some_and(|value| {
            let values: Vec<_> = value.split(',').map(str::trim).collect();
            values.contains(&DELEGATION)
                && values.contains(&PROVENANCE)
                && (!workspace(current)
                    || (values.contains(&DELEGATION_V2) && values.contains(&PROVENANCE_V2)))
        })
        && !response.headers().contains_key("content-encoding")
}

const MAX_RECEIPT_BYTES: usize = 16 * 1024;

async fn read_bounded_rpc_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= limit => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => return Ok(bytes),
            Ok(Some(_)) => return Err("invalid_response"),
            Err(_) => return Err("transport_unknown"),
        }
    }
}

type TaskSnapshot = (RemoteSubmission, Option<(&'static str, Value)>);

async fn reconcile_via_get_task(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    actor: &A2aTransitionActor,
    id: &str,
    discover: bool,
) -> Result<TaskSnapshot, Box<dyn Error>> {
    let current = read(server, actor, id)?;
    if workspace(&current) && current.cancel_requested_at.is_some() && current.attempts == 0 {
        return Ok((current, None));
    }
    let (submission, output) = task_rpc_and_reconcile(
        server, authority, original, path, actor, &current, "GetTask", discover,
    )
    .await?;
    if forward_cancel(&submission) {
        return task_rpc_and_reconcile(
            server,
            authority,
            original,
            path,
            actor,
            &submission,
            "CancelTask",
            false,
        )
        .await;
    }
    Ok((submission, output))
}

fn forward_cancel(current: &RemoteSubmission) -> bool {
    workspace(current)
        && current.cancel_requested_at.is_some()
        && matches!(current.current_state.as_str(), "submitted" | "working")
        && !current.remote_receipt.as_ref().is_some_and(|task| {
            task["metadata"][PROVENANCE_V2]["receipts"]
                .as_array()
                .is_some_and(|receipts| receipts.iter().any(|r| r["fact"] == "cancel_requested"))
        })
}

async fn cancel_via_rpc(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    actor: &A2aTransitionActor,
    id: &str,
) -> Result<RemoteSubmission, Box<dyn Error>> {
    let current = read(server, actor, id)?;
    if !workspace(&current) {
        return task_rpc_and_reconcile(
            server,
            authority,
            original,
            path,
            actor,
            &current,
            "CancelTask",
            false,
        )
        .await
        .map(|(submission, _)| submission);
    }
    let marked = server.with_global_store(|store| {
        a2a::mark_remote_submission_cancel_requested(store.connection(), actor, id)
            .map_err(|error| error.to_string())
    })?;
    if marked.attempts == 0 {
        return Ok(marked);
    }
    // A transport failure cannot undo the durable intent. Report local truth,
    // never synthesize a destination cancellation receipt.
    match reconcile_via_get_task(server, authority, original, path, actor, id, true).await {
        Ok((submission, _)) => Ok(submission),
        Err(error)
            if error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.is_connect() || e.is_timeout()) =>
        {
            eprintln!("Destination unreachable. Cancellation saved locally for reconciliation.");
            read(server, actor, id)
        }
        Err(error) => Err(error),
    }
}

fn checked_peer<'a>(
    authority: &crate::MemoryServer,
    config: &'a GatewayConfig,
    current: &RemoteSubmission,
) -> Result<&'a Peer, Box<dyn Error>> {
    let bound = &current.binding;
    if let Some(body) = current.body.as_deref() {
        let job = profile::parse_job(body.as_bytes())
            .map_err(|_| "frozen remote submission profile is invalid")?;
        let current_bound = binding(config, &job)?;
        if current_bound != current.binding {
            return Err(
                "operator binding changed; cannot reconcile against a different binding".into(),
            );
        }
    }
    let peer = peer(config, &bound.destination)?;
    if config.issuer_id != bound.issuer_id
        || config.trust_domain != current.trust_domain
        || peer.host_id != bound.destination_host_id
        || peer.public_key_sha256 != bound.destination_key_sha256
        || peer.endpoint.as_deref() != Some(bound.endpoint.as_str())
    {
        return Err("operator destination peer binding changed".into());
    }
    if outbound_project(peer, &bound.target) != Some(bound.canonical_project.as_str()) {
        return Err(if workspace(current) {
            "operator outbound workspace grant is no longer active"
        } else {
            "operator outbound repository/job grant is no longer active"
        }
        .into());
    }
    require_gateway_key(authority, bound)?;
    Ok(peer)
}

async fn post_task_rpc(
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    current: &RemoteSubmission,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn Error>> {
    let config = reload(path, original)?;
    let peer = checked_peer(authority, &config, current)?;
    let bound = &current.binding;
    let client = transport::pinned_client(&config, peer)?;
    transport::probe_with_client(&config, peer, &client).await?;
    checked_peer(authority, &reload(path, original)?, current)?;
    let rpc_id = format!("reconcile-{}", uuid::Uuid::new_v4());
    let req_bytes = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": method,
        "params": params
    }))?;
    let url = url::Url::parse(&bound.endpoint)?.join("/rpc")?;
    let include_review = method == "GetTask" && bound.target.job() == "review_revision";
    let include_workspace = method == "GetTask" && workspace(current);
    let mut request = client.post(url);
    if include_workspace {
        request = request.header(profile::WORKSPACE_OUTPUT_HEADER, "1");
    }
    if include_review {
        request = request.header(profile::REVIEW_OUTPUT_HEADER, "1");
    }
    let response = request
        .header("content-type", "application/a2a+json")
        .header("a2a-version", "1.0")
        .header("a2a-extensions", extensions(current))
        .body(req_bytes)
        .send()
        .await?;
    if !response.status().is_success() || !validate_rpc_headers(&response, current) {
        return Err(
            format!("destination {method} RPC rejected or returned invalid framing").into(),
        );
    }
    // An escaped control character can take six JSON bytes. The lifecycle
    // snapshot still has its own 16 KiB limit after separating the artifact.
    let limit = if method == "ListTasks" {
        PAGE_SIZE * MAX_RECEIPT_BYTES + 512
    } else if include_workspace {
        MAX_RECEIPT_BYTES + 6 * a2a::MAX_REMOTE_WORKSPACE_BYTES + 16384 + 1024
    } else if include_review {
        MAX_RECEIPT_BYTES + 6 * a2a::MAX_REMOTE_REVIEW_BYTES + 512
    } else {
        MAX_RECEIPT_BYTES
    };
    let bytes = read_bounded_rpc_body(response, limit)
        .await
        .map_err(|err| format!("failed reading destination {method} response: {err}"))?;
    let mut parsed = profile::parse_unique_bounded(&bytes, limit)
        .map_err(|_| format!("destination {method} response was not valid unique JSON"))?;
    if parsed["jsonrpc"] != "2.0"
        || parsed["id"] != rpc_id
        || !keys(&parsed, &["jsonrpc", "id", "result"])
    {
        return Err(format!("destination {method} response failed RPC envelope checks").into());
    }
    Ok(parsed["result"].take())
}

const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = a2a::MAX_RETAINED_REMOTE_TASKS_PER_PEER as usize / PAGE_SIZE;

#[derive(Default)]
struct TaskDiscovery {
    seen: std::collections::HashSet<String>,
    cursor: String,
}

impl TaskDiscovery {
    fn params(&self) -> Value {
        let mut params =
            json!({"pageSize": PAGE_SIZE, "historyLength": 0, "includeArtifacts": false});
        if !self.cursor.is_empty() {
            params["pageToken"] = json!(self.cursor);
        }
        params
    }

    fn accept_page(
        &mut self,
        page: &Value,
        current: &RemoteSubmission,
    ) -> Result<Option<Value>, &'static str> {
        const INVALID: &str = "invalid destination ListTasks page";
        let tasks = page["tasks"].as_array().ok_or(INVALID)?;
        let total =
            usize::try_from(page["totalSize"].as_u64().ok_or(INVALID)?).map_err(|_| INVALID)?;
        let cursor = page["nextPageToken"].as_str().ok_or(INVALID)?;
        // Total includes scrubbed tombstones and may grow ahead of the cursor.
        // The retained-body quota bounds scan work, not the directory size.
        let count = self.seen.len() + tasks.len();
        if !keys(page, &["tasks", "pageSize", "totalSize", "nextPageToken"])
            || page["pageSize"] != PAGE_SIZE
            || tasks.len() > PAGE_SIZE
            || total < count
            || (self.seen.is_empty() && cursor.is_empty() && total != count)
            || (!self.seen.is_empty() && tasks.is_empty())
            || (!cursor.is_empty() && (tasks.len() != PAGE_SIZE || total == count))
        {
            return Err(INVALID);
        }
        let mut matched = None;
        for task in tasks {
            let id = task["id"].as_str().ok_or(INVALID)?;
            let provenance = task_provenance(task, false).ok_or(INVALID)?;
            let digest = provenance["input_digest"].as_str().ok_or(INVALID)?;
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !self.seen.insert(id.to_owned())
                || serde_json::to_vec(task).map_err(|_| INVALID)?.len() > MAX_RECEIPT_BYTES
            {
                return Err(INVALID);
            }
            if digest == current.body_digest {
                if matched.is_some() || validate_task_snapshot(task, current).is_none() {
                    return Err("ambiguous or invalid destination ListTasks match");
                }
                matched = Some(task.clone());
            }
        }
        // A frozen digest includes the origin's unique idempotency key.
        // Check the entire matching page before accepting a candidate.
        if !cursor.is_empty() && tasks.last().ok_or(INVALID)?["id"] != cursor {
            return Err(INVALID);
        }
        if matched.is_none() && cursor.is_empty() {
            return Err("no matching destination task found");
        }
        self.cursor = cursor.to_owned();
        Ok(matched)
    }
}

async fn discover_task(
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    current: &RemoteSubmission,
) -> Result<Value, Box<dyn Error>> {
    let mut discovery = TaskDiscovery::default();
    for _ in 0..MAX_PAGES {
        let page = post_task_rpc(
            authority,
            original,
            path,
            current,
            "ListTasks",
            discovery.params(),
        )
        .await
        .map_err(|_| "destination ListTasks lookup failed")?;
        if let Some(task) = discovery.accept_page(&page, current)? {
            return Ok(task);
        }
    }
    Err("destination ListTasks page budget exhausted".into())
}

#[allow(clippy::too_many_arguments)]
async fn task_rpc_and_reconcile(
    server: &crate::MemoryServer,
    authority: &crate::MemoryServer,
    original: &GatewayConfig,
    path: &Path,
    actor: &A2aTransitionActor,
    current: &RemoteSubmission,
    method: &str,
    discover: bool,
) -> Result<TaskSnapshot, Box<dyn Error>> {
    let v2 = workspace(current);
    let listed = if !v2
        && discover
        && method == "GetTask"
        && current.remote_task_id.is_none()
        && current.current_state == "unknown"
        && current.attempts > 0
    {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let snapshot =
            tokio::time::timeout_at(deadline, discover_task(authority, original, path, current))
                .await
                .map_err(|_| "destination ListTasks lookup timed out")??;
        if tokio::time::Instant::now() >= deadline {
            return Err("destination ListTasks lookup timed out".into());
        }
        Some(snapshot)
    } else {
        None
    };
    let task_id = current
        .remote_task_id
        .as_deref()
        .or_else(|| listed.as_ref()?.get("id")?.as_str());
    let params = match task_id {
        Some(id) if method == "GetTask" => json!({"id": id, "historyLength": 0}),
        Some(id) => json!({"id": id}),
        None if v2
            && method == "GetTask"
            && discover
            && current.attempts > 0
            && (current.current_state == "unknown" || current.cancel_requested_at.is_some()) =>
        {
            json!({"idempotencyKey": current.idempotency_key, "historyLength": 0})
        }
        None => return Err("remote submission has no remote_task_id to reconcile".into()),
    };
    let mut task = post_task_rpc(authority, original, path, current, method, params).await?;
    let include_review = method == "GetTask" && current.binding.target.job() == "review_revision";
    let artifacts = task
        .as_object_mut()
        .and_then(|object| object.remove("artifacts"));
    if serde_json::to_vec(&task)?.len() > MAX_RECEIPT_BYTES {
        return Err("destination receipt exceeds the snapshot limit".into());
    }
    let state = validate_task_snapshot(&task, current).ok_or_else(|| {
        format!("destination {method} snapshot failed provenance/lifecycle validation")
    })?;
    let returned_id = task["id"]
        .as_str()
        .ok_or_else(|| format!("destination {method} snapshot missing task id"))?;
    if task_id.is_some_and(|id| id != returned_id) {
        return Err("destination returned a different task ID".into());
    }
    if let Some(prior) = &listed {
        a2a::verify_append_only_provenance(returned_id, prior, &task)
            .map_err(|_| "destination task conflicts with listed history")?;
    }
    let output = match artifacts {
        Some(artifacts) if include_review && state == "completed" => Some((
            "review_output",
            Value::String(
                verified_review_output(artifacts, &task)
                    .ok_or("invalid destination review artifact")?,
            ),
        )),
        Some(artifacts) if v2 && method == "GetTask" && matches!(state, "completed" | "failed") => {
            let output = verified_workspace_output(&artifacts, &task)
                .ok_or("invalid destination workspace artifact")?;
            Some(("workspace_output", serde_json::to_value(output)?))
        }
        Some(_) if v2 => return Err("unexpected destination workspace artifact".into()),
        Some(_) => return Err("unexpected destination review artifact".into()),
        None => None,
    };
    let submission = server.with_global_store(|store| {
        a2a::reconcile_remote_submission(
            store.connection(),
            actor,
            &current.submission_id,
            state,
            returned_id,
            &task,
        )
        .map_err(|error| error.to_string())
    })?;
    Ok((submission, output))
}

fn verified_workspace_output(artifacts: &Value, task: &Value) -> Option<RemoteWorkspaceOutput> {
    let [artifact] = artifacts.as_array()?.as_slice() else {
        return None;
    };
    let [text, data] = artifact["parts"].as_array()?.as_slice() else {
        return None;
    };
    if !keys(artifact, &["artifactId", "parts"])
        || artifact["artifactId"] != task["id"]
        || !keys(text, &["text"])
        || !keys(data, &["data"])
        || !keys(
            &data["data"],
            &["result_digest", "post_apply_digest", "changed_files"],
        )
    {
        return None;
    }
    let mut value = data["data"].clone();
    value["output"] = text["text"].clone();
    let output = serde_json::from_value(value).ok()?;
    profile::valid_workspace_output(&output, task).then_some(output)
}

fn verified_review_output(artifacts: Value, task: &Value) -> Option<String> {
    let [artifact] = artifacts.as_array()?.as_slice() else {
        return None;
    };
    if !keys(artifact, &["artifactId", "parts"]) || artifact["artifactId"] != task["id"] {
        return None;
    }
    let [part] = artifact["parts"].as_array()?.as_slice() else {
        return None;
    };
    let text = part["text"].as_str()?;
    if !keys(part, &["text"]) || text.len() > a2a::MAX_REMOTE_REVIEW_BYTES {
        return None;
    }
    let terminal = task["metadata"][PROVENANCE]["receipts"]
        .as_array()?
        .iter()
        .find(|receipt| receipt["fact"] == "completed")?;
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    (terminal["detail"]["summary_digest"].as_str()? == digest).then(|| text.to_owned())
}

fn keys(value: &Value, expected: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == expected.len() && expected.iter().all(|key| object.contains_key(*key))
    })
}

fn interpret_response(bytes: &[u8], submission: &RemoteSubmission) -> RemoteSubmissionResult {
    let Ok(response) = profile::parse_unique(bytes) else {
        return unknown("invalid_response", false);
    };
    if response["jsonrpc"] != "2.0" || response["id"] != submission.submission_id {
        return unknown("invalid_response", false);
    }
    if keys(&response, &["jsonrpc", "id", "error"]) {
        // Even a permanent RPC refusal is not a host execution receipt. An
        // earlier lost response could have left an existing task at that key.
        return unknown(
            "remote_rpc_refusal",
            response["error"]["code"].as_i64() == Some(-32603),
        );
    }
    if !keys(&response, &["jsonrpc", "id", "result"]) || !keys(&response["result"], &["task"]) {
        return unknown("invalid_response", false);
    }
    let task = &response["result"]["task"];
    let Some(state) = validate_task_snapshot(task, submission) else {
        return unknown("invalid_response", false);
    };
    let task_id = task["id"].as_str().unwrap().into();
    if state == "refused" {
        RemoteSubmissionResult::Refused {
            task_id,
            receipt: task.clone(),
        }
    } else {
        RemoteSubmissionResult::Accepted {
            state,
            task_id,
            receipt: task.clone(),
        }
    }
}

#[cfg(test)]
fn valid_refusal(task: &Value, submission: &RemoteSubmission) -> bool {
    validate_task_snapshot(task, submission) == Some("refused")
}

fn token(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| profile::opaque_token(text, 128))
}

fn task_provenance(task: &Value, v2: bool) -> Option<&Value> {
    let (uri, schema, target): (_, _, &[&str]) = if v2 {
        (
            PROVENANCE_V2,
            "tachi.remote_receipt.v2",
            &[
                "workspace_id",
                "enrollment_revision",
                "workspace_operation",
                "baseline_digest",
                "apply_state",
            ],
        )
    } else {
        (
            PROVENANCE,
            "tachi.remote_receipt.v1",
            &["repository", "head_sha"],
        )
    };
    if !keys(task, &["id", "contextId", "status", "metadata"])
        || !token(&task["id"])
        || task["contextId"] != format!("context:{}", task["id"].as_str().unwrap())
        || !keys(&task["status"], &["state", "timestamp"])
        || !keys(&task["metadata"], &[uri])
    {
        return None;
    }
    let provenance = &task["metadata"][uri];
    let common = [
        "schema_version",
        "task_id",
        "input_digest",
        "origin",
        "origin_admission_ref",
        "destination",
        "destination_host_id",
        "trust_domain",
        "job",
        "origin_claim",
        "local_claim",
        "local_run_id",
        "revision",
        "receipts",
    ];
    if provenance.as_object()?.len() != common.len() + target.len()
        || !common
            .iter()
            .chain(target)
            .all(|key| provenance.get(*key).is_some())
        || provenance["schema_version"] != schema
        || provenance["task_id"] != task["id"]
    {
        return None;
    }
    Some(provenance)
}

fn valid_apply_state(op: RemoteWorkspaceOperation, state: &Value, status: &str) -> bool {
    use RemoteWorkspaceOperation::*;
    if op == Inspect || status == "TASK_STATE_REJECTED" {
        return state.is_null();
    }
    match status {
        "TASK_STATE_SUBMITTED" => state == "pending",
        "TASK_STATE_WORKING" => {
            state == "pending" || state == "prepared" || (op == ApplyEdit && state == "applying")
        }
        "TASK_STATE_COMPLETED" => {
            state
                == if op == ApplyEdit {
                    "applied"
                } else {
                    "prepared"
                }
        }
        "TASK_STATE_FAILED" | "TASK_STATE_CANCELED" => {
            state == "failed"
                || (op == ApplyEdit && state == "applying")
                || (status == "TASK_STATE_FAILED" && op == ApplyEdit && state == "conflict")
        }
        _ => false,
    }
}

fn validate_task_snapshot(task: &Value, submission: &RemoteSubmission) -> Option<&'static str> {
    let provenance = task_provenance(task, workspace(submission))?;
    let binding = &submission.binding;
    let expected_adapter = match &binding.target {
        RemoteTaskTarget::WorkspaceAgent {
            workspace_id,
            enrollment_revision,
            workspace_operation,
            baseline_digest,
        } => {
            if provenance["workspace_id"] != *workspace_id
                || provenance["enrollment_revision"].as_i64()? != *enrollment_revision
                || provenance["workspace_operation"] != json!(workspace_operation)
                || provenance["baseline_digest"] != json!(baseline_digest)
                || !valid_apply_state(
                    *workspace_operation,
                    &provenance["apply_state"],
                    task["status"]["state"].as_str()?,
                )
            {
                return None;
            }
            "native_workspace"
        }
        git => {
            let (repository, head) = git.git()?;
            if provenance["repository"] != repository || provenance["head_sha"] != head {
                return None;
            }
            if matches!(git, RemoteTaskTarget::ReviewRevision { .. }) {
                "native_review"
            } else {
                "dgx2_verify_pr"
            }
        }
    };
    if provenance["input_digest"] != submission.body_digest
        || provenance["origin"] != submission.origin
        || !token(&provenance["origin_admission_ref"])
        || provenance["destination"] != binding.destination
        || provenance["destination_host_id"] != binding.destination_host_id
        || provenance["trust_domain"] != submission.trust_domain
        || provenance["job"] != binding.target.job()
        || provenance["origin_claim"]
            != json!({"claim_id":binding.origin_claim_id,"transition_version":binding.origin_claim_version})
    {
        return None;
    }
    let revision = provenance["revision"].as_u64()?;
    let receipts = provenance["receipts"].as_array()?;
    if revision < 2 || receipts.len() != revision as usize {
        return None;
    }
    let mut previous = None;
    let mut seen_ids = std::collections::HashSet::with_capacity(receipts.len());
    let mut admission_ref: Option<&str> = None;
    for (index, receipt) in receipts.iter().enumerate() {
        if !keys(
            receipt,
            &[
                "receipt_id",
                "revision",
                "fact",
                "occurred_at",
                "actor",
                "admission_ref",
                "detail",
            ],
        ) || !token(&receipt["receipt_id"])
            || !seen_ids.insert(receipt["receipt_id"].as_str().unwrap())
            || !token(&receipt["admission_ref"])
            || receipt["revision"].as_u64() != Some((index + 1) as u64)
            || receipt["actor"] != binding.destination
        {
            return None;
        }
        let current_ref = receipt["admission_ref"].as_str().unwrap();
        match admission_ref {
            None => admission_ref = Some(current_ref),
            Some(first_ref) if first_ref != current_ref && index == 1 => return None,
            _ => {}
        }
        let time = receipt["occurred_at"]
            .as_str()
            .and_then(|time| time.parse::<jiff::Timestamp>().ok())?;
        if time
            > jiff::Timestamp::now()
                + jiff::SignedDuration::from_secs(REMOTE_CLOCK_SKEW_TOLERANCE_SECS)
            || previous.is_some_and(|prev| time < prev)
        {
            return None;
        }
        previous = Some(time);
    }
    if receipts[0]["fact"] != "received" || !receipts[0]["detail"].is_null() {
        return None;
    }
    let status_state = task["status"]["state"].as_str()?;
    let status_ts = task["status"]["timestamp"].as_str()?;
    if status_state == "TASK_STATE_REJECTED" {
        if revision != 2
            || !provenance["local_claim"].is_null()
            || !provenance["local_run_id"].is_null()
            || receipts[1]["fact"] != "authorization_refused"
            || !receipts[1]["detail"].as_object().is_some_and(|obj| {
                obj.len() == 1
                    && obj.get("reason").and_then(Value::as_str).is_some_and(|r| {
                        matches!(
                            r,
                            "execution_unavailable"
                                | "policy_denied"
                                | "head_not_found"
                                | "resource_exhausted"
                                | "claim_conflict"
                        )
                    })
            })
            || status_ts != receipts[1]["occurred_at"].as_str()?
        {
            return None;
        }
        return Some("refused");
    }
    if !token(&provenance["local_run_id"])
        || !keys(
            &provenance["local_claim"],
            &["claim_id", "transition_version"],
        )
        || !token(&provenance["local_claim"]["claim_id"])
        || provenance["local_claim"]["transition_version"]
            .as_i64()
            .is_none_or(|v| v < 0)
    {
        return None;
    }
    let local_run_id = provenance["local_run_id"].as_str()?;
    let local_claim_id = provenance["local_claim"]["claim_id"].as_str()?;
    let local_claim_version = provenance["local_claim"]["transition_version"].as_i64()?;
    let admitted_detail = receipts[1]["detail"].as_object()?;
    if receipts[1]["fact"] != "admitted"
        || admitted_detail.get("local_run_id").and_then(Value::as_str) != Some(local_run_id)
        || admitted_detail
            .get("local_claim_id")
            .and_then(Value::as_str)
            != Some(local_claim_id)
        || admitted_detail
            .get("local_claim_version")
            .and_then(Value::as_i64)
            != Some(local_claim_version)
        || admitted_detail.get("adapter_kind").and_then(Value::as_str) != Some(expected_adapter)
        || !admitted_detail
            .get("policy_profile")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || !admitted_detail
            .get("resource_slot")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }
    let admitted_lease_expires = admitted_detail
        .get("lease_expires_at")
        .and_then(Value::as_str)
        .and_then(|ts| ts.parse::<jiff::Timestamp>().ok())?;
    let submission_expires = submission.expires_at.parse::<jiff::Timestamp>().ok()?;
    let mut saw_started = false;
    let mut saw_cancel_requested = false;
    let mut terminal_fact: Option<&str> = None;
    let mut terminal_ts: Option<&str> = None;
    let mut saw_cleanup = false;
    for receipt in &receipts[2..] {
        let fact = receipt["fact"].as_str()?;
        let detail = receipt["detail"].as_object()?;
        if detail.get("local_run_id").and_then(Value::as_str) != Some(local_run_id) {
            return None;
        }
        match fact {
            "started" => {
                let started_at = receipt["occurred_at"]
                    .as_str()
                    .and_then(|ts| ts.parse::<jiff::Timestamp>().ok())?;
                if saw_started
                    || saw_cancel_requested
                    || terminal_fact.is_some()
                    || saw_cleanup
                    || detail.get("adapter_kind").and_then(Value::as_str) != Some(expected_adapter)
                    || started_at > submission_expires
                    || started_at > admitted_lease_expires
                {
                    return None;
                }
                saw_started = true;
            }
            "cancel_requested" => {
                if saw_cancel_requested
                    || terminal_fact.is_some()
                    || saw_cleanup
                    || detail
                        .get("requested_by_identity_id")
                        .and_then(Value::as_str)
                        != Some(submission.origin.as_str())
                {
                    return None;
                }
                saw_cancel_requested = true;
            }
            "completed" => {
                if !saw_started
                    || terminal_fact.is_some()
                    || saw_cleanup
                    || detail.get("outcome").and_then(Value::as_str) != Some("completed")
                {
                    return None;
                }
                terminal_fact = Some("completed");
                terminal_ts = receipt["occurred_at"].as_str();
            }
            "failed" | "canceled" => {
                if terminal_fact.is_some()
                    || saw_cleanup
                    || detail.get("outcome").and_then(Value::as_str) != Some(fact)
                {
                    return None;
                }
                terminal_fact = Some(fact);
                terminal_ts = receipt["occurred_at"].as_str();
            }
            "cleanup" => {
                if terminal_fact.is_none()
                    || saw_cleanup
                    || !detail
                        .get("cleanup_state")
                        .and_then(Value::as_str)
                        .is_some_and(|s| matches!(s, "cleaned" | "failed"))
                {
                    return None;
                }
                saw_cleanup = true;
            }
            _ => return None,
        }
    }
    let (expected_status, expected_ts, mapped_state) = match terminal_fact {
        Some("completed") => ("TASK_STATE_COMPLETED", terminal_ts?, "completed"),
        Some("failed") => ("TASK_STATE_FAILED", terminal_ts?, "failed"),
        Some("canceled") => ("TASK_STATE_CANCELED", terminal_ts?, "canceled"),
        Some(_) => return None,
        None if saw_started => (
            "TASK_STATE_WORKING",
            receipts.last()?.get("occurred_at")?.as_str()?,
            "working",
        ),
        None => (
            "TASK_STATE_SUBMITTED",
            receipts.last()?.get("occurred_at")?.as_str()?,
            "submitted",
        ),
    };
    if status_state != expected_status || status_ts != expected_ts {
        return None;
    }
    Some(mapped_state)
}

#[cfg(test)]
mod tests;
