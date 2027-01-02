use super::*;
use crate::db::session_claims::{
    insert_local_project_work_claim, record_unverified_admission, NewWorkClaim,
    UnverifiedAdmissionState, WorkClaimMode,
};
use crate::{AgentIdentity, MemoryStore};
use serde_json::json;

fn fixture(store: &MemoryStore) -> (A2aTransitionActor, RemoteSubmissionBinding, String) {
    let conn = store.connection();
    let now = jiff::Timestamp::now();
    crate::insert_agent_identity(
        conn,
        &AgentIdentity {
            agent_identity_id: "origin".into(),
            display_name: None,
            seat: None,
            capability_json: None,
            created_at: now.to_string(),
        },
    )
    .unwrap();
    record_unverified_admission(
        conn,
        "origin-admission",
        "origin",
        "origin-connection",
        UnverifiedAdmissionState::SelfAsserted,
    )
    .unwrap();
    insert_local_project_work_claim(
        conn,
        &NewWorkClaim {
            claim_id: "origin-claim".into(),
            agent_identity_id: "origin".into(),
            session_client: None,
            issue_ref: Some("owner/repo#1940".into()),
            flow_id: None,
            dispatch_id: None,
            branch: "feature".into(),
            worktree_path: "/fixture/worktree".into(),
            declared_file_scope: "src/**".into(),
            role: "executor".into(),
            mode: WorkClaimMode::ReadOnly,
            expected_head: "a".repeat(40),
            lease_expires_at: (now + jiff::SignedDuration::from_mins(20)).to_string(),
            created_at: now.to_string(),
        },
        "origin-connection",
        "owner/repo",
    )
    .unwrap();
    let binding = RemoteSubmissionBinding {
        issuer_id: "issuer-origin".into(),
        canonical_project: "owner/repo".into(),
        destination: "destination".into(),
        destination_host_id: "host-destination".into(),
        destination_key_sha256: "b".repeat(64),
        endpoint: "https://localhost:9443".into(),
        target: RemoteTaskTarget::ReviewRevision {
            repository: "owner/repo".into(),
            head_sha: "a".repeat(40),
        },
        origin_claim_id: "origin-claim".into(),
        origin_claim_version: 0,
    };
    let body = json!({"kind":"tachi.remote_job/v1","sender":"origin","recipient":"destination",
        "trust_domain":"owner:domain","idempotency_key":"frozen-key","nonce":"frozen-nonce",
        "issued_at":now.to_string(),"expires_at":(now + jiff::SignedDuration::from_mins(10)).to_string(),
        "repository":"owner/repo","head_sha":"a".repeat(40),"job":"review_revision",
        "origin_claim":{"claim_id":"origin-claim","transition_version":0},"question":"private selected context"}).to_string();
    (
        A2aTransitionActor {
            agent_identity_id: "origin".into(),
            connection_id: "origin-connection".into(),
        },
        binding,
        body,
    )
}

fn uncertain() -> RemoteSubmissionResult {
    RemoteSubmissionResult::Unknown {
        error_class: "transport_unknown",
        retry_allowed: true,
    }
}

#[test]
fn frozen_submission_survives_reopen_and_rejects_key_or_nonce_rebinding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("origin.db");
    let store = MemoryStore::open(path.to_str().unwrap()).unwrap();
    let (actor, binding, body) = fixture(&store);
    let prepared = prepare_remote_submission(store.connection(), &actor, &binding, &body).unwrap();
    drop(store);
    let store = MemoryStore::open(path.to_str().unwrap()).unwrap();
    let replay = prepare_remote_submission(store.connection(), &actor, &binding, &body).unwrap();
    assert_eq!(prepared.submission_id, replay.submission_id);
    assert_eq!(replay.body.as_deref(), Some(body.as_str()));
    assert!(!serde_json::to_string(&replay)
        .unwrap()
        .contains("private selected context"));
    let mut changed: Value = serde_json::from_str(&body).unwrap();
    changed["question"] = json!("changed private context");
    assert!(
        prepare_remote_submission(store.connection(), &actor, &binding, &changed.to_string())
            .is_err()
    );
    changed["idempotency_key"] = json!("another-key");
    assert!(
        prepare_remote_submission(store.connection(), &actor, &binding, &changed.to_string())
            .is_err()
    );
    let mut other_destination = binding.clone();
    other_destination.endpoint = "https://another.example".into();
    assert!(
        prepare_remote_submission(store.connection(), &actor, &other_destination, &body).is_err()
    );
    assert_eq!(
        store
            .connection()
            .query_row("SELECT COUNT(*) FROM a2a_remote_submissions", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        read_remote_submission(store.connection(), &actor, &prepared.submission_id)
            .unwrap()
            .state_version,
        1
    );
}

