//! Product v49. Rebuild the envelope and all referencing tables together,
//! preserving v1 metadata and receipts byte for byte.
use super::*;

pub(super) const BODY_CHECK: &str = "CHECK (body IS NULL OR (kind IN ('turn_response/v1','coordination/v1') AND length(CAST(body AS BLOB)) BETWEEN 1 AND 4096) OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND length(CAST(body AS BLOB)) BETWEEN 1 AND 32768))";

const ENVELOPES: &str = r#"
CREATE TABLE a2a_envelopes (
    envelope_id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('turn_response/v1','coordination/v1','tachi.remote_job/v1','tachi.remote_job/v2')),
    issuer_agent_identity_id TEXT NOT NULL,
    issuer_admission_id TEXT NOT NULL,
    recipient_agent_identity_id TEXT NOT NULL,
    recipient_admission_id TEXT NOT NULL,
    subject_ref TEXT NOT NULL,
    body TEXT,
    body_digest TEXT NOT NULL CHECK (length(body_digest) = 64 AND body_digest = lower(body_digest) AND body_digest NOT GLOB '*[^0-9a-f]*'),
    issuer_identity_assurance TEXT NOT NULL CHECK ((kind IN ('turn_response/v1','coordination/v1') AND issuer_identity_assurance = 'self_asserted') OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND issuer_identity_assurance = 'verified')),
    recipient_identity_assurance TEXT NOT NULL CHECK (recipient_identity_assurance = 'self_asserted'),
    issuer_trust_domain TEXT NOT NULL CHECK ((kind IN ('turn_response/v1','coordination/v1') AND issuer_trust_domain = 'same_host') OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND length(trim(issuer_trust_domain)) > 0)),
    recipient_trust_domain TEXT NOT NULL CHECK (recipient_trust_domain = 'same_host'),
    issuer_trust_basis TEXT NOT NULL CHECK ((kind IN ('turn_response/v1','coordination/v1') AND issuer_trust_basis = 'current_local_connection') OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND issuer_trust_basis = 'current_verified_mtls_peer')),
    recipient_trust_basis TEXT NOT NULL CHECK ((kind IN ('turn_response/v1','coordination/v1') AND recipient_trust_basis = 'historical_local_admission') OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND recipient_trust_basis = 'current_local_connection')),
    idempotency_key TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    current_state TEXT NOT NULL CHECK ((kind IN ('turn_response/v1','coordination/v1') AND current_state IN ('received','accepted','consumed','expired')) OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND current_state IN ('remote_received','remote_admitted','remote_rejected','remote_started','remote_cancel_requested','remote_completed','remote_failed','remote_canceled') AND state_version >= 1)),
    state_version INTEGER NOT NULL CHECK (state_version > 0),
    canonical_project TEXT NOT NULL DEFAULT '',
    remote_nonce TEXT,
    remote_metadata TEXT,
    UNIQUE (issuer_agent_identity_id, canonical_project, idempotency_key),
    CHECK (length(trim(subject_ref)) > 0),
    CHECK (body IS NULL OR (kind IN ('turn_response/v1','coordination/v1') AND length(CAST(body AS BLOB)) BETWEEN 1 AND 4096) OR (kind IN ('tachi.remote_job/v1','tachi.remote_job/v2') AND length(CAST(body AS BLOB)) BETWEEN 1 AND 32768)),
    CHECK (expires_at > created_at),
    CHECK ((kind = 'turn_response/v1' AND canonical_project = '') OR (kind = 'coordination/v1' AND length(canonical_project) = 64) OR (kind = 'tachi.remote_job/v1' AND substr(canonical_project,1,7) = 'remote:' AND length(canonical_project) > 7)
        OR (kind = 'tachi.remote_job/v2' AND substr(canonical_project,1,17) = 'remote_workspace:' AND length(canonical_project) > 17)),
    CHECK ((kind IN ('turn_response/v1','coordination/v1') AND remote_nonce IS NULL AND remote_metadata IS NULL) OR (kind = 'tachi.remote_job/v1' AND remote_nonce IS NOT NULL AND length(trim(remote_nonce)) > 0 AND remote_metadata IS NOT NULL AND json_valid(remote_metadata) AND json_type(remote_metadata) = 'object' AND json_type(remote_metadata,'$.repository') IS 'text' AND canonical_project = 'remote:' || json_extract(remote_metadata,'$.repository'))
        OR (kind = 'tachi.remote_job/v2' AND remote_nonce IS NOT NULL AND length(trim(remote_nonce)) > 0 AND remote_metadata IS NOT NULL AND json_valid(remote_metadata) AND json_type(remote_metadata) = 'object' AND json_type(remote_metadata,'$.workspace_id') IS 'text' AND length(trim(json_extract(remote_metadata,'$.workspace_id'))) > 0 AND canonical_project = 'remote_workspace:' || json_extract(remote_metadata,'$.workspace_id'))),
    FOREIGN KEY (issuer_agent_identity_id) REFERENCES agent_identities(agent_identity_id),
    FOREIGN KEY (issuer_admission_id) REFERENCES identity_admissions(admission_id),
    FOREIGN KEY (recipient_agent_identity_id) REFERENCES agent_identities(agent_identity_id),
    FOREIGN KEY (recipient_admission_id) REFERENCES identity_admissions(admission_id)
)
"#;

