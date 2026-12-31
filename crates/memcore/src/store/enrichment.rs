//! Enrichment, FTS, and vector maintenance methods on [`MemoryStore`].

use crate::{
    db, error::MemoryError, time_compat::millis_z, types::ExpectedMemoryState, DomainFilter,
    MemoryStore, VectorBackfillEntry, VectorBackfillScope,
};
use jiff::Timestamp;
use rusqlite::{params, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingGeneration {
    pub provider: String,
    pub model: String,
    pub dimensions: usize,
    pub input_version: u32,
    pub summary_first: bool,
}

pub(super) fn delete_embedding_generation(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> Result<(), MemoryError> {
    tx.execute(
        "DELETE FROM hard_state WHERE namespace = 'portable_embedding_gen' AND key = ?1",
        [id],
    )?;
    Ok(())
}

pub(super) fn clear_embedding(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<(), MemoryError> {
    if db::table_exists(tx, "memories_vec")? {
        tx.execute("DELETE FROM memories_vec WHERE id = ?1", [id])?;
    }
    delete_embedding_generation(tx, id)
}

// Compare only the input policy and provider spec. A metadata-only edit may
// advance the note revision without changing the embedded document.
fn mismatched_generation_from(scope: VectorBackfillScope) -> String {
    let eligible = crate::vector_backfill::vector_backfill_eligible_where(scope, true);
    let fields = "'$.provider', '$.model', '$.dimensions', '$.input_version', '$.summary_first'";
    format!(
        "FROM memories m
             JOIN hard_state h ON h.namespace = 'portable_embedding_gen' AND h.key = m.id
             JOIN memories_vec v ON v.id = m.id
             WHERE {eligible}
               AND (?1 IS NULL OR m.domain IN (SELECT value FROM json_each(?1)))
               AND json_extract(h.value_json, {fields}) != json_extract(?2, {fields})"
    )
}

pub const ENRICHMENT_AUTH_RETRY_MAX_ATTEMPTS: i64 = 3;

// The server stamps this on filed short writes. Older rows and imports
// without a policy keep their original backfill and recovery behavior.
const EMBEDDING_ONLY_SQL: &str = "COALESCE(json_extract(
    CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,
    '$.provenance.enrichment_policy'), '') = 'embedding_only'";

/// SQL form of [`metadata_extraction_pending`] over a `memories` row. A list
/// column counts as empty unless it is a valid, non-empty JSON array of
/// strings, matching
/// how rows are parsed into `MemoryEntry`.
pub(crate) const METADATA_EXTRACTION_PENDING_SQL: &str = "(\
     CASE WHEN json_valid(COALESCE(keywords, '')) \
          THEN json_type(keywords) = 'array' AND json_array_length(keywords) > 0 \
              AND NOT EXISTS (SELECT 1 FROM json_each(keywords) WHERE type <> 'text') \
          ELSE 0 END = 0 \
     OR (CASE WHEN json_valid(COALESCE(entities, '')) \
              THEN json_type(entities) = 'array' AND json_array_length(entities) > 0 \
              AND NOT EXISTS (SELECT 1 FROM json_each(entities) WHERE type <> 'text') \
              ELSE 0 END = 0 \
         AND json_extract(CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END, \
             '$.enrichment.invocations.metadata') IS NULL \
         AND COALESCE(json_extract(CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END, \
             '$.enrichment.metadata_status'), '') <> 'attempted'))";

/// Whether LLM keyword/entity extraction is still owed for a row.
///
/// Caller-supplied keywords (tags) do not count as extraction: a row with
/// keywords but no entities, no recorded metadata invocation and no
/// `metadata_status = "attempted"` marker still gets extracted, and the
/// extracted keywords are merged after the caller's.
pub fn metadata_extraction_pending(
    keywords: &[String],
    entities: &[String],
    metadata: &serde_json::Value,
) -> bool {
    keywords.is_empty()
        || (entities.is_empty()
            && metadata
                .pointer("/enrichment/invocations/metadata")
                .is_none_or(serde_json::Value::is_null)
            && !metadata_extraction_attempted(metadata))
}

/// Whether a row carries the "extraction ran, nothing new" marker.
pub fn metadata_extraction_attempted(metadata: &serde_json::Value) -> bool {
    metadata
        .pointer("/enrichment/metadata_status")
        .and_then(serde_json::Value::as_str)
        == Some("attempted")
}

/// Persisted model-invocation receipts paired with the generated enrichment
/// fields that they produced.
///
/// The values are serialized forms of tachi-llm's
/// `PersistedModelInvocationReceiptV1`; MemCore deliberately does not mirror
/// that schema. A receipt is accepted only alongside the generated field for
/// its stage, inside the same revision-checked transaction.
#[derive(Debug, Default, Clone, Copy)]
pub struct EnrichmentInvocationReceipts<'a> {
    pub summary: Option<&'a serde_json::Value>,
    pub metadata: Option<&'a serde_json::Value>,
    pub keywords: Option<&'a serde_json::Value>,
}

/// A row selected by [`MemoryStore::entries_missing_metadata`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataBackfillRow {
    pub id: String,
    pub text: String,
    pub keywords: Vec<String>,
    pub entities: Vec<String>,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrichmentRetryCandidate {
    pub id: String,
    pub text: String,
    pub auto_chunked: bool,
    pub summary: String,
    pub keywords: Vec<String>,
    pub entities: Vec<String>,
    pub revision: i64,
    pub needs_embedding: bool,
    pub embedding_only: bool,
    pub needs_summary: bool,
    pub needs_metadata: bool,
    pub failed_stage: String,
    pub attempts: i64,
    pub max_attempts: i64,
}

/// One operator-inspected summary-backfill candidate row, fetched by exact id.
///
/// `text` is the full stored body; callers that report plans must not echo it
/// into operator-facing output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryBackfillRow {
    pub id: String,
    pub text: String,
    pub has_summary: bool,
    pub archived: bool,
    pub revision: i64,
}

fn now_utc_iso() -> String {
    millis_z(Timestamp::now())
}

fn retry_backoff_until(next_attempt: i64) -> String {
    let attempt = next_attempt.clamp(1, ENRICHMENT_AUTH_RETRY_MAX_ATTEMPTS);
    let seconds = 60_i64.saturating_mul(1_i64 << (attempt - 1));
    millis_z(Timestamp::now() + jiff::SignedDuration::from_secs(seconds))
}

pub(crate) fn parse_json_string_list(raw: String) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
}