#[test]
fn durable_attempt_budget_fences_concurrent_and_late_senders() {
    let store = MemoryStore::open_in_memory().unwrap();
    let (actor, binding, body) = fixture(&store);
    let conn = store.connection();
    let prepared = prepare_remote_submission(conn, &actor, &binding, &body).unwrap();
    let first = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    assert_eq!(first.submission.attempts, 1);
    assert!(reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id
    )
    .unwrap()
    .is_none());
    // A crashed process left its durable reservation; advancing only that
    // fixture deadline exercises the actual recovery path without a sleep.
    conn.execute(
        "UPDATE a2a_remote_submissions SET attempt_until=?1",
        [(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)).to_string()],
    )
    .unwrap();
    let second = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    assert_eq!(second.body, first.body);
    assert_eq!(second.submission.body_digest, first.submission.body_digest);
    assert!(!remote_submission_attempt_is_current(conn, &actor, &first).unwrap());
    assert!(finish_remote_submission(conn, &actor, &first, &uncertain()).is_err());
    assert_eq!(
        finish_remote_submission(conn, &actor, &second, &uncertain())
            .unwrap()
            .current_state,
        "unknown"
    );
    let third = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    let exhausted = finish_remote_submission(conn, &actor, &third, &uncertain()).unwrap();
    assert_eq!(exhausted.attempts, 3);
    assert!(!exhausted.retry_allowed);
    assert_eq!(exhausted.current_state, "unknown");
    assert!(exhausted.remote_task_id.is_none());
    assert!(reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id
    )
    .unwrap()
    .is_none());
}

#[test]
fn claim_revision_is_authoritative_at_reservation_and_after_tls() {
    let store = MemoryStore::open_in_memory().unwrap();
    let (actor, binding, body) = fixture(&store);
    let conn = store.connection();
    let prepared = prepare_remote_submission(conn, &actor, &binding, &body).unwrap();
    let attempt = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    assert!(remote_submission_attempt_is_current(conn, &actor, &attempt).unwrap());
    conn.execute("UPDATE session_claims SET transition_version=transition_version+1 WHERE claim_id='origin-claim'", []).unwrap();
    assert!(remote_submission_attempt_is_current(conn, &actor, &attempt).is_err());
    finish_remote_submission(conn, &actor, &attempt, &uncertain()).unwrap();
    assert!(reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id
    )
    .unwrap()
    .is_none());
    let stopped = read_remote_submission(conn, &actor, &prepared.submission_id).unwrap();
    assert_eq!(stopped.current_state, "unknown");
    assert_eq!(stopped.attempts, 1);
    assert_eq!(
        stopped.last_error.as_deref(),
        Some("origin_authority_changed")
    );
    assert!(stopped.remote_receipt.is_none());
}