const REMOTE_RUNS: &str = r#"
CREATE TABLE a2a_remote_runs (
    envelope_id TEXT PRIMARY KEY NOT NULL,
    local_run_id TEXT NOT NULL UNIQUE,
    canonical_project TEXT NOT NULL CHECK (length(trim(canonical_project)) > 0),
    local_claim_id TEXT NOT NULL UNIQUE CHECK (length(trim(local_claim_id)) > 0),
    local_claim_version INTEGER NOT NULL CHECK (local_claim_version >= 0),
    repository TEXT,
    job TEXT NOT NULL CHECK (job IN ('review_revision','verify_pr','workspace_agent')),
    head_sha TEXT,
    pull_request INTEGER,
    adapter_kind TEXT NOT NULL CHECK ((job IN ('review_revision','verify_pr') AND adapter_kind IN ('native_review','dgx2_verify_pr')) OR (job = 'workspace_agent' AND adapter_kind = 'native_workspace')),
    policy_profile TEXT NOT NULL CHECK (length(trim(policy_profile)) > 0),
    resource_slot TEXT NOT NULL CHECK (length(trim(resource_slot)) > 0),
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('admitted','started','cancel_requested','completed','failed','canceled')),
    cleanup_state TEXT NOT NULL DEFAULT 'pending' CHECK (cleanup_state IN ('pending','cleaned','failed')),
    external_ref TEXT,
    admitted_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    workspace_id TEXT,
    enrollment_revision INTEGER,
    workspace_operation TEXT,
    baseline_digest TEXT,
    apply_state TEXT,
    CHECK ((job IN ('review_revision','verify_pr')
            AND repository IS NOT NULL AND length(trim(repository)) > 0
            AND head_sha IS NOT NULL AND length(head_sha) IN (40,64) AND head_sha = lower(head_sha) AND head_sha NOT GLOB '*[^0-9a-f]*'
            AND workspace_id IS NULL AND enrollment_revision IS NULL AND workspace_operation IS NULL AND baseline_digest IS NULL AND apply_state IS NULL)
        OR (job = 'workspace_agent' AND repository IS NULL AND head_sha IS NULL
            AND workspace_id IS NOT NULL AND length(trim(workspace_id)) > 0
            AND typeof(enrollment_revision) = 'integer' AND enrollment_revision > 0
            AND workspace_operation IS NOT NULL
            AND (baseline_digest IS NULL OR (length(baseline_digest) = 64 AND baseline_digest = lower(baseline_digest) AND baseline_digest NOT GLOB '*[^0-9a-f]*'))
            AND ((workspace_operation = 'inspect' AND apply_state IS NULL)
                OR (workspace_operation = 'prepare_edit' AND apply_state IS NOT NULL AND apply_state IN ('pending','prepared','failed'))
                OR (workspace_operation = 'apply_edit' AND apply_state IS NOT NULL AND apply_state IN ('pending','prepared','applying','applied','conflict','failed'))))),
    CHECK ((job = 'verify_pr' AND typeof(pull_request) = 'integer' AND pull_request > 0)
        OR (job != 'verify_pr' AND pull_request IS NULL)),
    FOREIGN KEY (envelope_id) REFERENCES a2a_envelopes(envelope_id)
)
"#;