impl MemoryStore {
    /// Revision-checked update used for optimistic locking in merge flows.
    #[allow(clippy::too_many_arguments)]
    pub fn update_with_revision(
        &mut self,
        id: &str,
        new_text: &str,
        new_summary: &str,
        new_source: &str,
        new_metadata: &serde_json::Value,
        new_vec: Option<&[f32]>,
        expected_revision: i64,
    ) -> Result<bool, MemoryError> {
        if crate::namespace::is_reserved_wiki_rem_id(id) {
            return Err(MemoryError::InvalidArg(format!(
                "invariant: reserved REM operation {id} cannot be revision-updated through a generic enrichment seam"
            )));
        }
        let metadata_json = serde_json::to_string(new_metadata)?;
        let vec_blob = if self.vec_available {
            new_vec.map(db::serialize_f32)
        } else {
            None
        };

        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("update_with_revision", &db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::update_with_revision(
                &mut self.conn,
                id,
                new_text,
                new_summary,
                new_source,
                &metadata_json,
                vec_blob.as_deref(),
                expected_revision,
            )
        })
    }

    /// Apply an ordinary revision update only when a typed complete-state
    /// snapshot still matches under the same `BEGIN IMMEDIATE` transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn update_with_revision_if_expected_state(
        &mut self,
        id: &str,
        new_text: &str,
        new_summary: &str,
        new_source: &str,
        new_metadata: &serde_json::Value,
        new_vec: Option<&[f32]>,
        expected: &ExpectedMemoryState,
    ) -> Result<bool, MemoryError> {
        if crate::namespace::is_reserved_wiki_rem_id(id) {
            return Err(MemoryError::InvalidArg(format!(
                "invariant: reserved REM operation {id} cannot be revision-updated through a generic enrichment seam"
            )));
        }
        let metadata_json = serde_json::to_string(new_metadata)?;
        let vec_blob = if self.vec_available {
            new_vec.map(db::serialize_f32)
        } else {
            None
        };
        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("update_with_revision_if_expected_state", &db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::update_with_revision_if_expected_state(
                &mut self.conn,
                id,
                new_text,
                new_summary,
                new_source,
                &metadata_json,
                vec_blob.as_deref(),
                expected,
            )
        })
    }

    /// Atomically write final migration metadata and supersede an exact source
    /// state. A mismatch performs zero writes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn supersede_with_metadata_if_expected_state(
        &mut self,
        id: &str,
        superseded_by: &str,
        new_metadata: &serde_json::Value,
        expected: &ExpectedMemoryState,
    ) -> Result<bool, MemoryError> {
        if crate::namespace::is_reserved_wiki_rem_id(id) {
            return Err(MemoryError::InvalidArg(format!(
                "invariant: reserved REM operation {id} cannot be superseded through a migration seam"
            )));
        }
        let metadata_json = serde_json::to_string(new_metadata)?;
        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked(
            "supersede_with_metadata_if_expected_state",
            &db_label,
            || {
                let _authorization = db::authorize_reserved_reference_write(&authorization)?;
                db::supersede_with_metadata_if_expected_state(
                    &mut self.conn,
                    id,
                    superseded_by,
                    &metadata_json,
                    expected,
                )
            },
        )
    }

    /// Atomically archive an exact deterministic occupant and replace its
    /// migration metadata. The row is retained for audit and replay diagnosis.
    pub fn archive_with_metadata_if_expected_state(
        &mut self,
        id: &str,
        new_metadata: &serde_json::Value,
        expected: &ExpectedMemoryState,
    ) -> Result<bool, MemoryError> {
        if crate::namespace::is_reserved_wiki_rem_id(id) {
            return Err(MemoryError::InvalidArg(format!(
                "invariant: reserved REM operation {id} cannot be archived through a migration seam"
            )));
        }
        let metadata_json = serde_json::to_string(new_metadata)?;
        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("archive_with_metadata_if_expected_state", &db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::archive_with_metadata_if_expected_state(
                &mut self.conn,
                id,
                &metadata_json,
                expected,
            )
        })
    }

    /// Atomically restore an exact archived occupant to the active lifecycle
    /// and replace its migration metadata in the same transaction. Inverse of
    /// [`MemoryStore::archive_with_metadata_if_expected_state`], used by the
    /// Wiki corpus in-band repair of rows a sibling-worker race archived.
    pub fn restore_with_metadata_if_expected_state(
        &mut self,
        id: &str,
        new_metadata: &serde_json::Value,
        expected: &ExpectedMemoryState,
    ) -> Result<bool, MemoryError> {
        if crate::namespace::is_reserved_wiki_rem_id(id) {
            return Err(MemoryError::InvalidArg(format!(
                "invariant: reserved REM operation {id} cannot be restored through a migration seam"
            )));
        }
        let metadata_json = serde_json::to_string(new_metadata)?;
        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("restore_with_metadata_if_expected_state", &db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::restore_with_metadata_if_expected_state(
                &mut self.conn,
                id,
                &metadata_json,
                expected,
            )
        })
    }

    /// Update only enrichment fields (summary, vector, keywords, entities) with revision check.
    /// Returns false if revision mismatch (entry was updated since enrichment started).
    pub fn update_enrichment_fields(
        &mut self,
        id: &str,
        new_summary: Option<&str>,
        new_vec: Option<&[f32]>,
        new_keywords: Option<&[String]>,
        new_entities: Option<&[String]>,
        expected_revision: i64,
    ) -> Result<bool, MemoryError> {
        self.update_enrichment_fields_with_receipts(
            id,
            new_summary,
            new_vec,
            new_keywords,
            new_entities,
            expected_revision,
            EnrichmentInvocationReceipts::default(),
        )
    }

    pub fn clear_embedding_if_revision(
        &mut self,
        id: &str,
        expected_revision: i64,
    ) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE id = ?1 AND revision = ?2)",
            params![id, expected_revision],
            |row| row.get(0),
        )?;
        if current {
            clear_embedding(&tx, id)?;
        }
        tx.commit()?;
        Ok(current)
    }

    pub fn update_embedding_with_generation_if_current(
        &mut self,
        entry: &crate::MemoryEntry,
        vector: &[f32],
        generation: &EmbeddingGeneration,
    ) -> Result<bool, MemoryError> {
        if !self.vec_available {
            return Ok(false);
        }
        if generation.dimensions != vector.len() {
            return Err(MemoryError::InvalidArg(
                "embedding dimensions do not match generation".into(),
            ));
        }
        let mut stamp = serde_json::to_value(generation)?;
        stamp["revision"] = entry.revision.into();
        let stamp = serde_json::to_string(&stamp)?;
        let blob = db::serialize_f32(vector);
        db::retry_memory_locked("update_embedding_with_generation", &self.db_label, || {
            let _authorization =
                db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            db::refuse_retired_sticky_row_within_tx(&tx, &entry.id, "enriched")?;
            // Keep search-cache invalidation on the memories update trigger, including
            // re-embeddings where no note fields or revision change.
            let now = db::now_utc_iso();
            let current = tx.execute(
                "UPDATE memories SET updated_at = ?6 WHERE id = ?1 AND revision = ?2
                 AND domain IS ?3 AND text = ?4 AND summary = ?5",
                params![
                    entry.id,
                    entry.revision,
                    entry.domain,
                    entry.text,
                    entry.summary,
                    now
                ],
            )?;
            if current == 0 {
                return Ok(false);
            }
            // vec0 does not support upsert.
            tx.execute("DELETE FROM memories_vec WHERE id = ?1", [&entry.id])?;
            tx.execute(
                "INSERT INTO memories_vec(id, embedding) VALUES (?1, ?2)",
                params![entry.id, blob],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO hard_state (namespace, key, value_json, updated_at)
                 VALUES ('portable_embedding_gen', ?1, ?2, ?3)",
                params![entry.id, stamp, now],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn count_mismatched_embedding_generations_scoped(
        &self,
        scope: VectorBackfillScope,
        domains: &DomainFilter,
        expected: &EmbeddingGeneration,
    ) -> Result<usize, MemoryError> {
        domains.validate()?;
        let count: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) {}", mismatched_generation_from(scope)),
            params![
                domains.names().map(crate::search::domain_json),
                serde_json::to_string(expected)?
            ],
            |row| row.get(0),
        )?;
        usize::try_from(count).map_err(|_| {
            MemoryError::Internal(format!(
                "embedding generation mismatch count out of range: {count}"
            ))
        })
    }

    pub fn mismatched_embedding_generation_entries_scoped(
        &self,
        scope: VectorBackfillScope,
        limit: Option<usize>,
        domains: &DomainFilter,
        expected: &EmbeddingGeneration,
    ) -> Result<Vec<VectorBackfillEntry>, MemoryError> {
        domains.validate()?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT m.id, m.text, m.summary, m.revision, m.domain {} {} LIMIT ?3",
            mismatched_generation_from(scope),
            crate::embed_config::embed_selection_order_by("m.")
        ))?;
        let rows = stmt.query_map(
            params![
                domains.names().map(crate::search::domain_json),
                serde_json::to_string(expected)?,
                limit.and_then(|n| i64::try_from(n).ok()).unwrap_or(-1)
            ],
            |row| {
                Ok(VectorBackfillEntry {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    summary: row.get(2)?,
                    revision: row.get(3)?,
                    domain: row.get(4)?,
                })
            },
        )?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// A replacement row can reuse a revision. Verify the document and domain
    /// under the enrichment writer lock before attaching a provider result.
    pub fn update_embedding_if_current(
        &mut self,
        entry: &crate::MemoryEntry,
        vector: &[f32],
    ) -> Result<bool, MemoryError> {
        if !self.vec_available {
            return Ok(false);
        }
        let blob = db::serialize_f32(vector);
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("update_enrichment_fields", &self.db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::update_enrichment_checked(
                &mut self.conn,
                &entry.id,
                None,
                Some(&blob),
                None,
                None,
                entry.revision,
                Some(entry),
                None,
                None,
                None,
            )
        })
    }

    /// Update enrichment fields and their successful model invocation receipts
    /// under one revision-checked SQLite transaction.
    ///
    /// A receipt without its corresponding generated field is rejected. This
    /// prevents a skipped or empty model stage from becoming a receipt-only
    /// success record.
    #[allow(clippy::too_many_arguments)]
    pub fn update_enrichment_fields_with_receipts(
        &mut self,
        id: &str,
        new_summary: Option<&str>,
        new_vec: Option<&[f32]>,
        new_keywords: Option<&[String]>,
        new_entities: Option<&[String]>,
        expected_revision: i64,
        receipts: EnrichmentInvocationReceipts<'_>,
    ) -> Result<bool, MemoryError> {
        let vec_blob = if self.vec_available {
            new_vec.map(db::serialize_f32)
        } else {
            None
        };
        let summary_receipt = receipts.summary.map(serde_json::to_string).transpose()?;
        let metadata_receipt = receipts.metadata.map(serde_json::to_string).transpose()?;
        let keywords_receipt = receipts.keywords.map(serde_json::to_string).transpose()?;
        let db_label = self.db_label.clone();
        let authorization = self.reserved_reference_write.clone();
        db::retry_memory_locked("update_enrichment_fields", &db_label, || {
            let _authorization = db::authorize_reserved_reference_write(&authorization)?;
            db::update_enrichment_fields(
                &mut self.conn,
                id,
                new_summary,
                vec_blob.as_deref(),
                new_keywords,
                new_entities,
                expected_revision,
                summary_receipt.as_deref(),
                metadata_receipt.as_deref(),
                keywords_receipt.as_deref(),
            )
        })
    }

    /// Record an asynchronous enrichment failure on the memory metadata.
    pub fn record_enrichment_failure(
        &self,
        id: &str,
        stage: &str,
        error: &str,
    ) -> Result<(), MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::record_enrichment_failure(&self.conn, id, stage, error)
    }

    /// Record an asynchronous enrichment failure only when the row is still
    /// at `expected_revision`. Returns `false` — with the row untouched —
    /// when a concurrent writer moved it on, so a stale sweep observation
    /// cannot pollute the new revision's metadata or `updated_at`.
    pub fn record_enrichment_failure_if_revision(
        &self,
        id: &str,
        stage: &str,
        error: &str,
        expected_revision: i64,
    ) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::record_enrichment_failure_if_revision(&self.conn, id, stage, error, expected_revision)
    }

    /// Mark that metadata extraction ran at `expected_revision` and produced
    /// nothing to write. Returns `false` on a revision mismatch.
    pub fn mark_metadata_extraction_attempted(
        &self,
        id: &str,
        expected_revision: i64,
    ) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::mark_metadata_extraction_attempted(&self.conn, id, expected_revision)
    }

    /// Set write-side keyword enrichment status (`enriched`/`pending`/`skipped`/`failed`).
    pub fn set_keyword_enrichment_status(&self, id: &str, status: &str) -> Result<(), MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::set_keyword_enrichment_status(&self.conn, id, status)
    }

    /// The worker and queue must never stamp another revision's keyword state.
    pub fn set_keyword_enrichment_status_if_revision(
        &self,
        id: &str,
        status: &str,
        revision: i64,
    ) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::write_keyword_status(&self.conn, id, status, Some(revision), status == "pending")
    }

    /// Stamp `keywords_status=pending` only when current status is absent or already
    /// pending — never overwrite a terminal status (`enriched`/`skipped`/`failed`).
    pub fn set_keyword_enrichment_pending_if_unset(&self, id: &str) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        db::set_keyword_enrichment_pending_if_unset(&self.conn, id)
    }

    /// Claim failed auth-class enrichment rows for retry after a vault unlock.
    ///
    /// Retry state lives in metadata, so no schema migration is needed: each
    /// claim increments `enrichment.retry.attempts` and pushes
    /// `next_retry_at` forward with bounded exponential backoff.
    pub fn claim_auth_failed_enrichment_retries(
        &mut self,
        limit: usize,
    ) -> Result<Vec<EnrichmentRetryCandidate>, MemoryError> {
        Ok(self
            .claim_auth_failed_enrichment_retries_with_provenance(limit)?
            .into_iter()
            .map(|(candidate, _)| candidate)
            .collect())
    }

    /// Also return whether each stored summary predates the current body.
    pub fn claim_auth_failed_enrichment_retries_with_provenance(
        &mut self,
        limit: usize,
    ) -> Result<Vec<(EnrichmentRetryCandidate, bool)>, MemoryError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let now = now_utc_iso();
        let max_attempts = ENRICHMENT_AUTH_RETRY_MAX_ATTEMPTS;
        let limit = limit.min(256) as i64;
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let rows = {
            let mut stmt = tx.prepare(&format!(
                r#"SELECT
                     id,
                     text,
                     summary,
                     keywords,
                     entities,
                     revision,
                     CASE WHEN id NOT IN (SELECT id FROM memories_vec) THEN 1 ELSE 0 END,
                     CASE WHEN trim(summary) = '' THEN 1 ELSE 0 END,
                     CASE WHEN {METADATA_EXTRACTION_PENDING_SQL} THEN 1 ELSE 0 END,
                     COALESCE(json_extract(metadata, '$.enrichment.failed_stage'), ''),
                     COALESCE(CAST(json_extract(metadata, '$.enrichment.retry.attempts') AS INTEGER), 0),
                     COALESCE(CAST(json_extract(metadata, '$.enrichment.retry.max_attempts') AS INTEGER), ?1),
                     COALESCE(json_extract(metadata, '$.auto_chunked') = 1, 0),
                     {EMBEDDING_ONLY_SQL},
                     json_type(metadata, '$.provenance.summary_predates_body') IS 'true'
                   FROM memories
                   WHERE json_extract(metadata, '$.enrichment.status') = 'failed'
                     AND (NOT ({EMBEDDING_ONLY_SQL}) OR id NOT IN (SELECT id FROM memories_vec))
                     AND (
                       COALESCE(json_extract(metadata, '$.enrichment.retry.kind'), '') = 'auth'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%auth_failed%'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%401%'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%403%'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%unauthorized%'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%invalid api key%'
                       OR lower(COALESCE(json_extract(metadata, '$.enrichment.last_error'), '')) LIKE '%unusable%'
                     )
                     AND COALESCE(CAST(json_extract(metadata, '$.enrichment.retry.attempts') AS INTEGER), 0)
                         < COALESCE(CAST(json_extract(metadata, '$.enrichment.retry.max_attempts') AS INTEGER), ?1)
                     AND COALESCE(json_extract(metadata, '$.enrichment.retry.next_retry_at'), '') <= ?2
                   ORDER BY rowid
                   LIMIT ?3"#
            ))?;
            let rows = stmt.query_map(params![max_attempts, &now, limit], |row| {
                let embedding_only: bool = row.get(13)?;
                let candidate = EnrichmentRetryCandidate {
                    embedding_only,
                    id: row.get(0)?,
                    text: row.get(1)?,
                    auto_chunked: row.get::<_, i64>(12)? != 0,
                    summary: row.get(2)?,
                    keywords: parse_json_string_list(row.get::<_, String>(3)?),
                    entities: parse_json_string_list(row.get::<_, String>(4)?),
                    revision: row.get(5)?,
                    needs_embedding: row.get::<_, i64>(6)? != 0,
                    needs_summary: !embedding_only && row.get::<_, i64>(7)? != 0,
                    needs_metadata: !embedding_only && row.get::<_, i64>(8)? != 0,
                    failed_stage: row.get::<_, String>(9)?,
                    attempts: row.get(10)?,
                    max_attempts: row.get(11)?,
                };
                Ok((candidate, row.get(14)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        for (row, _) in &rows {
            db::refuse_retired_sticky_row_within_tx(&tx, &row.id, "claimed for enrichment retry")?;
        }

        for (row, _) in &rows {
            let next_attempt = row.attempts + 1;
            let next_retry_at = retry_backoff_until(next_attempt);
            tx.execute(
                r#"UPDATE memories
                   SET metadata = json_set(
                         CASE WHEN json_valid(metadata) THEN metadata ELSE '{}' END,
                         '$.enrichment.retry.kind', 'auth',
                         '$.enrichment.retry.attempts', ?1,
                         '$.enrichment.retry.max_attempts', ?2,
                         '$.enrichment.retry.last_retry_at', ?3,
                         '$.enrichment.retry.next_retry_at', ?4
                       )
                   WHERE id = ?5
                     AND json_extract(metadata, '$.enrichment.status') = 'failed'"#,
                params![
                    next_attempt,
                    row.max_attempts,
                    &now,
                    &next_retry_at,
                    &row.id
                ],
            )?;
        }

        tx.commit()?;
        Ok(rows)
    }

    /// List entries that are missing summaries.
    /// Returns (id, text, revision) tuples.
    pub fn entries_missing_summaries(&self) -> Result<Vec<(String, String, i64)>, MemoryError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, text, revision FROM memories
             WHERE trim(summary) = ''
             ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetch summary-backfill candidate rows for an exact, operator-supplied
    /// ID set in THIS database only — no cross-DB discovery.
    ///
    /// Rows come back in the caller's `ids` order (the caller is responsible
    /// for deduplicating that slice deterministically first). Ids absent from
    /// this database are surfaced by the returned Vec being shorter than
    /// `ids`, so the caller fails the whole request before any provider call
    /// or write instead of silently ignoring a typo'd id.
    pub fn summary_backfill_rows_for_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<SummaryBackfillRow>, MemoryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id, text, trim(summary) != '', archived, revision
             FROM memories
             WHERE id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
                Ok(SummaryBackfillRow {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    has_summary: row.get::<_, i64>(2)? != 0,
                    archived: row.get::<_, i64>(3)? != 0,
                    revision: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let by_id = rows
            .into_iter()
            .map(|row| (row.id.clone(), row))
            .collect::<std::collections::HashMap<String, SummaryBackfillRow>>();
        Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
    }

    /// List entries whose LLM metadata extraction is still owed
    /// ([`metadata_extraction_pending`]): no keywords, or caller keywords only
    /// with no entities and no recorded metadata invocation.
    ///
    /// A row that already went through extraction is not listed again just
    /// because it has no entities: some short notes have no named entity.
    pub fn entries_missing_metadata(&self) -> Result<Vec<MetadataBackfillRow>, MemoryError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, text, keywords, entities, revision FROM memories
             WHERE NOT ({EMBEDDING_ONLY_SQL}) AND {METADATA_EXTRACTION_PENDING_SQL}
             ORDER BY rowid"
        ))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(MetadataBackfillRow {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    keywords: parse_json_string_list(
                        row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ),
                    entities: parse_json_string_list(
                        row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ),
                    revision: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Count entries with recall keywords.
    ///
    /// Entities are optional for generic memory rows; keyword coverage is the
    /// hard completeness signal used by backfill and runtime enrichment.
    pub fn metadata_stats(&self) -> Result<(i64, i64), MemoryError> {
        let (total, missing): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE
                        WHEN trim(keywords) IN ('', '[]')
                        THEN 1 ELSE 0 END), 0)
             FROM memories",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((total, total - missing))
    }

    /// Get the live memory count and how many of them `memories_fts` covers.
    ///
    /// `total` counts only non-NULL-id memories (tachi#1993): no FTS writer
    /// projects a NULL-id memory, so counting one reported a `missing` row
    /// that no backfill or rebuild can ever fill.
    ///
    /// `with_fts` counts distinct *live* ids with at least one projection
    /// row, so `with_fts <= total` and `total - with_fts` is exactly the
    /// number of unprojected live memories. A raw `COUNT(DISTINCT id)` also
    /// counted orphan (ghost) and duplicate rows, which could offset a
    /// missing live id and report `Missing: 0` (tachi#2000 review, astra r2).
    /// The subquery is uncorrelated and NULL-guarded (#1974 / #1985).
    pub fn fts_stats(&self) -> Result<(i64, i64), MemoryError> {
        let total: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE id IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let with_fts: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT id) FROM memories_fts
             WHERE id IN (SELECT id FROM memories WHERE id IS NOT NULL)",
            [],
            |r| r.get(0),
        )?;
        Ok((total, with_fts))
    }

    /// Backfill FTS index for entries missing from memories_fts.
    /// Returns the number of rows inserted.
    ///
    /// NULL ids (`memories.id` is `TEXT PRIMARY KEY` without NOT NULL; FTS5
    /// columns are untyped), same guards as the open-time backfill (#1985):
    /// - `WHERE id IS NOT NULL` in the subquery: one NULL-id projection row
    ///   would make `id NOT IN (..., NULL)` NULL for every memory and
    ///   silently suppress the whole repair.
    /// - `id IS NOT NULL` on `memories`: a NULL-id memory can never be matched
    ///   back to an FTS hit, and projecting it would create exactly such a
    ///   poisoning row (`NULL NOT IN (<empty>)` is TRUE).
    pub fn backfill_fts_missing(&mut self) -> Result<usize, MemoryError> {
        let tx = self.conn.transaction()?;
        let inserted = tx.execute(
            r#"INSERT INTO memories_fts (id, path, summary, text, keywords, entities)
               SELECT
                 id, path, summary, text,
                 memcore_fts_terms(keywords),
                 memcore_fts_terms(entities)
               FROM memories
               WHERE id IS NOT NULL
                 AND id NOT IN (SELECT id FROM memories_fts WHERE id IS NOT NULL)"#,
            [],
        )?;
        let symbolic_inserted = tx.execute(
            r#"INSERT INTO memories_symbolic_fts (id, path, summary, text, keywords, entities, topic)
               SELECT id, path, summary, text, keywords, entities, topic
               FROM memories
               WHERE id IS NOT NULL
                 AND id NOT IN (SELECT id FROM memories_symbolic_fts WHERE id IS NOT NULL)"#,
            [],
        )?;
        if inserted + symbolic_inserted > 0 {
            crate::db::bump_search_generation(&tx)?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Full FTS rebuild. Use this when the FTS table is stale or corrupted.
    ///
    /// Like every FTS projection writer, never projects a NULL-id memory
    /// (tachi#1993): the open-time orphan pass would delete that row again.
    pub fn rebuild_fts_full(&mut self) -> Result<usize, MemoryError> {
        // The fixed rebuild SQL owns its DDL authorization. Declare the
        // guard before the transaction so rollback precedes token release.
        let _authorization = db::authorize_schema_migration(&self.reserved_reference_write)?;
        let tx = self.conn.transaction()?;
        tx.execute_batch("DROP TABLE IF EXISTS memories_fts;")?;
        tx.execute_batch(
            r#"CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
                   id UNINDEXED,
                   path,
                   summary,
                   text,
                   keywords,
                   entities,
                   tokenize = 'simple'
               );"#,
        )?;
        let inserted = tx.execute(
            r#"INSERT INTO memories_fts (id, path, summary, text, keywords, entities)
               SELECT
                 id, path, summary, text,
                 memcore_fts_terms(keywords),
                 memcore_fts_terms(entities)
               FROM memories
               WHERE id IS NOT NULL"#,
            [],
        )?;
        tx.execute_batch("DROP TABLE IF EXISTS memories_symbolic_fts;")?;
        tx.execute_batch(
            r#"CREATE VIRTUAL TABLE IF NOT EXISTS memories_symbolic_fts USING fts5(
                   id,
                   path,
                   summary,
                   text,
                   keywords,
                   entities,
                   topic,
                   tokenize = 'trigram case_sensitive 0'
               );"#,
        )?;
        let _ = tx.execute(
            r#"INSERT INTO memories_symbolic_fts (id, path, summary, text, keywords, entities, topic)
               SELECT id, path, summary, text, keywords, entities, topic
               FROM memories
               WHERE id IS NOT NULL"#,
            [],
        )?;
        crate::db::bump_search_generation(&tx)?;
        tx.commit()?;
        Ok(inserted)
    }

    /// Get total memory count and vector count.
    pub fn vector_stats(&self) -> Result<(i64, i64), MemoryError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
        let with_vec: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT v.id)
                     FROM memories_vec v
                     JOIN memories m ON m.id = v.id",
            [],
            |r| r.get(0),
        )?;
        Ok((total, with_vec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use serde_json::json;

    fn test_entry(id: &str) -> crate::MemoryEntry {
        crate::MemoryEntry {
            id: id.to_string(),
            path: "/test/enrichment".to_string(),
            summary: "enrichment authorization fixture".to_string(),
            text: "enrichment authorization fixture text".to_string(),
            importance: 0.7,
            timestamp: "2026-07-26T00:00:00Z".to_string(),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".to_string(),
            topic: "enrichment".to_string(),
            keywords: vec!["seed-keyword".to_string()],
            persons: Vec::new(),
            entities: Vec::new(),
            location: String::new(),
            source: "test".to_string(),
            scope: "general".to_string(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            metadata: json!({}),
            vector: None,
            retention_policy: None,
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        }
    }

    #[test]
    fn embedding_gen_is_atomic_scoped_and_removed_on_clear_or_delete() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let generation = EmbeddingGeneration {
            provider: "mock".into(),
            model: "a".into(),
            dimensions: 1024,
            input_version: 1,
            summary_first: true,
        };
        let vector = vec![1.; 1024];
        let mut legacy = test_entry("legacy");
        legacy.vector = Some(vector.clone());
        store.upsert(&legacy).unwrap();
        for id in ["clear", "delete", "lifecycle", "patch"] {
            let mut row = test_entry(id);
            row.domain = Some(id.into());
            store.upsert(&row).unwrap();
            let mut changed = row.clone();
            changed.summary.clear();
            assert!(!store
                .update_embedding_with_generation_if_current(&changed, &vector, &generation)
                .unwrap());
            assert!(store
                .update_embedding_with_generation_if_current(&row, &vector, &generation)
                .unwrap());
        }
        let scope = VectorBackfillScope::default();
        let all = DomainFilter::AllAuthorized;
        let stamp_count = |db: &MemoryStore| {
            count(db, "SELECT count(*) FROM hard_state WHERE namespace='portable_embedding_gen' AND json_extract(value_json,'$.revision')=1")
        };
        assert_eq!(stamp_count(&store), 4);
        assert!(!store.clear_embedding_if_revision("clear", 2).unwrap());
        assert_eq!(
            store
                .count_mismatched_embedding_generations_scoped(scope, &all, &generation)
                .unwrap(),
            0
        );
        let expected = EmbeddingGeneration {
            summary_first: false,
            ..generation
        };
        assert_eq!(
            store
                .count_mismatched_embedding_generations_scoped(scope, &all, &expected)
                .unwrap(),
            4
        );
        let selected = store
            .mismatched_embedding_generation_entries_scoped(
                scope,
                Some(2),
                &DomainFilter::One("clear".into()),
                &expected,
            )
            .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "clear");
        assert!(store.clear_embedding_if_revision("clear", 1).unwrap());
        assert!(store.delete("delete").unwrap());
        assert_eq!(
            store.delete_if_revision("lifecycle", 1, None).unwrap(),
            crate::LifecycleResult::Applied
        );
        store
            .update_ordinary_memory_scoped(
                "patch",
                1,
                &all,
                crate::PortableMemoryPatch {
                    summary: Some("changed".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(stamp_count(&store), 0);
        assert_eq!(store.vector_stats().unwrap(), (3, 1));
    }

    fn assert_sqlite_authorization_denied(result: Result<usize, rusqlite::Error>, context: &str) {
        assert!(
            matches!(
                &result,
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ffi::ErrorCode::AuthorizationForStatementDenied
                        && error.extended_code == rusqlite::ffi::SQLITE_AUTH
            ),
            "{context}: expected SQLITE_AUTH, got {result:?}"
        );
    }

    fn rebuild_rows(conn: &rusqlite::Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = conn.prepare(sql).expect("prepare snapshot");
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .expect("query snapshot")
            .collect::<Result<_, _>>()
            .expect("collect snapshot")
    }

    #[test]
    fn rebuild_fts_full_rolls_back_both_projections_and_releases_authorization() {
        let dir = tempfile::tempdir().expect("scratch store");
        let path = dir.path().join("rebuild-rollback.db");
        let mut store = MemoryStore::open(path.to_str().unwrap()).expect("open store");
        store
            .upsert(&test_entry("rebuild-live"))
            .expect("seed memory");
        store
            .connection()
            .execute_batch(
                "UPDATE memories_fts SET keywords = 'stale';
             INSERT INTO memories_fts(id, text) VALUES ('orphan-sentinel', 'rollback witness');",
            )
            .expect("seed projection that a rebuild would replace");
        // A view at the second DROP site deterministically fails after the
        // first projection has been recreated and filled. No trigger needed.
        let fixture = rusqlite::Connection::open(&path).expect("raw scratch fixture");
        fixture
            .execute_batch(
                "DROP TABLE memories_symbolic_fts;
             CREATE VIEW memories_symbolic_fts AS
             SELECT id, path, summary, text, keywords, entities, topic FROM memories;",
            )
            .expect("install second-projection failure");
        let memory_sql = "SELECT * FROM memories ORDER BY rowid";
        let fts_sql = "SELECT rowid, * FROM memories_fts ORDER BY rowid";
        let memories = rebuild_rows(store.connection(), memory_sql);
        let projection = rebuild_rows(store.connection(), fts_sql);
        let generation = db::search_generation(store.connection()).unwrap();

        let error = store.rebuild_fts_full().expect_err("second DROP must fail");
        let message = error.to_string();
        assert!(
            message.contains("view") && message.contains("memories_symbolic_fts"),
            "must reach second DROP, not fail at first authorization check: {error}"
        );
        assert_eq!(rebuild_rows(store.connection(), fts_sql), projection);
        assert_eq!(rebuild_rows(store.connection(), memory_sql), memories);
        assert_eq!(
            db::search_generation(store.connection()).unwrap(),
            generation
        );
        assert!(store.connection().is_autocommit());
        let object: String = store
            .connection()
            .query_row(
                "SELECT type FROM sqlite_master WHERE name = 'memories_symbolic_fts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(object, "view");
        assert_sqlite_authorization_denied(
            store
                .connection()
                .execute("CREATE TABLE rebuild_raw_probe(id TEXT)", []),
            "failed rebuild must release its token",
        );

        fixture
            .execute_batch(
                "DROP VIEW memories_symbolic_fts;
             CREATE VIRTUAL TABLE memories_symbolic_fts USING fts5(
             id, path, summary, text, keywords, entities, topic,
             tokenize = 'trigram case_sensitive 0');",
            )
            .expect("repair scratch failure");
        assert_eq!(store.rebuild_fts_full().expect("retry after rollback"), 1);
        assert_eq!(rebuild_rows(store.connection(), memory_sql), memories);
        assert!(db::search_generation(store.connection()).unwrap() > generation);
        assert_eq!(store.fts_stats().unwrap(), (1, 1));
        assert_sqlite_authorization_denied(
            store
                .connection()
                .execute("CREATE TABLE rebuild_raw_probe(id TEXT)", []),
            "successful rebuild must release its token",
        );
    }

    #[test]
    fn enrichment_update_is_authorized_without_leaking_raw_metadata_write_access() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let entry = test_entry("enrichment-authorization");
        store.upsert(&entry).expect("seed entry");

        let raw_before = store.connection().execute(
            "UPDATE memories SET metadata = ?1 WHERE id = ?2",
            params![r#"{"raw_before":true}"#, &entry.id],
        );
        assert_sqlite_authorization_denied(
            raw_before,
            "raw connection must not mutate protected metadata before typed enrichment",
        );

        let keywords = vec!["enriched-keyword".to_string()];
        assert!(
            store
                .update_enrichment_fields(
                    &entry.id,
                    None,
                    None,
                    Some(&keywords),
                    None,
                    entry.revision
                )
                .expect("typed enrichment update"),
            "matching revision must accept the typed enrichment write"
        );

        let stored = store
            .get(&entry.id)
            .expect("load enriched entry")
            .expect("enriched entry exists");
        assert_eq!(stored.keywords, keywords);

        let raw_after = store.connection().execute(
            "UPDATE memories SET metadata = ?1 WHERE id = ?2",
            params![r#"{"raw_after":true}"#, &entry.id],
        );
        assert_sqlite_authorization_denied(
            raw_after,
            "typed enrichment authorization must end before raw metadata writes resume",
        );
    }

    #[test]
    fn enrichment_update_rejects_stale_revision_without_mutation() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let entry = test_entry("enrichment-stale-revision");
        store.upsert(&entry).expect("seed entry");

        let stale_keywords = vec!["stale-keyword".to_string()];
        assert!(
            !store
                .update_enrichment_fields(
                    &entry.id,
                    None,
                    None,
                    Some(&stale_keywords),
                    None,
                    entry.revision + 1,
                )
                .expect("stale typed enrichment update"),
            "stale revision must be rejected"
        );

        let stored = store
            .get(&entry.id)
            .expect("load entry after stale update")
            .expect("entry exists after stale update");
        assert_eq!(stored.keywords, entry.keywords);
        assert_eq!(stored.revision, entry.revision);
    }

    /// Exact-id summary selection: caller order is preserved, summary and
    /// archival status are surfaced (not hidden), and unknown ids are
    /// reported by length mismatch so the caller can fail the whole set.
    #[test]
    fn summary_backfill_rows_for_ids_reports_exact_rows_in_caller_order() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let mut missing = test_entry("missing-summary");
        missing.summary = String::new();
        store.upsert(&missing).expect("seed missing-summary row");

        let mut summarized = test_entry("has-summary");
        summarized.summary = "existing summary".to_string();
        store.upsert(&summarized).expect("seed summarized row");

        let mut archived = test_entry("archived-row");
        archived.archived = true;
        store.upsert(&archived).expect("seed archived row");

        let rows = store
            .summary_backfill_rows_for_ids(&[
                "archived-row".to_string(),
                "unknown-id".to_string(),
                "missing-summary".to_string(),
                "has-summary".to_string(),
            ])
            .expect("select exact-id candidates");

        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["archived-row", "missing-summary", "has-summary"],
            "rows keep the caller's deterministic order; the unknown id is simply absent"
        );
        assert_eq!(
            rows.len(),
            3,
            "unknown ids surface as a length mismatch, never a silent ignore"
        );
        assert!(rows[0].archived);
        assert!(rows[0].has_summary);
        assert!(!rows[1].archived);
        assert!(!rows[1].has_summary);
        assert!(rows[2].has_summary);
        assert_eq!(rows[1].text, "enrichment authorization fixture text");
        assert_eq!(rows[1].revision, 1);

        assert!(
            store
                .summary_backfill_rows_for_ids(&[])
                .expect("empty id set")
                .is_empty(),
            "an empty explicit selection stays empty instead of sweeping everything"
        );
    }

    /// #2 (Sol rereview): a failure observed at a stale revision must not
    /// stamp the concurrently-moved row's metadata; only the matching
    /// revision is stamped, and observation fields never change.
    #[test]
    fn record_enrichment_failure_if_revision_guards_against_concurrent_revisions() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let entry = test_entry("guarded-failure");
        store.upsert(&entry).expect("seed entry"); // revision 1
                                                   // Baseline from the stored row: write-time normalization may rewrite
                                                   // the constructed entry's timestamp formatting.
        let seeded = store.get("guarded-failure").expect("read").expect("exists");

        assert!(
            store
                .record_enrichment_failure_if_revision(
                    "guarded-failure",
                    "summary",
                    "provider 503",
                    1
                )
                .expect("record at the matching revision"),
            "a matching revision must stamp the failure"
        );
        let stamped = store.get("guarded-failure").expect("read").expect("exists");
        assert_eq!(
            stamped
                .metadata
                .pointer("/enrichment/failed_stage")
                .and_then(|value| value.as_str()),
            Some("summary")
        );
        assert_eq!(
            stamped.timestamp, seeded.timestamp,
            "observation timestamp preserved"
        );
        assert_eq!(
            stamped.valid_from, seeded.valid_from,
            "valid_from preserved"
        );
        assert_eq!(stamped.text, seeded.text, "raw text preserved");

        // A concurrent writer bumps the revision; the guarded stamp refuses.
        let mut moved = stamped.clone();
        moved.importance = 0.9;
        store.upsert(&moved).expect("concurrent revision bump"); // revision 2
        let after_bump = store.get("guarded-failure").expect("read").expect("exists");
        let updated_at_after_bump: String = store
            .connection()
            .query_row(
                "SELECT updated_at FROM memories WHERE id = 'guarded-failure'",
                [],
                |row| row.get(0),
            )
            .expect("read updated_at after bump");

        assert!(
            !store
                .record_enrichment_failure_if_revision(
                    "guarded-failure",
                    "summary",
                    "stale observation error",
                    1
                )
                .expect("guarded record must answer, not fail"),
            "a stale revision must not be stamped"
        );
        let untouched = store.get("guarded-failure").expect("read").expect("exists");
        assert_eq!(
            untouched.metadata, after_bump.metadata,
            "the moved revision's metadata stays unpolluted"
        );
        let updated_at_after_refusal: String = store
            .connection()
            .query_row(
                "SELECT updated_at FROM memories WHERE id = 'guarded-failure'",
                [],
                |row| row.get(0),
            )
            .expect("read updated_at after refused stamp");
        assert_eq!(
            updated_at_after_refusal, updated_at_after_bump,
            "the moved revision's updated_at stays untouched by the refused stamp"
        );

        assert!(
            store
                .record_enrichment_failure_if_revision(
                    "guarded-failure",
                    "summary",
                    "fresh observation error",
                    2
                )
                .expect("record at the new matching revision"),
            "the new current revision can be stamped"
        );
        let restamped = store.get("guarded-failure").expect("read").expect("exists");
        assert_eq!(
            restamped
                .metadata
                .pointer("/enrichment/last_error")
                .and_then(|value| value.as_str()),
            Some("fresh observation error")
        );
    }

    #[test]
    fn evidence_repair_auth_retry_retains_chunk_identity() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        for (id, is_chunk) in [("chunk-retry", true), ("ordinary-retry", false)] {
            let mut entry = test_entry(id);
            entry.metadata = serde_json::json!({"auto_chunked":is_chunk});
            store.upsert(&entry).unwrap();
            store
                .record_enrichment_failure(id, "embedding", "auth_failed: 401")
                .unwrap();
        }
        let candidates = store.claim_auth_failed_enrichment_retries(10).unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates
                .iter()
                .find(|c| c.id == "chunk-retry")
                .unwrap()
                .auto_chunked
        );
        assert!(
            !candidates
                .iter()
                .find(|c| c.id == "ordinary-retry")
                .unwrap()
                .auto_chunked
        );
    }

    fn count(store: &MemoryStore, sql: &str) -> i64 {
        store
            .connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    /// Seeds two memories (`upsert` projects both into both FTS tables), then
    /// in `table` only drops `fts-null-guard-b`'s row and adds one NULL-id
    /// row. FTS5 columns are untyped, so such a row is representable.
    fn seed_null_id_fts_row_and_missing_row(table: &str) -> MemoryStore {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        for id in ["fts-null-guard-a", "fts-null-guard-b"] {
            store.upsert(&test_entry(id)).expect("seed entry");
        }
        let conn = store.connection();
        conn.execute(
            &format!("DELETE FROM {table} WHERE id = 'fts-null-guard-b'"),
            [],
        )
        .expect("drop one real projection row");
        let insert_null = if table == "memories_symbolic_fts" {
            "INSERT INTO memories_symbolic_fts (id, path, summary, text, keywords, entities, topic)
             VALUES (NULL, '/null', 'null', 'null', '', '', '')"
        } else {
            "INSERT INTO memories_fts (id, path, summary, text, keywords, entities)
             VALUES (NULL, '/null', 'null', 'null', '', '')"
        };
        conn.execute(insert_null, [])
            .expect("insert NULL-id FTS row");
        assert_eq!(
            count(
                &store,
                &format!("SELECT COUNT(*) FROM {table} WHERE id IS NULL")
            ),
            1,
            "{table}: fixture must hold exactly one NULL-id row"
        );
        store
    }

    fn assert_repaired_exactly_once(store: &MemoryStore, table: &str) {
        assert_eq!(
            count(
                store,
                &format!("SELECT COUNT(*) FROM {table} WHERE id = 'fts-null-guard-b'")
            ),
            1,
            "{table}: the missing real row must be reinserted despite the NULL-id row"
        );
        assert_eq!(
            count(
                store,
                &format!("SELECT COUNT(*) FROM {table} WHERE id IS NOT NULL")
            ),
            2,
            "{table}: real rows repaired exactly once, no duplicates"
        );
        assert_eq!(
            count(
                store,
                &format!("SELECT COUNT(*) FROM {table} WHERE id IS NULL")
            ),
            1,
            "{table}: backfill is insert-missing only; it neither adds nor prunes NULL-id rows"
        );
    }

    /// Under SQL three-valued logic `x NOT IN (..., NULL)` is NULL for every
    /// `x`, so one NULL-id `memories_fts` row used to suppress every repair.
    #[test]
    fn backfill_fts_missing_repairs_memories_fts_despite_null_id_row() {
        let mut store = seed_null_id_fts_row_and_missing_row("memories_fts");

        let inserted = store.backfill_fts_missing().expect("backfill");

        assert_eq!(inserted, 1, "memories_fts: one missing row reinserted");
        assert_repaired_exactly_once(&store, "memories_fts");
        assert_eq!(
            store.backfill_fts_missing().expect("second backfill"),
            0,
            "a second pass finds nothing missing"
        );
        assert_repaired_exactly_once(&store, "memories_fts");
    }

    /// Same NULL poisoning for the symbolic trigram projection. The return
    /// value counts only `memories_fts`, so assert on table state.
    #[test]
    fn backfill_fts_missing_repairs_symbolic_fts_despite_null_id_row() {
        let mut store = seed_null_id_fts_row_and_missing_row("memories_symbolic_fts");

        store.backfill_fts_missing().expect("backfill");

        assert_repaired_exactly_once(&store, "memories_symbolic_fts");
        store.backfill_fts_missing().expect("second backfill");
        assert_repaired_exactly_once(&store, "memories_symbolic_fts");
    }

    /// A NULL `memories.id` can never be matched back to an FTS hit by id, so
    /// backfill must not project it. Projecting it would create exactly the
    /// NULL-id FTS row that poisons later `NOT IN` repairs. With an empty
    /// projection `NULL NOT IN (<empty>)` is TRUE, so only an explicit
    /// `id IS NOT NULL` guard on `memories` keeps it out.
    #[test]
    fn backfill_fts_missing_never_projects_null_memory_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("null-memory-id.db");
        let path = path.to_str().expect("utf8 db path");
        seed_store_with_null_memory_id(path);
        let mut store = MemoryStore::open(path).expect("reopen store");
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM memories WHERE id IS NULL"),
            1,
            "fixture must hold exactly one NULL-id memory"
        );
        // Start from empty projections; raw FTS deletes are permitted.
        let conn = store.connection();
        conn.execute("DELETE FROM memories_fts", [])
            .expect("empty memories_fts");
        conn.execute("DELETE FROM memories_symbolic_fts", [])
            .expect("empty memories_symbolic_fts");

        let inserted = store.backfill_fts_missing().expect("backfill");

        assert_eq!(inserted, 1, "only the real memory is projected");
        assert_only_real_memory_projected(&store);
    }

    /// tachi#2000 review (finding 1): `rebuild_fts_full` must follow the same
    /// rule as every other projection writer and never project a NULL-id
    /// memory. It used to, and the next writable open's orphan pass deleted
    /// those rows again (rebuild -> open -> rebuild, a generation bump each
    /// open). `fts_stats` must then report nothing missing: its `total` counts
    /// projectable (non-NULL-id) memories only.
    #[test]
    fn rebuild_fts_full_never_projects_null_memory_ids_and_open_converges() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("null-memory-id-rebuild.db");
        let path = path.to_str().expect("utf8 db path");
        seed_store_with_null_memory_id(path);
        let generation_after_rebuild = {
            let mut store = MemoryStore::open(path).expect("reopen store");
            assert_eq!(
                count(&store, "SELECT COUNT(*) FROM memories WHERE id IS NULL"),
                1,
                "fixture must hold exactly one NULL-id memory"
            );

            let inserted = store.rebuild_fts_full().expect("full rebuild");

            assert_eq!(inserted, 1, "only the real memory is projected");
            assert_only_real_memory_projected(&store);
            assert_eq!(
                store.fts_stats().expect("fts_stats"),
                (1, 1),
                "no projectable memory is missing from memories_fts"
            );
            crate::db::search_generation(store.connection()).expect("generation")
        };
        let store = MemoryStore::open(path).expect("open after rebuild");
        assert_eq!(
            crate::db::search_generation(store.connection()).expect("generation"),
            generation_after_rebuild,
            "the open after a full rebuild must find nothing to prune"
        );
        assert_only_real_memory_projected(&store);
    }

    fn assert_only_real_memory_projected(store: &MemoryStore) {
        for table in ["memories_fts", "memories_symbolic_fts"] {
            assert_eq!(
                count(
                    store,
                    &format!("SELECT COUNT(*) FROM {table} WHERE id IS NULL")
                ),
                0,
                "{table}: a NULL memory id must not be projected"
            );
            assert_eq!(
                count(
                    store,
                    &format!("SELECT COUNT(*) FROM {table} WHERE id = 'fts-null-guard-real'")
                ),
                1,
                "{table}: the real memory is projected"
            );
        }
    }

    /// A file store holding one real memory (`fts-null-guard-real`) and one
    /// legacy NULL-id memory.
    fn seed_store_with_null_memory_id(path: &str) {
        {
            let mut store = MemoryStore::open(path).expect("create store");
            store
                .upsert(&test_entry("fts-null-guard-real"))
                .expect("seed entry");
        }
        {
            // The store connection's authorizer denies raw `memories` writes,
            // so a legacy NULL-id row is seeded through a plain connection.
            let _ = libsimple::enable_auto_extension();
            crate::db::register_sqlite_vec();
            let raw = rusqlite::Connection::open(path).expect("open raw connection");
            // Guard triggers call this per-connection function; report
            // "not enabled" so they keep enforcing on this plain row.
            raw.create_scalar_function(
                "tachi_reserved_reference_write_enabled",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |_| Ok(0_i64),
            )
            .expect("register guard function");
            raw.execute(
                "INSERT INTO memories (id, path, summary, text, timestamp, valid_from)
                 VALUES (NULL, '/null', 'null id', 'null id text',
                         '2026-07-26T00:00:00Z', '2026-07-26T00:00:00Z')",
                [],
            )
            .expect("insert NULL-id memory");
        }
    }

    /// A file store holding the legacy NULL-id memory plus `live`, whose
    /// lexical projection is then replaced by exactly `fts_ids` (an id with
    /// no memory is a ghost row; `None` is a NULL-id row), opened the way
    /// `backfill-fts --dry-run` opens it: read-only, so no open-time orphan
    /// pass or backfill runs.
    fn read_only_store_with_lexical_projection(
        dir: &tempfile::TempDir,
        live: &[&str],
        fts_ids: &[Option<&str>],
    ) -> MemoryStore {
        let path = dir.path().join("fts-stats-membership.db");
        let path = path.to_str().expect("utf8 db path");
        {
            let mut store = MemoryStore::open(path).expect("create store");
            for id in live {
                store.upsert(&test_entry(id)).expect("seed entry");
            }
        }
        {
            let _ = libsimple::enable_auto_extension();
            crate::db::register_sqlite_vec();
            let raw = rusqlite::Connection::open(path).expect("open raw connection");
            raw.create_scalar_function(
                "tachi_reserved_reference_write_enabled",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |_| Ok(0_i64),
            )
            .expect("register guard function");
            raw.execute(
                "INSERT INTO memories (id, path, summary, text, timestamp, valid_from)
                 VALUES (NULL, '/null', 'null id', 'null id text',
                         '2026-09-26T00:00:00Z', '2026-09-26T00:00:00Z')",
                [],
            )
            .expect("insert NULL-id memory");
            raw.execute("DELETE FROM memories_fts", [])
                .expect("empty memories_fts");
            for id in fts_ids {
                raw.execute(
                    "INSERT INTO memories_fts (id, path, summary, text, keywords, entities)
                     VALUES (?1, '/fixture', 'fixture', 'fixture text', '', '')",
                    [id],
                )
                .expect("insert fixture projection row");
            }
        }
        MemoryStore::open_read_only_existing_schema_compat(
            path,
            crate::store::open::ReadOnlyBackfillOperation::Fts,
        )
        .expect("read-only dry-run open")
    }

    /// tachi#2000 review (astra r2, finding 2): with memories `{NULL, 'keep'}`
    /// and only a ghost projection row, `fts_stats` returned `(1, 1)` (ghost
    /// counted as coverage), so `backfill-fts --dry-run` printed `Missing: 0`
    /// while `'keep'` had no projection. `with_fts` counts covered live ids.
    #[test]
    fn fts_stats_does_not_count_a_ghost_as_coverage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = read_only_store_with_lexical_projection(&dir, &["keep"], &[Some("ghost")]);
        assert_eq!(
            store.fts_stats().expect("fts_stats"),
            (1, 0),
            "one live memory, none covered: Missing must be 1"
        );
    }

    /// Mixed cancellation: a NULL-id row, a ghost and a duplicate of `keep`
    /// used to count as two distinct covered ids against two live memories
    /// (`Missing: 0`) while `other` had no projection.
    #[test]
    fn fts_stats_counts_only_covered_live_ids_under_mixed_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = read_only_store_with_lexical_projection(
            &dir,
            &["keep", "other"],
            &[None, Some("ghost"), Some("keep"), Some("keep")],
        );
        assert_eq!(
            store.fts_stats().expect("fts_stats"),
            (2, 1),
            "two live memories, only `keep` covered: Missing must be 1"
        );
    }
}
