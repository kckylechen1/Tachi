pub mod a2a;
pub mod adjudication_provenance;
/// tachi#1679: the durable delivery spine — delivery intents plus their
/// append-only event ledger. A receipt plane only: no execution or
/// adjudication table is reachable from it.
#[cfg(feature = "admin")]
pub mod agent_capability;
mod agent_state;
pub mod anchor;
mod audit;
mod common;
mod daily_pipeline;
#[cfg(feature = "admin")]
pub mod delivery_intents;
#[cfg(feature = "admin")]
pub mod dispatch_adjudications;
#[cfg(feature = "admin")]
pub mod dispatch_outcomes;
mod doctor_probe;
/// tachi#1675 PR2: read-side unification of the dispatch and mirror eval
/// spines (design D1). Read-only — it owns the join, never the policy.
#[cfg(feature = "admin")]
pub mod eval_projection;
/// tachi#1675 PR3: full replay of the same ledger by folding the append-only
/// judgment log, ordered by `insertion_seq`. Must agree canonically with
/// `eval_projection`'s incremental read (design D6).
#[cfg(feature = "admin")]
pub mod eval_replay;
mod event_ledger;
#[cfg(feature = "admin")]
pub mod exec_env;
#[cfg(feature = "admin")]
pub mod exec_env_resources;
mod filename;
#[cfg(feature = "admin")]
pub mod foundry_config;
#[cfg(feature = "admin")]
pub mod foundry_jobs;
mod fts_projection;
pub(crate) use fts_projection::acquire_fts_sync_lock;
#[cfg(test)]
pub(crate) use fts_projection::probe_fault;
pub(crate) use fts_projection::{fts_orphans_purged, mark_fts_orphans_purged};
mod gc_candidates;
mod graph;
#[cfg(feature = "admin")]
#[cfg(feature = "admin")]
pub mod harness_session_attachments;
#[cfg(feature = "admin")]
pub mod harness_session_events;
#[cfg(feature = "admin")]
pub mod harness_session_interventions;
#[cfg(feature = "admin")]
mod hub_db;
#[cfg(test)]
pub(crate) mod legacy_schema_fixture;
mod memory_crud;
pub(crate) mod memory_revisions;
pub(crate) use graph::graph_expand_scoped;
pub(crate) use memory_crud::{
    delete_memory_within_tx, restore_archived_revision_with_meta_within_tx, search_vec_with_domains,
};
pub(crate) use memory_crud::{update_enrichment_checked, write_keyword_status};
pub use memory_revisions::MemoryRevision;
pub mod migrations;
#[cfg(feature = "admin")]
pub mod mirror_eval;
/// SQL for tachi#1681's six model-broker catalog tables. `admin`-gated for
/// the same reason `vault_accounts` is: every one of them is
/// `SchemaScope::Product`.
#[cfg(feature = "admin")]
pub mod model_catalog;
mod open;
pub(crate) mod version_policy;
pub use migrations::{PORTABLE_COMPAT_FLOOR, PORTABLE_EXPECTED_SCHEMA_VERSION};
pub(crate) use open::{install_exact_reader_progress, EXACT_PROGRESS_INTERVAL};
pub use version_policy::PORTABLE_OUTPUT_STAMP;
pub use version_policy::{store_profile_stamp, store_version_status, StoreVersionStatus};
pub mod open_context;
// tachi#1643: NOT admin-gated. #1630's premise is a host-owned sync loop with
// no Tachi daemon, so the outbox is portable surface — the same reason the v29
// migration takes no `StoreProfile`.
mod operator_maintenance;
pub mod outbox;
mod recall_cache;
#[cfg(feature = "admin")]
pub mod route_eval;
#[cfg(feature = "admin")]
mod sandbox;
mod sandbox_access;
#[cfg(test)]
pub(crate) use schema::current_store_admission::with_historical_portable_inventory;
mod schema;
pub(crate) mod typed_records;
#[cfg(test)]
pub(crate) use schema::current_store_admission::required_inventory;
#[cfg(test)]
pub(crate) use schema::current_store_admission::validate_admission_schema_integrity;
#[cfg(test)]
pub(crate) use schema::current_store_admission::with_historical_d7;
pub(crate) use schema::current_store_admission::{
    validate_current_schema_presence, validate_current_schema_presence_for_profile,
    validate_portable_schema_shape,
};
#[cfg(test)]
pub(crate) use schema::inventory as schema_inventory;
mod search_generation;
#[cfg(feature = "admin")]
pub mod session_claims;
mod sqlite_extensions;
mod sqlite_vec;
mod state;
mod stats_gc;
pub mod store_identity;
pub mod store_profile;
#[cfg(feature = "admin")]
pub mod vault_accounts;
#[cfg(feature = "admin")]
mod vault_db;
mod verified_admissions;
#[cfg(feature = "admin")]
mod virtual_capability;