const RESULTS: &str = r#"
CREATE TABLE a2a_remote_workspace_results (
    envelope_id TEXT PRIMARY KEY NOT NULL,
    output TEXT NOT NULL CHECK (length(CAST(output AS BLOB)) <= 65536),
    result_digest TEXT NOT NULL CHECK (length(result_digest) = 64 AND result_digest = lower(result_digest) AND result_digest NOT GLOB '*[^0-9a-f]*'),
    post_apply_digest TEXT CHECK (post_apply_digest IS NULL OR (length(post_apply_digest) = 64 AND post_apply_digest = lower(post_apply_digest) AND post_apply_digest NOT GLOB '*[^0-9a-f]*')),
    changed_files_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(changed_files_json) AND json_type(changed_files_json) = 'array' AND length(CAST(changed_files_json AS BLOB)) <= 16384),
    FOREIGN KEY (envelope_id) REFERENCES a2a_envelopes(envelope_id)
)
"#;

const SUBMISSIONS: &str = r#"
CREATE TABLE a2a_remote_submissions (
    submission_id TEXT PRIMARY KEY NOT NULL,
    origin_agent_identity_id TEXT NOT NULL,
    origin_admission_id TEXT NOT NULL,
    binding TEXT NOT NULL CHECK (json_valid(binding) AND json_type(binding) = 'object'),
    idempotency_key TEXT NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 128),
    nonce TEXT NOT NULL CHECK (length(nonce) BETWEEN 1 AND 128 AND nonce != idempotency_key),
    trust_domain TEXT NOT NULL,
    body TEXT CHECK (body IS NULL OR length(CAST(body AS BLOB)) BETWEEN 1 AND 32768),
    body_digest TEXT NOT NULL CHECK (length(body_digest) = 64 AND body_digest NOT GLOB '*[^0-9a-f]*'),
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    current_state TEXT NOT NULL CHECK (current_state IN ('pending','in_flight','unknown','submitted','working','completed','failed','canceled','refused','blocked')),
    state_version INTEGER NOT NULL CHECK (state_version > 0),
    attempts INTEGER NOT NULL CHECK (attempts BETWEEN 0 AND 3),
    attempt_token TEXT,
    attempt_until TEXT,
    last_error TEXT,
    retry_allowed INTEGER NOT NULL CHECK (retry_allowed IN (0,1)),
    remote_task_id TEXT,
    remote_receipt TEXT CHECK (remote_receipt IS NULL OR (json_valid(remote_receipt) AND length(CAST(remote_receipt AS BLOB)) <= 16384)),
    updated_at TEXT NOT NULL,
    cancel_requested_at TEXT,
    UNIQUE (origin_agent_identity_id, idempotency_key),
    UNIQUE (origin_agent_identity_id, trust_domain, nonce),
    CHECK ((current_state = 'in_flight' AND attempt_token IS NOT NULL AND attempt_until IS NOT NULL AND attempts > 0) OR (current_state != 'in_flight' AND attempt_token IS NULL AND attempt_until IS NULL)),
    CHECK ((current_state IN ('submitted','working','completed','failed','canceled','refused') AND remote_task_id IS NOT NULL AND remote_receipt IS NOT NULL) OR (current_state IN ('pending','blocked') AND remote_task_id IS NULL AND remote_receipt IS NULL) OR (current_state IN ('in_flight','unknown') AND ((remote_task_id IS NULL AND remote_receipt IS NULL) OR (remote_task_id IS NOT NULL AND remote_receipt IS NOT NULL)))),
    CHECK (current_state NOT IN ('pending','blocked') OR attempts = 0),
    CHECK (current_state NOT IN ('unknown','submitted','working','completed','failed','canceled','refused') OR attempts > 0),
    FOREIGN KEY (origin_agent_identity_id) REFERENCES agent_identities(agent_identity_id),
    FOREIGN KEY (origin_admission_id) REFERENCES identity_admissions(admission_id)
)
"#;

