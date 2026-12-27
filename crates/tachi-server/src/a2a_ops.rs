mod feed;

use memcore::{A2aInsertOutcome, NewA2aEnvelope};
use sha2::{Digest, Sha256};
use tachi_params::{TachiA2aAction, TachiA2aParams};

use crate::MemoryServer;

const DEFAULT_TURN_RESPONSE_TTL_DAYS: u32 = 7;
const MAX_TURN_RESPONSE_TTL_DAYS: u32 = 30;
const DEFAULT_STATUS_LIMIT: usize = 20;

fn required(value: Option<String>, field: &str) -> Result<String, String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{field} is required"))
}

fn current_local_issuer(server: &MemoryServer) -> Result<(String, String), String> {
    let Some((identity, connection_id, admission)) = server.work_claim_connection() else {
        return Err("a2a issuer admission unavailable; initialize the connection first".into());
    };
    match admission.as_str() {
        "rejected" => return Err("a2a issuer admission rejected".into()),
        "unavailable" => return Err("a2a issuer admission unavailable".into()),
        "self_asserted" => {}
        other => return Err(format!("a2a issuer admission '{other}' is not local")),
    }
    let identity = identity.ok_or_else(|| "a2a issuer identity unavailable".to_string())?;
    Ok((identity, connection_id))
}

/// Project identity follows the resolved physical library, including aliases.
pub(crate) fn project_key(server: &MemoryServer) -> Result<Option<String>, String> {
    server
        .session_project()
        .map(|project| {
            server
                .resolve_server_named_project_db_identity(&project)
                .map(|path| format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes())))
        })
        .transpose()
}

fn advisory_text(text: Option<String>) -> Result<String, String> {
    let raw_text = required(text, "text")?;
    if raw_text.len() > memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES {
        return Err(format!(
            "turn_response/v1 text exceeds {} bytes",
            memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES
        ));
    }
    let without_think_tags = crate::memory_search_ops::scrub_think_tags(&raw_text);
    let (safe_text, secret_redactions) =
        crate::memory_search_ops::scrub_secrets(&without_think_tags);
    if secret_redactions > 0 {
        return Err("secret-bearing turn_response/v1 text is refused".into());
    }
    if safe_text.trim().is_empty() {
        return Err("text is empty after hidden-reasoning scrubbing".into());
    }
    if safe_text.len() > memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES {
        return Err(format!(
            "turn_response/v1 text exceeds {} bytes",
            memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES
        ));
    }
    Ok(safe_text)
}