pub use agent_state::{get_agent_known_revisions, update_agent_known_state};
pub use anchor::{anchor_id, anchor_path, ensure_anchor, AnchorKind};
pub use audit::{audit_log_insert, audit_log_list};
pub(crate) use common::row_to_entry_indexed;
pub(crate) use common::{escape_like_pattern, normalize_sqlite_as_of};
pub use common::{normalize_utc_iso, normalize_utc_iso_or_now, now_utc_iso, row_to_entry};
pub use daily_pipeline::{
    collect_daily_health_snapshot, count_active_memories, count_consolidated_active_memories,
    count_distinct_access_days, count_distinct_promotion_days, list_eval_evidence,
    list_memory_ids_needing_embedding, list_promotion_candidate_ids, promote_memory_to_durable,
    CategorySourceGroup, DailyHealthDbSnapshot, DuplicateSummaryRow, EvalEvidenceRow,
};
#[cfg(feature = "admin")]
pub use dispatch_adjudications::{
    append_dispatch_adjudication, append_dispatch_adjudication_correction, correction_event_key,
    list_adjudications_for_outcome, outcome_is_adjudicated, DispatchAdjudication,
    DispatchAdjudicationSignature, NewDispatchAdjudication, CORRECTION_EVENT_KEY_PREFIX,
    NOT_REQUIRED_REASONS,
};
#[cfg(feature = "admin")]
pub use dispatch_outcomes::{
    derive_idempotency_key, find_outcome_by_dispatch_id, get_outcome,
    list_outcome_ids_for_dispatch, list_outcomes_by_issue_ref, list_outcomes_by_vendor_window,
    outcome_exists_for_dispatch, upsert_outcome, upsert_outcome_reconciling_terminal_placeholder,
    DispatchOutcomeRow, NewDispatchOutcome, OutcomeEvidenceClass,
};
#[cfg(test)]
pub(crate) use verified_admissions::install_verified_admission_schema;
#[cfg(feature = "admin")]
pub use verified_admissions::{
    get_verified_admission_receipt, has_current_verified_admission,
    is_supported_verified_admission_policy, verified_mtls_key_is_revoked,
    with_current_verified_admission_write, VerifiedAdmissionBinding, VerifiedAdmissionReceipt,
    VERIFIED_ADMISSION_METHOD, VERIFIED_ADMISSION_MTLS_METHOD, VERIFIED_ADMISSION_SCOPE,
    VERIFIED_ADMISSION_VERSION,
};
// The three raw-`Connection` constructors are gated with the accessor pair on
// `MemoryStore` (#1585): a bare connection is a raw-SQL bypass
// of the `store_identity` write-once guards, so the non-test portable surface
// does not get one. The read-only probes below stay portable.
pub use doctor_probe::{
    checkpoint_wal_truncate, count_chunks_rows, count_memories_missing_domain, count_memories_rows,
    count_memories_vec_rows, foundry_job_status_counts, probe_keyword_suspects, schema_version,
    table_exists, FoundryJobStatusCounts, KeywordSuspectProbe,
};
#[cfg(any(feature = "admin", test))]
pub use doctor_probe::{
    freelist_stats, open_for_wal_checkpoint, open_immutable_readonly, open_raw, FreelistStats,
};
pub(crate) use event_ledger::refuse_reserved_supersession_event_type;
pub use event_ledger::{
    continuity_metrics, insert_tachi_event, insert_tachi_event_if_absent, list_tachi_events,
};
pub use filename::{
    convert_legacy_filename_offline, is_memory_db_filename, legacy_copy_marker_path,
    migrate_legacy_filename_if_present, pending_legacy_sidecar, refuse_incomplete_legacy_copy,
    resolve_memory_db_read_path, OfflineFilenameAuthority, OfflineFilenameOutcome,
    LEGACY_MEMORY_DB_FILENAME, MEMORY_DB_FILENAME,
};
pub(crate) use gc_candidates::maintenance_candidates;
pub use gc_candidates::{
    is_terminal_kanban_dispatch, list_memories_by_category_and_path_prefix,
    list_memories_by_path_prefix, CategoryPathPrefixMemoryRow, MaintenanceCandidate,
    MaintenanceCandidateReport, MaintenanceDisposition, MaintenanceReference, MaintenanceScanIssue,
    PathPrefixMemoryRow,
};
pub(crate) use graph::get_supersession_targets;
pub use graph::{
    add_component_governance_edge, add_component_governance_edge_with_provenance, avg_importance,
    close_related_to_fog, count_active_observations, count_same_topic, edge_authority,
    get_contradiction_count, get_edges, get_edges_limited, get_superseded_ids, graph_expand,
    graph_expand_as_of, graph_expand_limited, invalidate_observation, list_observations_for_edge,
    remove_edge, ConfirmedContradictionOutcome, EdgeAuthority, EdgeObservation, EdgeProvenance,
};
pub(crate) use graph::{add_edge, add_edge_with_provenance};
pub(crate) use graph::{row_matches_expected_state, validate_confirmed_contradiction};
#[cfg(feature = "admin")]
pub use harness_session_attachments::{
    attach_harness_session, authorize_harness_session_attachment, get_harness_session_attachment,
    HarnessSessionAttachment, HarnessSessionAttachmentAdmission,
    HarnessSessionAttachmentAuthorization, HarnessSessionAttachmentCapabilities,
    HarnessSessionAttachmentReceipt, HarnessSessionAttachmentSelector,
    HarnessSessionAttachmentState, HarnessSessionHostAdmission, NewHarnessSessionAttachment,
    ACP_CAPABILITY_CLASSES, ACP_SESSION_CAPABILITIES, ACP_TOOL_PROFILES,
    TRUSTED_LOCAL_HOST_DECLARED_BASIS,
};
#[cfg(feature = "admin")]
pub use harness_session_events::{
    get_harness_session_state, get_harness_session_state_with_events, ingest_harness_session_event,
    mark_harness_session_connection, reconnect_harness_session, HarnessSessionCanonicalState,
    HarnessSessionConnectionFact, HarnessSessionConnectionReceipt, HarnessSessionEvent,
    HarnessSessionEventAdmission, HarnessSessionEventDisposition, HarnessSessionEventKind,
    HarnessSessionEventReceipt, HarnessSessionReconnectReceipt, HarnessSessionStateProjection,
    HarnessSessionStateWithEvents, HarnessSessionTerminalOutcome, NewHarnessSessionEvent,
};
#[cfg(feature = "admin")]
pub use harness_session_interventions::{
    advertise_harness_session_capabilities, get_harness_session_intervention,
    record_harness_session_intervention_result, request_harness_session_intervention,
    CapabilitySource, HarnessSessionIntervention, HarnessSessionInterventionAdmission,
    HarnessSessionInterventionDisposition, HarnessSessionInterventionKind,
    HarnessSessionInterventionRequestReceipt, HarnessSessionInterventionResult,
    HarnessSessionInterventionResultReceipt, NewHarnessSessionIntervention,
    NewHarnessSessionInterventionResult,
};
#[cfg(feature = "admin")]
pub(crate) use hub_db::hub_replace_definition;
#[cfg(feature = "admin")]
pub use hub_db::{
    hub_get, hub_list, hub_list_limited, hub_publish_mcp_discovery, hub_record_call_outcome,
    hub_record_feedback, hub_search, hub_search_limited, hub_set_enabled, hub_set_review,
    hub_upsert,
};
#[cfg(test)]
pub(crate) use memory_crud::query_hash;
#[cfg(test)]
pub(crate) use memory_crud::record_access;
pub(crate) use memory_crud::record_access_with_updates;
pub use memory_crud::refuse_retired_sticky_row_within_tx;
#[cfg(test)]
pub(crate) use memory_crud::search_fts_raw_match;
pub(crate) use memory_crud::search_fts_with_normalized_as_of_and_domain;
pub(crate) use memory_crud::search_symbolic_candidates_with_relevance_and_domain;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use memory_crud::supersede_with_metadata_if_expected_state;
pub(crate) use memory_crud::upsert_with_validated_reference_mutations_within_tx_and_metadata_removals;
pub(crate) use memory_crud::wiki_corpus_store_sql_splice;
#[cfg(test)]
pub(crate) use memory_crud::AccessUpdate;
pub use memory_crud::{
    access_event_density, archive_memory, archive_memory_if_revision,
    archive_memory_revision_within_tx, delete, delete_memories_symbolic_fts, fetch_by_ids,
    fetch_by_ids_excluding_store_internal, find_active_wiki_entry_by_path, find_exact_path_text_id,
    get_access_times, get_all, get_use_access_times, is_projection_retired,
    is_reserved_wiki_internal_path, is_user_facing_wiki_entry,
    list_active_wiki_ingest_predecessors, list_by_path, list_by_path_active_unsuperseded,
    list_by_path_recent, list_user_facing_wiki_entries, list_wiki_duplicate_candidates,
    mark_metadata_extraction_attempted, normalize_for_write, record_enrichment_failure,
    record_enrichment_failure_if_revision, record_memory_use, release_event_claim,
    restore_archived_if_revision, restore_archived_revision_within_tx, search_fts,
    search_symbolic_candidates, search_vec, search_vec_with_domain,
    set_keyword_enrichment_pending_if_unset, set_keyword_enrichment_status,
    symbolic_trigram_select_sql, sync_memories_symbolic_fts, try_claim_event,
    update_enrichment_fields, update_with_revision, AccessEventDensity, AccessEventKind,
    IdlessUpsertResult, InsertMemoryResult, NearDuplicateOutcome, NearDuplicatePolicy,
    ValidatedReferenceMutation, MAX_REFERENCE_BYTES, MAX_REFERENCE_HASH_BYTES,
    MAX_REFERENCE_ID_BYTES, MAX_REFERENCE_KIND_BYTES, MAX_REFERENCE_SECTION_BYTES,
    MAX_REFERENCE_TIMESTAMP_BYTES, SYMBOLIC_TRIGRAM_SELECT_SQL_TEMPLATE,
};
pub(crate) use memory_crud::{
    archive_memory_within_tx, archive_with_metadata_if_expected_state,
    find_jaccard_candidate_within_tx, get_active_resource_entry, jaccard_supersession_valid_until,
    merge_jaccard_candidate_within_tx, refuse_reserved_write_identity,
    restore_with_metadata_if_expected_state, update_with_revision_if_expected_state,
};
/// tachi#1446 drift guard for hand-built `memories` test fixtures — see the
/// function's own doc for when a hand-built fixture is legitimate.
#[cfg(test)]
pub(crate) use memory_crud::{
    assert_memories_fixture_matches_select_columns, memory_select_required_columns,
};
pub(crate) use memory_crud::{
    ensure_symbolic_score_function, fetch_by_ids_with_vector_table, fetch_embeddings_by_ids,
    RecallTables,
};
/// tachi#1607 snapshot import: see `memory_crud::snapshot_import`.
pub(crate) use memory_crud::{
    import_snapshot_rows_within_tx, memory_row_exists_within_tx,
    read_snapshot_lifecycle_row_within_tx, read_snapshot_vector_blob_within_tx,
    snapshot_import_fts_mode, SnapshotFtsMode, SnapshotLifecycleRow, SnapshotVectorRow,
};
/// Caller-transaction upsert seam for lifecycle-apply: runs the full upsert
/// body (main row + FTS + vectors + idless semantics) inside a caller-owned
/// `BEGIN IMMEDIATE` transaction. See `memory_crud::upsert_within_tx`.
pub(crate) use memory_crud::{
    insert_if_absent, insert_if_absent_within_tx, insert_rem_operation_if_absent_within_tx, upsert,
    upsert_idless, upsert_within_tx, upsert_within_tx_allowing_reserved_anchor_ids,
};
pub(crate) use memory_crud::{list_by_path_recent_for_recall, list_visible_by_path};
pub(crate) use memory_crud::{refuse_retired_projection_write, MEMORY_SELECT_COLUMNS};
#[cfg(any(test, feature = "test-support"))]
pub use memory_crud::{supersede_memory, supersede_memory_if_revision};
#[cfg(feature = "admin")]
pub use model_catalog::{
    advance_catalog_projection, append_model_deployment_event, get_model_deployment,
    get_model_deployment_health, get_pricing_snapshot, list_all_model_deployment_events,
    list_authoritative_deployments, list_model_alias_bindings, list_model_aliases,
    list_model_deployment_events, list_model_deployment_events_after, list_model_deployments,
    list_model_deployments_by_source, replay_catalog_projection, retire_model_deployment,
    upsert_model_deployment, upsert_pricing_snapshot, DeploymentWrite, PricingSnapshotWrite,
};
/// Public: see `open::ensure_reserved_reference_write_guard`'s doc comment.
pub use open::ensure_reserved_reference_write_guard;
/// Public: benchmarks/diagnostics outside this crate read the process-wide
/// lock-retry backoff counter without needing a tracing subscriber (see
/// `open::lock_retry_backoff_count`'s doc comment).
pub use open::lock_retry_backoff_count;
/// Public: see `open::sqlite_error_is_locked`'s doc comment.
pub use open::sqlite_error_is_locked;
pub(crate) use open::{
    acquire_cross_process_startup_lock, acquire_startup_lock, acquire_startup_lock_until,
    authorize_canonical_supersession_edge_write, authorize_planner_maintenance,
    authorize_reserved_reference_write, authorize_schema_migration, authorize_typed_record_erasure,
    busy_budget_refusal, configure_connection, extend_deadline_for_committed_completion,
    install_authority_row_guards, install_deadline_busy_handler,
    install_reserved_reference_authorizer, open_read_only, open_read_write,
    open_read_write_with_busy_timeout, read_db_file_prefix,
    register_reserved_reference_write_guard, restore_ordinary_busy_policy, retry_memory_locked,
    scoped_sqlite_busy_deadline_at, sqlite_busy_deadline_at, sqlite_busy_deadline_remaining,
    validate_input_trigger_inventory, validate_persistent_trigger_inventory,
    ReservedReferenceWriteAuthorization, ReservedReferenceWriteFlag,
};
pub use open_context::{
    DbOpenContext, MigrationAuthority, OpenIntent, SCHEMA_MIGRATION_LEGACY_ENV,
};
pub(crate) use operator_maintenance::sweep_kanban_gc;
pub(crate) use operator_maintenance::{
    apply_operator_delete_candidate_facts, apply_operator_gc_candidate_facts,
    delete_candidate_facts, gc_candidate_facts, operator_maintenance_authority,
};
pub use operator_maintenance::{
    is_kanban_gc_candidate, DeleteMaintenanceOutcome, GcMaintenanceOutcome, MaintenanceClassFact,
    OperatorMaintenanceCommittedReceiptBinding, OperatorMaintenanceOperation,
    OperatorMaintenancePlanBinding, OPERATOR_DELETE_CLASSES, OPERATOR_GC_CLASSES,
};
/// tachi#1643 durable outbox write/read seams. Crate-internal on purpose: they
/// take a `Transaction`/`Connection`, and the invariant this leaf exists to
/// hold — an event is only ever durable in the same transaction as the object
/// it announces — is enforced by `crate::store::outbox`, which owns the
/// `BEGIN IMMEDIATE` boundary. See `outbox`'s module doc.
pub(crate) use outbox::{
    claim_outbox_events_within_tx, insert_outbox_destination_apply_receipt_within_tx,
    insert_outbox_event_within_tx, insert_resolution_successor_event_within_tx,
    list_outbox_events_by_state, read_outbox_destination_apply_receipt, read_outbox_event,
    read_outbox_health, refuse_invalid_class, refuse_non_canonical_digest,
    refuse_reserved_resolved_class, transition_outbox_event_within_tx,
    transition_outbox_resolved_conflict_within_tx, validate_destination_event_binding,
    ClaimedOutboxRow, OutboxDestinationApplyReceiptRow,
};
pub use outbox::{
    LocalStoreStatus, NewOutboxEvent, OutboxEventRow, OutboxHealth, OutboxState, RemoteSyncStatus,
    MAX_OUTBOX_CLASS_BYTES, OUTBOX_PAYLOAD_DIGEST_HEX_LEN,
};
pub use recall_cache::{
    recall_cache_get, recall_cache_invalidate_all, recall_cache_purge_stale, recall_cache_put,
    recall_cache_record_hit, recall_cache_stats, RecallCacheHit, RecallCacheStats,
};
#[cfg(feature = "admin")]
pub use route_eval::{
    get_eval_rubric_score, get_route_decision_by_dispatch_id, get_route_recommendation,
    insert_eval_rubric_score, insert_route_decision_idempotent, insert_route_recommendation,
    list_eval_rubric_scores, list_route_decisions, EvalRubricScoreRow, NewEvalRubricScore,
    NewRouteDecision, NewRouteRecommendation, RouteDecisionRow, RouteRecommendationRow,
    ASSIGNMENT_MODES, RUBRIC_CONFIDENCE_VALUES, RUBRIC_DIMENSION_VALUES,
    RUBRIC_INDEPENDENCE_BASIS_VALUES, RUBRIC_SUBJECT_KINDS,
};
#[cfg(feature = "admin")]
pub use sandbox::{
    check_sandbox_access, get_sandbox_policy, insert_sandbox_exec_audit, list_sandbox_exec_audit,
    list_sandbox_policies, list_sandbox_rules_for_role, set_sandbox_policy, set_sandbox_rule,
};
#[cfg(not(feature = "admin"))]
pub(crate) use sandbox_access::evaluate_sandbox_access;
#[cfg(feature = "admin")]
pub use sandbox_access::{evaluate_sandbox_access, path_matches_pattern};
#[cfg(test)]
pub(crate) use schema::apply_connection_pragmas;
#[cfg(test)]
pub(crate) use schema::install_reserved_reference_guard;
#[cfg(test)]
pub(crate) use schema::test_hooks as schema_test_hooks;
pub(crate) use schema::{init_private_schema_with_label_mut, init_store_schema_with_label_mut};
pub use schema::{
    init_schema, init_schema_with_label_mut, validate_current_truth_schema, SchemaInitOutcome,
};
#[cfg(test)]
pub(crate) use search_generation::previous_update_trigger_for_tests;
pub use search_generation::{bump_search_generation, search_generation};
pub use sqlite_extensions::enable_simple_auto_extension;
pub use sqlite_vec::{register_sqlite_vec, serialize_f32, try_load_sqlite_vec};
pub(crate) use state::refuse_general_mutation_namespace;
pub use state::{
    backfill_missing_expires_at, delete_state, get_state, insert_state_if_absent,
    list_derived_by_source, list_state, reap_expired_state, save_derived, save_derived_with_id,
    set_state, set_state_if_version, StateRow,
};
#[cfg(any(feature = "admin", test))]
pub use stats_gc::gc_identity_admissions;
pub(crate) use stats_gc::write_gc_archived_receipt;
pub use stats_gc::{
    archive_stale_memories, archive_stale_memories_with_config, gc_tables, stats,
    GC_MEMORY_ARCHIVED_EVENT_TYPE,
};
pub use store_identity::StoreIdentity;
pub use store_profile::{
    ProfileRequirement, StoreProfile, STORE_IDENTITY_NAMESPACE, STORE_PROFILE_KEY, STORE_ROLE_KEY,
};
#[cfg(feature = "admin")]
pub use vault_accounts::{
    append_provider_account_event, find_provider_account_by_auth_ref,
    find_provider_accounts_by_fingerprint, get_account_custody, get_account_custody_by_auth_ref,
    get_provider_account, insert_account_custody, insert_provider_account,
    list_provider_account_aliases, list_provider_account_events, list_provider_accounts,
    record_account_fingerprint, record_provider_account_alias, resolve_auth_ref,
    retire_provider_account, retire_provider_account_alias, update_custody_target,
    vault_pool_members_digest, AccountRetirement, AliasObservation, FingerprintUpdate,
    POOL_MEMBERS_DIGEST_SCHEME,
};
#[cfg(feature = "admin")]
pub(crate) use vault_db::write_vault_access_state;
#[cfg(all(feature = "admin", feature = "test-support"))]
#[doc(hidden)]
pub use vault_db::{install_vault_key_health_write_hook_for_tests, VaultKeyHealthWriteHookGuard};
#[cfg(feature = "admin")]
pub use vault_db::{
    vault_access_state, vault_count_entries, vault_delete_entry, vault_entry_exists,
    vault_get_config, vault_get_entry, vault_get_key_health, vault_get_rotation,
    vault_insert_audit, vault_list_entries, vault_list_entries_by_type,
    vault_list_entry_timestamps, vault_list_key_health, vault_list_rotations, vault_set_config,
    vault_set_rotation, vault_touch_entry, vault_upsert_entry, vault_upsert_key_health,
};
#[cfg(feature = "admin")]
pub use virtual_capability::{vc_list_bindings, vc_upsert_binding};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use schema::pre_b_39;