const OBJECTS: &[(&str, &str, &str)] = &[
    ("table", "a2a_envelopes", ENVELOPES),
    ("index", "idx_a2a_envelopes_recipient_state", "CREATE INDEX idx_a2a_envelopes_recipient_state ON a2a_envelopes(recipient_agent_identity_id, canonical_project, current_state, expires_at, created_at, envelope_id)"),
    ("index", "idx_a2a_envelopes_issuer_created", "CREATE INDEX idx_a2a_envelopes_issuer_created ON a2a_envelopes(issuer_agent_identity_id, created_at DESC, envelope_id DESC)"),
    ("index", "idx_a2a_remote_sender_key", "CREATE UNIQUE INDEX idx_a2a_remote_sender_key ON a2a_envelopes(issuer_agent_identity_id, idempotency_key) WHERE kind IN ('tachi.remote_job/v1','tachi.remote_job/v2')"),
    ("index", "idx_a2a_remote_sender_nonce", "CREATE UNIQUE INDEX idx_a2a_remote_sender_nonce ON a2a_envelopes(issuer_agent_identity_id, issuer_trust_domain, remote_nonce) WHERE kind IN ('tachi.remote_job/v1','tachi.remote_job/v2')"),
    ("table", "a2a_delivery_receipts", remote_runs::RECEIPTS),
    ("index", "idx_a2a_receipts_envelope_version", "CREATE INDEX idx_a2a_receipts_envelope_version ON a2a_delivery_receipts(envelope_id, envelope_version)"),
    ("table", "a2a_remote_runs", REMOTE_RUNS),
    ("index", "idx_a2a_remote_runs_slot_state", "CREATE INDEX idx_a2a_remote_runs_slot_state ON a2a_remote_runs(resource_slot, lifecycle_state)"),
    ("table", "a2a_remote_submissions", SUBMISSIONS),
    ("table", "a2a_remote_review_results", remote_reviews::TABLE),
    ("table", "a2a_remote_workspace_results", RESULTS),
];

pub(crate) fn migrate_v49_remote_workspace_runs(conn: &Connection) -> Result<(), MemoryError> {
    remote_reviews::validate(conn)?;
    execute_batch_retry(
        conn,
        "DROP INDEX idx_a2a_envelopes_recipient_state;
         DROP INDEX idx_a2a_envelopes_issuer_created;
         DROP INDEX idx_a2a_remote_sender_key;
         DROP INDEX idx_a2a_remote_sender_nonce;
         DROP INDEX idx_a2a_receipts_envelope_version;
         DROP INDEX idx_a2a_remote_runs_slot_state;
         ALTER TABLE a2a_delivery_receipts RENAME TO a2a_delivery_receipts_v48;
         ALTER TABLE a2a_remote_review_results RENAME TO a2a_remote_review_results_v48;
         ALTER TABLE a2a_remote_runs RENAME TO a2a_remote_runs_v48;
         ALTER TABLE a2a_envelopes RENAME TO a2a_envelopes_v48;
         ALTER TABLE a2a_remote_submissions RENAME TO a2a_remote_submissions_v48;",
    )?;
    for (_, _, sql) in OBJECTS {
        execute_batch_retry(conn, sql)?;
    }
    execute_batch_retry(
        conn,
        "INSERT INTO a2a_envelopes SELECT * FROM a2a_envelopes_v48;
         INSERT INTO a2a_delivery_receipts SELECT * FROM a2a_delivery_receipts_v48;
         INSERT INTO a2a_remote_review_results SELECT * FROM a2a_remote_review_results_v48;
         INSERT INTO a2a_remote_runs SELECT *,NULL,NULL,NULL,NULL,NULL FROM a2a_remote_runs_v48;
         INSERT INTO a2a_remote_submissions SELECT *,NULL FROM a2a_remote_submissions_v48;
         DROP TABLE a2a_remote_submissions_v48;
         DROP TABLE a2a_remote_review_results_v48;
         DROP TABLE a2a_remote_runs_v48;
         DROP TABLE a2a_delivery_receipts_v48;
         DROP TABLE a2a_envelopes_v48;",
    )?;
    validate(conn)
}