#[test]
fn origin_holder_project_head_and_lease_cannot_be_asserted_by_the_request() {
    for change in [
        "UPDATE session_claims SET agent_identity_id=NULL",
        "UPDATE session_claims SET canonical_project='different-project'",
        "UPDATE session_claims SET expected_head='different-head'",
        "UPDATE session_claims SET lease_expires_at='2000-01-01T00:00:00Z'",
        "UPDATE session_claims SET state='released'",
    ] {
        let store = MemoryStore::open_in_memory().unwrap();
        let (actor, binding, body) = fixture(&store);
        store.connection().execute(change, []).unwrap();
        assert!(
            prepare_remote_submission(store.connection(), &actor, &binding, &body).is_err(),
            "{change}"
        );
        assert_eq!(
            store
                .connection()
                .query_row("SELECT COUNT(*) FROM a2a_remote_submissions", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn expiry_is_local_block_or_unknown_and_body_gc_keeps_replay_tombstone() {
    let mut store = MemoryStore::open_in_memory().unwrap();
    let (actor, binding, body) = fixture(&store);
    let prepared = prepare_remote_submission(store.connection(), &actor, &binding, &body).unwrap();
    store
        .connection()
        .execute(
            "UPDATE a2a_remote_submissions SET expires_at='2000-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
    assert!(reserve_remote_submission(
        store.connection(),
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id
    )
    .unwrap()
    .is_none());
    let blocked =
        read_remote_submission(store.connection(), &actor, &prepared.submission_id).unwrap();
    assert_eq!(blocked.current_state, "blocked");
    assert_eq!(blocked.attempts, 0);
    crate::db::gc_tables(
        store.connection_mut(),
        &crate::types::GcConfig::default(),
        crate::db::StoreProfile::TachiFull,
    )
    .unwrap();
    let scrubbed =
        read_remote_submission(store.connection(), &actor, &prepared.submission_id).unwrap();
    assert!(scrubbed.body.is_none());
    assert_eq!(scrubbed.body_digest, prepared.body_digest);
    assert_eq!(scrubbed.idempotency_key, prepared.idempotency_key);
    assert_eq!(scrubbed.nonce, prepared.nonce);
    assert_eq!(scrubbed.binding, prepared.binding);
}

#[test]
fn storage_error_while_rechecking_authority_does_not_stop_the_submission() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let mut store = MemoryStore::open_in_memory().unwrap();
    let (actor, binding, body) = fixture(&store);
    let prepared = prepare_remote_submission(store.connection(), &actor, &binding, &body).unwrap();
    // Refuse only the WorkClaim read of the authority recheck. The store then
    // cannot answer, as with a busy or failing disk; it does not answer "the
    // claim changed".
    store
        .connection_mut()
        .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "session_claims",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
    assert!(matches!(
        reserve_remote_submission(
            store.connection(),
            &actor,
            &binding,
            "owner:domain",
            &prepared.submission_id
        ),
        Err(MemoryError::Sqlite(_))
    ));
    store
        .connection_mut()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();
    let untouched =
        read_remote_submission(store.connection(), &actor, &prepared.submission_id).unwrap();
    assert_eq!(untouched.current_state, "pending");
    assert_eq!(untouched.state_version, prepared.state_version);
    assert_eq!(untouched.attempts, 0);
    assert!(untouched.retry_allowed);
    assert!(untouched.last_error.is_none());
    let attempt = reserve_remote_submission(
        store.connection(),
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    assert_eq!(attempt.submission.attempts, 1);
}

#[test]
fn stored_window_and_attempt_deadline_use_the_canonical_utc_spelling() {
    let store = MemoryStore::open_in_memory().unwrap();
    let (actor, binding, body) = fixture(&store);
    let conn = store.connection();
    // An operator file may spell a live window without a fraction and with a
    // numeric offset instead of `Z`.
    let now = jiff::Timestamp::now();
    let whole_second = |offset: jiff::SignedDuration| {
        let canonical = crate::time_compat::millis_z(now + offset);
        canonical[..canonical.find('.').unwrap()].to_string()
    };
    let issued = whole_second(jiff::SignedDuration::ZERO);
    let expires = whole_second(jiff::SignedDuration::from_mins(5));
    let mut spelled: Value = serde_json::from_str(&body).unwrap();
    spelled["issued_at"] = json!(format!("{issued}Z"));
    spelled["expires_at"] = json!(format!("{expires}+00:00"));
    let prepared = prepare_remote_submission(conn, &actor, &binding, &spelled.to_string()).unwrap();
    assert_eq!(prepared.issued_at, format!("{issued}.000Z"));
    assert_eq!(prepared.expires_at, format!("{expires}.000Z"));
    let (stored_body, stored_updated_at): (Option<String>, String) = conn
        .query_row(
            "SELECT body,updated_at FROM a2a_remote_submissions WHERE submission_id=?1",
            [&prepared.submission_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    // The frozen bytes are the operator's own; only the row's columns are
    // normalized.
    assert_eq!(
        serde_json::from_str::<Value>(stored_body.as_deref().unwrap()).unwrap()["issued_at"],
        json!(format!("{issued}Z"))
    );
    assert_eq!(prepared.updated_at, stored_updated_at);
    assert_eq!(stored_updated_at.len(), 24, "{stored_updated_at}");
    let attempt = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    let stored_until: String = conn
        .query_row(
            "SELECT attempt_until FROM a2a_remote_submissions WHERE submission_id=?1",
            [&prepared.submission_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        attempt.submission.attempt_until.as_deref(),
        Some(stored_until.as_str())
    );
    assert_eq!(stored_until.len(), 24, "{stored_until}");
}

#[test]
fn reconcile_remote_submission_advances_monotonically_without_resending_or_flipping_terminal() {
    let store = MemoryStore::open_in_memory().unwrap();
    let conn = store.connection();
    let (actor, binding, body) = fixture(&store);
    let prepared = prepare_remote_submission(conn, &actor, &binding, &body).unwrap();
    let attempt = reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id,
    )
    .unwrap()
    .unwrap();
    let mk_receipt = |rev: i64, status_state: &str, run_id: &str, receipts: Vec<Value>| {
        json!({
            "id": "remote-task-1",
            "status": {"state": status_state},
            "metadata": {"urn:tachi:a2a:ext:provenance-receipt:v1": {
                "schema_version": "tachi.remote_receipt.v1",
                "task_id": "remote-task-1",
                "input_digest": "a".repeat(64),
                "origin": actor.agent_identity_id,
                "origin_admission_ref": "origin-adm-1",
                "destination": binding.destination,
                "destination_host_id": binding.destination_host_id,
                "trust_domain": "owner:domain",
                "repository": binding.target.git().unwrap().0,
                "head_sha": binding.target.git().unwrap().1,
                "job": binding.target.job(),
                "origin_claim": {"claim_id": binding.origin_claim_id, "transition_version": binding.origin_claim_version},
                "local_claim": {"claim_id": "rclaim-1", "transition_version": 0},
                "local_run_id": run_id,
                "revision": rev,
                "receipts": receipts
            }}
        })
    };
    let r1 = json!({"receipt_id": "rec-1", "revision": 1, "fact": "received"});
    let r2 = json!({"receipt_id": "rec-2", "revision": 2, "fact": "admitted"});
    let r3 = json!({"receipt_id": "rec-3", "revision": 3, "fact": "started"});
    let r4 = json!({"receipt_id": "rec-4", "revision": 4, "fact": "completed"});
    let r5 = json!({"receipt_id": "rec-5", "revision": 5, "fact": "cleanup"});

    let submitted_receipt = mk_receipt(
        2,
        "TASK_STATE_SUBMITTED",
        "rrun-1",
        vec![r1.clone(), r2.clone()],
    );
    let submitted = finish_remote_submission(
        conn,
        &actor,
        &attempt,
        &RemoteSubmissionResult::Accepted {
            state: "submitted",
            task_id: "remote-task-1".into(),
            receipt: submitted_receipt.clone(),
        },
    )
    .unwrap();
    assert_eq!(submitted.current_state, "submitted");
    assert!(!submitted.retry_allowed);
    assert!(reserve_remote_submission(
        conn,
        &actor,
        &binding,
        "owner:domain",
        &prepared.submission_id
    )
    .unwrap()
    .is_none());

    let working_receipt = mk_receipt(
        3,
        "TASK_STATE_WORKING",
        "rrun-1",
        vec![r1.clone(), r2.clone(), r3.clone()],
    );
    let working = reconcile_remote_submission(
        conn,
        &actor,
        &prepared.submission_id,
        "working",
        "remote-task-1",
        &working_receipt,
    )
    .unwrap();
    assert_eq!(working.current_state, "working");

    // Regression to older revision or state is rejected.
    assert!(reconcile_remote_submission(
        conn,
        &actor,
        &prepared.submission_id,
        "submitted",
        "remote-task-1",
        &submitted_receipt,
    )
    .is_err());

    let completed_receipt = mk_receipt(
        4,
        "TASK_STATE_COMPLETED",
        "rrun-1",
        vec![r1.clone(), r2.clone(), r3.clone(), r4.clone()],
    );
    let completed = reconcile_remote_submission(
        conn,
        &actor,
        &prepared.submission_id,
        "completed",
        "remote-task-1",
        &completed_receipt,
    )
    .unwrap();
    assert_eq!(completed.current_state, "completed");

    // Flipping terminal state, swapping local_run_id, rewriting prior receipt, or dropping receipts must fail.
    for forged in [
        (
            "failed",
            mk_receipt(
                5,
                "TASK_STATE_FAILED",
                "rrun-1",
                vec![
                    r1.clone(),
                    r2.clone(),
                    r3.clone(),
                    json!({"receipt_id":"rec-4","revision":4,"fact":"failed"}),
                ],
            ),
        ),
        (
            "completed",
            mk_receipt(
                5,
                "TASK_STATE_COMPLETED",
                "rrun-swapped",
                vec![r1.clone(), r2.clone(), r3.clone(), r4.clone(), r5.clone()],
            ),
        ),
        (
            "completed",
            mk_receipt(
                5,
                "TASK_STATE_COMPLETED",
                "rrun-1",
                vec![
                    r1.clone(),
                    r2.clone(),
                    r3.clone(),
                    json!({"receipt_id":"rec-4-rewritten","revision":4,"fact":"completed"}),
                    r5.clone(),
                ],
            ),
        ),
        (
            "completed",
            mk_receipt(
                5,
                "TASK_STATE_COMPLETED",
                "rrun-1",
                vec![r1.clone(), r2.clone(), r3.clone()],
            ),
        ),
    ] {
        assert!(reconcile_remote_submission(
            conn,
            &actor,
            &prepared.submission_id,
            forged.0,
            "remote-task-1",
            &forged.1,
        )
        .is_err());
    }

    let cleaned_receipt = mk_receipt(
        5,
        "TASK_STATE_COMPLETED",
        "rrun-1",
        vec![r1, r2, r3, r4, r5],
    );
    let cleaned = reconcile_remote_submission(
        conn,
        &actor,
        &prepared.submission_id,
        "completed",
        "remote-task-1",
        &cleaned_receipt,
    )
    .unwrap();
    assert_eq!(cleaned.current_state, "completed");
    assert_eq!(cleaned.remote_receipt, Some(cleaned_receipt));
}

#[test]
fn offline_cancel_survives_reopen_and_fences_unsent_and_in_flight_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("origin.db");
    let path = path.to_str().unwrap();
    let store = MemoryStore::open(path).unwrap();
    let (actor, binding, body) = fixture(&store);
    let conn = store.connection();
    let id = prepare_remote_submission(conn, &actor, &binding, &body)
        .unwrap()
        .submission_id;
    let canceled = mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap();
    assert_eq!(canceled.attempts, 0);
    assert_eq!(canceled.current_state, "pending");
    assert!(canceled.remote_task_id.is_none());
    assert!(canceled.cancel_requested_at.is_some());
    drop(store);
    let store = MemoryStore::open(path).unwrap();
    let conn = store.connection();
    let again = mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap();
    assert_eq!(again.cancel_requested_at, canceled.cancel_requested_at);
    assert_eq!(again.state_version, canceled.state_version);
    assert!(
        reserve_remote_submission(conn, &actor, &binding, "owner:domain", &id)
            .unwrap()
            .is_none()
    );

    for (key, result) in [
        ("uncertain", uncertain()),
        (
            "delivered",
            RemoteSubmissionResult::Accepted {
                state: "working",
                task_id: "remote-id".into(),
                receipt: json!({"id":"remote-id"}),
            },
        ),
    ] {
        let body = body.replace("frozen", key);
        let id = prepare_remote_submission(conn, &actor, &binding, &body)
            .unwrap()
            .submission_id;
        let attempt = reserve_remote_submission(conn, &actor, &binding, "owner:domain", &id)
            .unwrap()
            .unwrap();
        assert!(remote_submission_attempt_is_current(conn, &actor, &attempt).unwrap());
        let intent = mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap();
        assert!(!remote_submission_attempt_is_current(conn, &actor, &attempt).unwrap());
        let finished = finish_remote_submission(conn, &actor, &attempt, &result).unwrap();
        assert_eq!(finished.cancel_requested_at, intent.cancel_requested_at);
        assert!(!finished.retry_allowed);
        assert_eq!(finished.remote_task_id.is_some(), key == "delivered");
        assert!(
            reserve_remote_submission(conn, &actor, &binding, "owner:domain", &id)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn workspace_cancel_fences_unsent_and_recovers_a_crashed_attempt_even_after_prior_intent() {
    let store = MemoryStore::open_in_memory().unwrap();
    let conn = store.connection();
    let (actor, mut binding, body) = fixture(&store);
    binding.target = RemoteTaskTarget::WorkspaceAgent {
        workspace_id: "desk".into(),
        enrollment_revision: 7,
        workspace_operation: crate::db::a2a::RemoteWorkspaceOperation::Inspect,
        baseline_digest: None,
    };
    let mut body: Value = serde_json::from_str(&body).unwrap();
    let fields = body.as_object_mut().unwrap();
    for field in ["repository", "head_sha", "question"] {
        fields.remove(field);
    }
    fields.extend(
        serde_json::to_value(&binding.target)
            .unwrap()
            .as_object()
            .unwrap()
            .clone(),
    );
    body["kind"] = json!("tachi.remote_job/v2");
    body["prompt"] = json!("Inspect trace");
    assert!(prepare_remote_submission(conn, &actor, &binding, &body.to_string()).is_err());
    conn.execute("UPDATE session_claims SET expected_head='workspace:desk@rev:7' WHERE claim_id='origin-claim'", []).unwrap();
    let mut changed = body.clone();
    changed["enrollment_revision"] = json!(8);
    assert!(prepare_remote_submission(conn, &actor, &binding, &changed.to_string()).is_err());
    let prepare = |key: &str| {
        prepare_remote_submission(
            conn,
            &actor,
            &binding,
            &body.to_string().replace("frozen", key),
        )
        .unwrap()
        .submission_id
    };
    let reserve =
        |id: &str| reserve_remote_submission(conn, &actor, &binding, "owner:domain", id).unwrap();
    let id = prepare("pending");
    let blocked = mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap();
    assert_eq!(blocked.current_state, "blocked");
    assert_eq!(blocked.last_error.as_deref(), Some("canceled_before_send"));
    assert!(blocked.cancel_requested_at.is_some() && !blocked.retry_allowed);
    assert!(reserve(&id).is_none());

    for key in ["cancel-first", "expire-first", "exhaust"] {
        let id = prepare(key);
        if key == "exhaust" {
            for _ in 0..2 {
                finish_remote_submission(conn, &actor, &reserve(&id).unwrap(), &uncertain())
                    .unwrap();
            }
        }
        let attempt = reserve(&id).unwrap();
        if key == "cancel-first" {
            mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap();
        }
        conn.execute("UPDATE a2a_remote_submissions SET attempt_until='2000-01-01T00:00:00Z' WHERE submission_id=?1", [&id]).unwrap();
        let current = if key == "expire-first" {
            mark_remote_submission_cancel_requested(conn, &actor, &id).unwrap()
        } else {
            read_remote_submission(conn, &actor, &id).unwrap()
        };
        assert_eq!(current.current_state, "unknown");
        assert_eq!(current.last_error.as_deref(), Some("attempt_lease_expired"));
        assert_eq!(current.cancel_requested_at.is_some(), key != "exhaust");
        assert!(current.attempt_until.is_none() && !current.retry_allowed);
        assert!(reserve(&id).is_none());
        assert!(finish_remote_submission(conn, &actor, &attempt, &uncertain()).is_err());
        let receipt = json!({"id":"found", "metadata":{(V2):{"revision":2, "input_digest":current.body_digest}}});
        let bound =
            reconcile_remote_submission(conn, &actor, &id, "submitted", "found", &receipt).unwrap();
        assert_eq!(bound.remote_task_id.as_deref(), Some("found"));
        assert_eq!(bound.cancel_requested_at, current.cancel_requested_at);
    }
}