/// Opt-in observation of the real snapshot importer in unit-test builds.
#[cfg(test)]
pub(crate) mod snapshot_import_measurement {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Instant;

    #[derive(Clone, Default, serde::Serialize)]
    pub(crate) struct Timings {
        pub prewalk_ns: u64,
        pub begin_ns: u64,
        pub row_loop_inclusive_ns: u64,
        pub fts_combined_ns: u64,
        pub receipt_ns: u64,
        pub commit_ns: u64,
        pub fts_calls: usize,
        #[serde(skip)]
        receipt_started: bool,
    }

    #[derive(Clone, Copy)]
    pub(crate) enum Phase {
        Prewalk,
        Begin,
        Rows,
        Fts,
        Receipt,
        Commit,
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Rc<RefCell<Timings>>>> = const { RefCell::new(None) };
    }

    pub(crate) struct Observation {
        timings: Rc<RefCell<Timings>>,
    }

    impl Observation {
        pub(crate) fn start() -> Self {
            let timings = Rc::new(RefCell::new(Timings::default()));
            ACTIVE.with(|active| {
                let mut active = active.borrow_mut();
                assert!(
                    active.is_none(),
                    "nested snapshot observations are unsupported"
                );
                *active = Some(Rc::clone(&timings));
            });
            Self { timings }
        }