pub(super) fn validate(conn: &Connection) -> Result<(), MemoryError> {
    remote_runs::validate_objects(conn, 49, OBJECTS, BODY_CHECK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::{catalogue::test_support::with_prefix, read_schema_version};
    use crate::db::schema::inventory::{query_rows, schema_inventory};
    use crate::db::{DbOpenContext, StoreProfile};
    use crate::MemoryStore;

    #[test]
    fn v48_upgrade_preserves_all_mailbox_children_and_origin_intent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgrade.db");
        let path = path.to_str().unwrap();
        let before = with_prefix(48, || {
            let store =
                MemoryStore::open_with_context(path, &DbOpenContext::create_fresh()).unwrap();
            let conn = store.connection();
            assert_eq!(read_schema_version(conn).unwrap(), 48);
            conn.execute_batch(r#"
                INSERT INTO agent_identities(agent_identity_id,created_at) VALUES ('peer','2026-01-01T00:00:00Z');
                INSERT INTO identity_admissions(admission_id,agent_identity_id,connection_id,state,created_at)
                    VALUES('adm','peer','conn','self_asserted','2026-01-01T00:00:00Z');
                INSERT INTO a2a_envelopes VALUES
                    ('local','turn_response/v1','peer','adm','peer','adm','reply','响应',lower(hex(zeroblob(32))),
                     'self_asserted','self_asserted','same_host','same_host','current_local_connection','historical_local_admission',
                     'local-key','2026-01-01','2026-01-02','received',1,'',NULL,NULL);
                WITH jobs(id,state,version) AS (VALUES ('rejected','remote_rejected',2),('review','remote_completed',4))
                INSERT INTO a2a_envelopes
                    SELECT id,'tachi.remote_job/v1','peer','adm','peer','adm','claim','body',lower(hex(zeroblob(32))),
                     'verified','self_asserted','domain','same_host','current_verified_mtls_peer','current_local_connection',
                     id,'2026-01-01','2026-01-02',state,version,'remote:org/repo','nonce-'||id,
                     json_object('repository','org/repo','job','review_revision','head_sha',lower(hex(zeroblob(20))),
                        'origin_claim_id','claim','origin_claim_version',1,'destination_host_id','dest') FROM jobs;
                INSERT INTO a2a_delivery_receipts
                    SELECT envelope_id,envelope_id,state_version,current_state,'peer','adm','self_asserted','same_host',
                      'current_local_connection','2026-01-01',CASE envelope_id WHEN 'rejected' THEN '{"reason":"policy_denied"}'
                      WHEN 'review' THEN '{"local_run_id":"run","outcome":"completed"}' END FROM a2a_envelopes;
                INSERT INTO a2a_remote_runs VALUES
                    ('review','run','project','claim',1,'org/repo','review_revision',lower(hex(zeroblob(20))),NULL,
                     'native_review','policy','slot','completed','cleaned','external','2026-01-01','2026-01-02');
                INSERT INTO a2a_remote_review_results VALUES ('review','保留输出');
                INSERT INTO a2a_remote_submissions
                    (submission_id,origin_agent_identity_id,origin_admission_id,binding,idempotency_key,nonce,trust_domain,
                     body,body_digest,issued_at,expires_at,current_state,state_version,attempts,retry_allowed,updated_at)
                    VALUES('intent','peer','adm','{}','key','nonce','domain','body',lower(hex(zeroblob(32))),
                     '2026-01-01','2026-01-02','pending',1,0,1,'2026-01-01');
            "#).unwrap();
            [
                "a2a_envelopes",
                "a2a_delivery_receipts",
                "a2a_remote_runs",
                "a2a_remote_review_results",
                "a2a_remote_submissions",
            ].map(|table| {
                let columns: String = conn.query_row(
                    "SELECT group_concat(name) FROM (SELECT name FROM pragma_table_info(?1) ORDER BY cid)",
                    [table],
                    |r| r.get(0),
                ).unwrap();
                let sql = format!("SELECT {columns} FROM {table}");
                let rows = query_rows(conn,&sql);
                assert!(!rows.is_empty());
                (sql,rows)
            })
        });
        let store = MemoryStore::open_with_context(
            path,
            &DbOpenContext::open_existing_allow("v49 fixture"),
        )
        .unwrap();
        let conn = store.connection();
        assert_eq!(read_schema_version(conn).unwrap(), 49);
        validate(conn).unwrap();
        for (query, rows) in before {
            assert_eq!(query_rows(conn, &query), rows, "{query}");
        }
        assert!(query_rows(conn, "PRAGMA foreign_key_check").is_empty());
        assert!(query_rows(
            conn,
            "SELECT 1 FROM a2a_remote_submissions WHERE cancel_requested_at IS NOT NULL"
        )
        .is_empty());
        assert!(conn
            .execute("UPDATE a2a_remote_runs SET workspace_id='cross-kind'", [])
            .is_err());
        assert!(conn
            .execute(
                "UPDATE a2a_remote_runs SET job='verify_pr',pull_request=NULL",
                []
            )
            .is_err());
        drop(store);
        MemoryStore::open_with_context(path, &DbOpenContext::open_existing_deny()).unwrap();
    }

    #[test]
    fn current_open_refuses_missing_results_or_drift_without_repair() {
        let dir = tempfile::tempdir().unwrap();
        let drift = REMOTE_RUNS.replace("enrollment_revision > 0", "enrollment_revision >= 0");
        let rebuild = format!(
            "DROP TABLE a2a_remote_runs; {drift};
             CREATE INDEX idx_a2a_remote_runs_slot_state ON a2a_remote_runs(resource_slot, lifecycle_state)"
        );
        for (name, ddl) in [
            ("missing", "DROP TABLE a2a_remote_workspace_results"),
            ("drift", rebuild.as_str()),
        ] {
            let path = dir.path().join(name);
            let path = path.to_str().unwrap();
            drop(MemoryStore::open_with_context(path, &DbOpenContext::create_fresh()).unwrap());
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(ddl).unwrap();
            assert!(validate(&conn).is_err());
            let before = schema_inventory(&conn);
            drop(conn);
            assert!(
                MemoryStore::open_with_context(path, &DbOpenContext::open_existing_deny()).is_err()
            );
            assert_eq!(schema_inventory(&Connection::open(path).unwrap()), before);
        }
    }

    #[test]
    fn portable_fresh_and_reopened_remain_v44_without_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("portable.db");
        for context in [
            DbOpenContext::create_fresh(),
            DbOpenContext::open_existing_deny(),
        ] {
            let store = MemoryStore::open_with_context(
                path.to_str().unwrap(),
                &context.with_exact_profile(StoreProfile::PortableKernel),
            )
            .unwrap();
            let conn = store.connection();
            assert_eq!(read_schema_version(conn).unwrap(), 44);
            assert!(query_rows(
                conn,
                "SELECT name FROM sqlite_schema WHERE type='table' AND name GLOB 'a2a_*'"
            )
            .is_empty());
        }
    }
}