fn valid_key(key: &str) -> bool {
    key.len() <= 128
        && !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

fn respond(server: &MemoryServer, params: TachiA2aParams) -> Result<String, String> {
    if params.limit.is_some() {
        return Err("limit is valid only for action=status/receive".into());
    }
    let send = params.action == TachiA2aAction::Send;
    let project = if send {
        Some(project_key(server)?.ok_or("send requires a project-bound connection")?)
    } else {
        None
    };
    let (issuer_agent_identity_id, issuer_connection_id) = current_local_issuer(server)?;
    let recipient_agent_identity_id = required(
        params.recipient_agent_identity_id,
        "recipient_agent_identity_id",
    )?;
    let subject_ref = required(params.subject_ref, "subject_ref")?;
    let safe_text = advisory_text(params.text)?;
    let idempotency_key = required(params.idempotency_key, "idempotency_key")?;
    if send && params.ttl_days.is_none() {
        return Err("ttl_days is required for action=send".into());
    }
    if send && !valid_key(&idempotency_key) {
        return Err(
            "send idempotency_key must be an opaque ASCII identifier, at most 128 bytes".into(),
        );
    }
    let ttl_days = params.ttl_days.unwrap_or(DEFAULT_TURN_RESPONSE_TTL_DAYS);
    if !(1..=MAX_TURN_RESPONSE_TTL_DAYS).contains(&ttl_days) {
        return Err(format!("ttl_days must be 1..={MAX_TURN_RESPONSE_TTL_DAYS}"));
    }
    let created_at = jiff::Timestamp::now();
    let request = NewA2aEnvelope {
        envelope_id: format!("a2a-{}", uuid::Uuid::new_v4()),
        issuer_agent_identity_id,
        issuer_connection_id,
        recipient_agent_identity_id,
        subject_ref,
        body: safe_text,
        idempotency_key,
        created_at: memcore::time_compat::rfc3339_compat(created_at),
        expires_at: memcore::time_compat::rfc3339_compat(
            created_at + jiff::SignedDuration::from_secs(i64::from(ttl_days) * 86_400),
        ),
    };
    let outcome = server.with_global_store(|store| {
        if let Some(project) = project.as_deref() {
            memcore::db::a2a::insert_a2a_coordination(store.connection_mut(), &request, project)
        } else {
            memcore::insert_a2a_envelope(store.connection_mut(), &request)
        }
        .map_err(|error| error.to_string())
    })?;
    let (delivery, envelope, receipt) = match outcome {
        A2aInsertOutcome::Created { envelope, receipt } => ("created", envelope, receipt),
        A2aInsertOutcome::Replay { envelope, receipt } => ("replayed", envelope, receipt),
    };
    serde_json::to_string(&serde_json::json!({
        "contract": "tachi.a2a.v1",
        "action": if send { "send" } else { "respond" },
        "status": "completed",
        "delivery": delivery,
        "envelope_id": envelope.envelope_id,
        "kind": envelope.kind,
        "recipient_agent_identity_id": envelope.recipient_agent_identity_id,
        "subject_ref": envelope.subject_ref,
        "body_digest": envelope.body_digest,
        "current_state": envelope.current_state,
        "receipt": receipt,
        "identity_assurance": {
            "issuer": envelope.issuer_identity_assurance,
            "recipient": envelope.recipient_identity_assurance,
        },
        "limits": {
            "max_local_turn_response_bytes": memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES,
            "ttl_days": ttl_days,
        },
    }))
    .map_err(|error| error.to_string())
}

fn status(server: &MemoryServer, params: TachiA2aParams) -> Result<String, String> {
    if params.recipient_agent_identity_id.is_some()
        || params.subject_ref.is_some()
        || params.text.is_some()
        || params.idempotency_key.is_some()
        || params.ttl_days.is_some()
    {
        return Err("respond fields are not accepted for action=status".into());
    }
    let (actor, connection_id) = current_local_issuer(server)?;
    let project = project_key(server)?;
    let actor = memcore::A2aTransitionActor {
        agent_identity_id: actor,
        connection_id,
    };
    let limit = params.limit.unwrap_or(DEFAULT_STATUS_LIMIT);
    let envelopes = server.with_global_store_read(|store| {
        if let Some(project) = project.as_deref() {
            memcore::db::a2a::list_a2a_project_status(store.connection(), &actor, project, limit)
        } else {
            if !memcore::a2a_actor_is_current(store.connection(), &actor)
                .map_err(|e| e.to_string())?
            {
                return Err("a2a admission is unavailable".into());
            }
            memcore::list_a2a_status(store.connection(), &actor.agent_identity_id, limit)
        }
        .map_err(|error| error.to_string())
    })?;
    serde_json::to_string(&serde_json::json!({
        "contract": "tachi.a2a.v1",
        "action": "status",
        "status": "completed",
        "actor_agent_identity_id": actor.agent_identity_id,
        "envelopes": envelopes,
    }))
    .map_err(|error| error.to_string())
}

fn envelope_message_json(envelope: memcore::A2aEnvelope) -> serde_json::Value {
    serde_json::json!({
        "envelope_id": envelope.envelope_id, "kind": envelope.kind,
        "issuer_agent_identity_id": envelope.issuer_agent_identity_id,
        "recipient_agent_identity_id": envelope.recipient_agent_identity_id,
        "subject_ref": envelope.subject_ref, "body_digest": envelope.body_digest,
        "body": envelope.body.map(|body| crate::memory_search_ops::scrub_generated_memory_text(&body)),
        "current_state": envelope.current_state, "state_version": envelope.state_version,
        "created_at": envelope.created_at, "expires_at": envelope.expires_at,
    })
}

fn peek(server: &MemoryServer, params: TachiA2aParams) -> Result<String, String> {
    if params.recipient_agent_identity_id.is_some()
        || params.subject_ref.is_some()
        || params.text.is_some()
        || params.idempotency_key.is_some()
        || params.ttl_days.is_some()
    {
        return Err("send/respond fields are not accepted for action=peek".into());
    }
    let project = project_key(server)?.ok_or("peek requires a project-bound connection")?;
    let (agent_identity_id, connection_id) = current_local_issuer(server)?;
    let actor = memcore::A2aTransitionActor {
        agent_identity_id,
        connection_id,
    };
    let envelopes = server.with_global_store_read(|store| {
        memcore::db::a2a::peek_a2a_for_project(
            store.connection(),
            &actor,
            &project,
            params.limit.unwrap_or(DEFAULT_STATUS_LIMIT),
            &memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        )
        .map_err(|e| e.to_string())
    })?;
    let messages: Vec<_> = envelopes.into_iter().map(envelope_message_json).collect();
    serde_json::to_string(&serde_json::json!({"contract":"tachi.a2a.v1", "action":"peek", "status":"completed", "messages":messages,
        "consumption_basis":"non_consuming_peek", "grants_authority":false})).map_err(|e| e.to_string())
}

fn receive(server: &MemoryServer, params: TachiA2aParams) -> Result<String, String> {
    if params.recipient_agent_identity_id.is_some()
        || params.subject_ref.is_some()
        || params.text.is_some()
        || params.idempotency_key.is_some()
        || params.ttl_days.is_some()
    {
        return Err("send/respond fields are not accepted for action=receive".into());
    }
    let project = project_key(server)?.ok_or("receive requires a project-bound connection")?;
    let (agent_identity_id, connection_id) = current_local_issuer(server)?;
    let actor = memcore::A2aTransitionActor {
        agent_identity_id,
        connection_id,
    };
    let envelopes = server.with_global_store(|store| {
        memcore::db::a2a::consume_a2a_for_project(
            store.connection_mut(),
            &actor,
            &project,
            params.limit.unwrap_or(DEFAULT_STATUS_LIMIT),
            &memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        )
        .map_err(|e| e.to_string())
    })?;
    let messages: Vec<_> = envelopes.into_iter().map(envelope_message_json).collect();
    serde_json::to_string(&serde_json::json!({"contract":"tachi.a2a.v1", "action":"receive", "status":"completed", "messages":messages,
        "consumption_basis":"delivery_adapter_intake", "grants_authority":false})).map_err(|e| e.to_string())
}

fn discussion_actor(
    server: &MemoryServer,
) -> Result<(memcore::A2aTransitionActor, String), String> {
    let project = project_key(server)?.ok_or("discussion requires a bound project")?;
    let (agent_identity_id, connection_id) = current_local_issuer(server)?;
    Ok((
        memcore::A2aTransitionActor {
            agent_identity_id,
            connection_id,
        },
        project,
    ))
}

// Show activity, never free-form post bodies, when an agent inspects its work.
// The public commons is separate and is always an explicit read.
pub(crate) fn add_board_discussions(
    server: &MemoryServer,
    requested_project: Option<&str>,
    board: &mut serde_json::Value,
) {
    if requested_project.is_some_and(|p| server.session_project().as_deref() != Some(p.trim())) {
        return;
    }
    let profile = server.active_tool_profile();
    if !tachi_hub::tool_visible(
        "tachi_a2a",
        profile,
        crate::server_handler::current_exposed_tool_patterns().as_deref(),
    ) || !tachi_hub::facade_action_allowed("tachi_a2a", Some("feed"), profile)
    {
        return;
    }
    let Ok((actor, project)) = discussion_actor(server) else {
        return;
    };
    let Ok(page) = server
        .with_global_store_read(|store| feed::read(store, &actor, &project, false, None, None, 1))
    else {
        return;
    };
    if let Some(latest) = page["posts"].get(0) {
        board["discussions"] = serde_json::json!({
            "latest_seq":latest["seq"], "latest_thread_id":latest["thread_id"],
            "updated_at":latest["created_at"],"open":{"tool":"tachi_a2a","action":"feed"},
            "grants_authority":false
        });
    }
}

fn subject_allowed(raw: &str) -> bool {
    let Some((kind, value)) = raw.split_once(':') else {
        return false;
    };
    match kind {
        "memory" | "flow" => valid_key(value),
        "issue" => {
            value.len() <= 160
                && value.split_once('#').is_some_and(|(repo, number)| {
                    repo.split_once('/').is_some_and(|(owner, name)| {
                        [owner, name].iter().all(|part| {
                            valid_key(part) && !part.contains('/') && !matches!(*part, "." | "..")
                        })
                    }) && number.bytes().all(|c| c.is_ascii_digit())
                        && number.parse::<u64>().is_ok_and(|id| id > 0)
                })
        }
        _ => false,
    }
}

fn discussion(server: &MemoryServer, params: TachiA2aParams) -> Result<String, String> {
    use TachiA2aAction::{Feed, Post, Reply};
    let (actor, project) = discussion_actor(server)?;
    let shared = params.shared.unwrap_or(false);
    if params.recipient_agent_identity_id.is_some() || params.ttl_days.is_some() {
        return Err("discussions do not accept mail recipients or expiry".into());
    }
    let thread = params.thread_id.as_deref();
    if thread.is_some_and(|id| uuid::Uuid::parse_str(id).is_err()) {
        return Err("invalid thread_id".into());
    }
    let mut result = match params.action {
        Feed => {
            let limit = params.limit.unwrap_or(10);
            if !(1..=32).contains(&limit)
                || params.text.is_some()
                || params.idempotency_key.is_some()
                || params.subject_ref.is_some()
            {
                return Err("feed accepts only thread_id, shared, after and limit (1..=32)".into());
            }
            server.with_global_store_read(|store| {
                feed::read(store, &actor, &project, shared, thread, params.after, limit)
            })?
        }
        Post | Reply => {
            if (params.action == Reply) != thread.is_some()
                || params.after.is_some()
                || params.limit.is_some()
            {
                return Err("only reply requires thread_id; after and limit are read-only".into());
            }
            if let Some(subject) = params.subject_ref.as_deref() {
                if params.action != Post
                    || shared
                    || !subject_allowed(subject)
                    || crate::memory_search_ops::scrub_secrets(subject).1 > 0
                {
                    return Err(
                        "a project post may reference a memory, flow or qualified issue".into(),
                    );
                }
            }
            let text = advisory_text(params.text)?;
            if text.to_ascii_lowercase().contains("<think") {
                return Err("incomplete hidden reasoning block".into());
            }
            let key = required(params.idempotency_key, "idempotency_key")?;
            if !valid_key(&key) {
                return Err("invalid post idempotency_key".into());
            }
            let input = feed::NewPost {
                key: &key,
                text: &text,
                subject_ref: params.subject_ref.as_deref(),
                thread_id: thread,
            };
            server
                .with_global_store(|store| feed::publish(store, &actor, &project, shared, input))?
        }
        _ => unreachable!(),
    };
    result["contract"] = serde_json::json!("tachi.discussions.v1");
    result["action"] = serde_json::json!(params.action);
    result["audience"] = serde_json::json!(if shared { "commons" } else { "project" });
    result["status"] = serde_json::json!("completed");
    result["grants_authority"] = serde_json::json!(false);
    Ok(result.to_string())
}

pub(crate) fn handle_tachi_a2a(
    server: &MemoryServer,
    params: TachiA2aParams,
) -> Result<String, String> {
    match params.action {
        TachiA2aAction::Post | TachiA2aAction::Reply | TachiA2aAction::Feed => {
            discussion(server, params)
        }
        _ if params.thread_id.is_some() || params.after.is_some() || params.shared.is_some() => {
            Err("mail actions do not accept discussion fields".into())
        }
        TachiA2aAction::Respond | TachiA2aAction::Send => respond(server, params),
        TachiA2aAction::Status => status(server, params),
        TachiA2aAction::Receive => receive(server, params),
        TachiA2aAction::Peek => peek(server, params),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::make_server;

    fn respond(text: &str, key: &str) -> TachiA2aParams {
        TachiA2aParams {
            action: TachiA2aAction::Respond,
            recipient_agent_identity_id: Some("agent.recipient".to_string()),
            subject_ref: Some("peer_publication:publication-1".to_string()),
            text: Some(text.to_string()),
            idempotency_key: Some(key.to_string()),
            ttl_days: None,
            limit: None,
            thread_id: None,
            after: None,
            shared: None,
        }
    }

    fn status() -> TachiA2aParams {
        TachiA2aParams {
            action: TachiA2aAction::Status,
            recipient_agent_identity_id: None,
            subject_ref: None,
            text: None,
            idempotency_key: None,
            ttl_days: None,
            limit: None,
            thread_id: None,
            after: None,
            shared: None,
        }
    }

    fn seed_offline_recipient_and_sender(server: &crate::MemoryServer) {
        crate::claims_ops::admit_agent_connection(
            server,
            Some("agent.recipient".to_string()),
            true,
        )
        .expect("historical local recipient admission");
        crate::claims_ops::admit_agent_connection(server, Some("agent.sender".to_string()), true)
            .expect("current local sender admission");
    }

    /// Break caught: accepting an identityless, rejected, or remote current
    /// connection as the sender of a durable response.
    #[test]
    fn respond_requires_exact_current_local_admitted_issuer() {
        let server = make_server();
        let missing = handle_tachi_a2a(&server, respond("hello", "missing"))
            .expect_err("missing admission must fail");
        assert!(missing.contains("issuer"), "{missing}");

        crate::claims_ops::admit_agent_connection(&server, Some("agent.remote".to_string()), false)
            .expect("record unavailable remote admission");
        let unavailable = handle_tachi_a2a(&server, respond("hello", "remote"))
            .expect_err("remote admission must fail");
        assert!(unavailable.contains("unavailable"), "{unavailable}");

        crate::claims_ops::admit_agent_connection(&server, None, true)
            .expect("record rejected identityless admission");
        let rejected = handle_tachi_a2a(&server, respond("hello", "rejected"))
            .expect_err("rejected admission must fail");
        assert!(rejected.contains("rejected"), "{rejected}");
    }

    /// Break caught: replay creating a second row, status exposing body bytes,
    /// or a status read consuming the pending response.
    #[test]
    fn respond_replays_and_status_is_header_only_non_consuming() {
        let server = make_server();
        seed_offline_recipient_and_sender(&server);

        let first: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(&server, respond("review complete", "reply-1"))
                .expect("create response"),
        )
        .unwrap();
        let replay: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(&server, respond("review complete", "reply-1"))
                .expect("replay response"),
        )
        .unwrap();
        assert_eq!(first["envelope_id"], replay["envelope_id"]);
        assert_eq!(first["delivery"], "created");
        assert_eq!(replay["delivery"], "replayed");

        let status_body = handle_tachi_a2a(&server, status()).expect("status");
        assert!(!status_body.contains("review complete"), "{status_body}");
        let status: serde_json::Value = serde_json::from_str(&status_body).unwrap();
        assert_eq!(status["envelopes"][0]["current_state"], "received");
        assert_eq!(
            status["envelopes"][0]["receipts"].as_array().unwrap().len(),
            1
        );
    }

    /// Break caught: storing secret-bearing or over-limit advisory content,
    /// including a rejected write leaving any envelope/receipt residue.
    #[test]
    fn respond_rejects_secret_and_oversize_before_persistence() {
        let server = make_server();
        seed_offline_recipient_and_sender(&server);

        let secret = handle_tachi_a2a(
            &server,
            respond(
                "Authorization: Bearer sk-abc123def456ghi789jkl012mno345",
                "secret",
            ),
        )
        .expect_err("secret-bearing response must fail");
        assert!(secret.contains("secret-bearing"), "{secret}");
        let oversized = handle_tachi_a2a(
            &server,
            respond(
                &"x".repeat(memcore::db::a2a::MAX_A2A_TURN_RESPONSE_BYTES + 1),
                "large",
            ),
        )
        .expect_err("oversized response must fail");
        assert!(oversized.contains("4096"), "{oversized}");

        let counts: (i64, i64) = server
            .with_global_store_read(|store| {
                store
                    .connection()
                    .query_row(
                        "SELECT (SELECT COUNT(*) FROM a2a_envelopes), \
                                (SELECT COUNT(*) FROM a2a_delivery_receipts)",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|error| error.to_string())
            })
            .expect("read rejected-write counts");
        assert_eq!(counts, (0, 0));
    }

    /// Break caught: action-polymorphic fields crossing the closed action
    /// boundary and either mutating on status or silently changing respond.
    #[test]
    fn respond_and_status_refuse_each_others_fields() {
        let server = make_server();
        seed_offline_recipient_and_sender(&server);

        let mut respond_with_limit = respond("review complete", "reply-with-limit");
        respond_with_limit.limit = Some(1);
        let denied = handle_tachi_a2a(&server, respond_with_limit)
            .expect_err("respond must deny status-only limit");
        assert!(denied.contains("only for action=status"), "{denied}");

        let mut status_with_text = status();
        status_with_text.text = Some("must not be stored".to_string());
        let denied = handle_tachi_a2a(&server, status_with_text)
            .expect_err("status must deny respond-only text");
        assert!(
            denied.contains("not accepted for action=status"),
            "{denied}"
        );

        let count: i64 = server
            .with_global_store_read(|store| {
                store
                    .connection()
                    .query_row("SELECT COUNT(*) FROM a2a_envelopes", [], |row| row.get(0))
                    .map_err(|error| error.to_string())
            })
            .expect("read denied action-field count");
        assert_eq!(count, 0);
    }

    #[test]
    fn peek_returns_body_without_consuming_for_subsequent_receive() {
        let (server, _project_db) = crate::tests::make_server_with_project_fixture("a2a-peek");
        server.set_session_identity(Some("test".to_string()), Some("a2a-peek".to_string()), None);
        seed_offline_recipient_and_sender(&server);

        let sent: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(
                &server,
                TachiA2aParams {
                    action: TachiA2aAction::Send,
                    recipient_agent_identity_id: Some("agent.recipient".to_string()),
                    subject_ref: Some("coordination:peek-1".to_string()),
                    text: Some("hello peek body".to_string()),
                    idempotency_key: Some("peek-key-1".to_string()),
                    ttl_days: Some(3),
                    limit: None,
                    thread_id: None,
                    after: None,
                    shared: None,
                },
            )
            .expect("send message"),
        )
        .unwrap();
        let envelope_id = sent["envelope_id"].as_str().unwrap().to_string();

        // Re-bind current local connection as the recipient in the same project.
        crate::claims_ops::admit_agent_connection(
            &server,
            Some("agent.recipient".to_string()),
            true,
        )
        .expect("admit recipient connection");

        let peeked: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(
                &server,
                TachiA2aParams {
                    action: TachiA2aAction::Peek,
                    recipient_agent_identity_id: None,
                    subject_ref: None,
                    text: None,
                    idempotency_key: None,
                    ttl_days: None,
                    limit: Some(5),
                    thread_id: None,
                    after: None,
                    shared: None,
                },
            )
            .expect("peek message"),
        )
        .unwrap();
        assert_eq!(peeked["action"], "peek");
        assert_eq!(peeked["consumption_basis"], "non_consuming_peek");
        assert_eq!(peeked["grants_authority"], false);
        assert_eq!(peeked["messages"].as_array().unwrap().len(), 1);
        assert_eq!(peeked["messages"][0]["envelope_id"], envelope_id);
        assert_eq!(peeked["messages"][0]["body"], "hello peek body");
        assert_eq!(peeked["messages"][0]["current_state"], "received");

        let received: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(
                &server,
                TachiA2aParams {
                    action: TachiA2aAction::Receive,
                    recipient_agent_identity_id: None,
                    subject_ref: None,
                    text: None,
                    idempotency_key: None,
                    ttl_days: None,
                    limit: Some(5),
                    thread_id: None,
                    after: None,
                    shared: None,
                },
            )
            .expect("receive after peek"),
        )
        .unwrap();
        assert_eq!(received["messages"].as_array().unwrap().len(), 1);
        assert_eq!(received["messages"][0]["envelope_id"], envelope_id);
        assert_eq!(received["messages"][0]["body"], "hello peek body");
        assert_eq!(received["messages"][0]["current_state"], "consumed");

        let empty_peek: serde_json::Value = serde_json::from_str(
            &handle_tachi_a2a(
                &server,
                TachiA2aParams {
                    action: TachiA2aAction::Peek,
                    recipient_agent_identity_id: None,
                    subject_ref: None,
                    text: None,
                    idempotency_key: None,
                    ttl_days: None,
                    limit: Some(5),
                    thread_id: None,
                    after: None,
                    shared: None,
                },
            )
            .expect("second peek"),
        )
        .unwrap();
        assert!(empty_peek["messages"].as_array().unwrap().is_empty());
    }
}