        pub(crate) fn finish(self) -> Timings {
            let timings = self.timings.borrow().clone();
            drop(self);
            timings
        }
    }

    impl Drop for Observation {
        fn drop(&mut self) {
            ACTIVE.with(|active| *active.borrow_mut() = None);
        }
    }

    pub(crate) struct Span {
        timings: Rc<RefCell<Timings>>,
        phase: Phase,
        started: Instant,
    }

    /// Lets an owned test connection interrupt actual receipt SQL, after all
    /// writes, without replacing the store's write authorizer.
    pub(crate) fn receipt_started() -> bool {
        ACTIVE.with(|active| {
            active
                .borrow()
                .as_ref()
                .is_some_and(|timings| timings.borrow().receipt_started)
        })
    }

    /// Inactive test calls never read the clock or allocate a timing record.
    pub(crate) fn span(phase: Phase) -> Option<Span> {
        ACTIVE.with(|active| {
            active.borrow().as_ref().map(|timings| {
                if matches!(phase, Phase::Receipt) {
                    timings.borrow_mut().receipt_started = true;
                }
                Span {
                    timings: Rc::clone(timings),
                    phase,
                    started: Instant::now(),
                }
            })
        })
    }

    impl Drop for Span {
        fn drop(&mut self) {
            let elapsed = u64::try_from(self.started.elapsed().as_nanos())
                .expect("snapshot measurement duration fits u64");
            let mut timings = self.timings.borrow_mut();
            match self.phase {
                Phase::Prewalk => timings.prewalk_ns += elapsed,
                Phase::Begin => timings.begin_ns += elapsed,
                Phase::Rows => timings.row_loop_inclusive_ns += elapsed,
                Phase::Fts => {
                    timings.fts_combined_ns += elapsed;
                    timings.fts_calls += 1;
                }
                Phase::Receipt => timings.receipt_ns += elapsed,
                Phase::Commit => timings.commit_ns += elapsed,
            }
        }
    }
}
