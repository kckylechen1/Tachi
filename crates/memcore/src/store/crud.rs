//! Core CRUD, search, and diagnostics methods on [`MemoryStore`].

#[cfg(any(feature = "admin", test))]
use rusqlite::Connection;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use std::time::{Duration, Instant};

use crate::{
    db,
    error::MemoryError,
    search::{
        hybrid_search_for_store, hybrid_search_prepare_access,
        hybrid_search_with_receipt_for_store, SearchAccessPlan, SearchOptions, SearchPhaseReceipt,
        SearchReceiptDatabaseScope, SearchReceiptOperation,
    },
    types::{MemoryEntry, SearchResult, StatsResult},
    DomainFilter, MemoryStore,
};

#[derive(Debug, Clone, Default)]
pub struct PortableMemoryPatch {
    pub text: Option<String>,
    pub summary: Option<String>,
    pub path: Option<String>,
    pub category: Option<String>,
    pub importance: Option<f64>,
    pub keywords: Option<Vec<String>>,
    pub entities: Option<Vec<String>>,
    pub retention_policy: Option<Option<String>>,
    pub metadata: Option<serde_json::Value>,
}

impl PortableMemoryPatch {
    pub fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.summary.is_none()
            && self.path.is_none()
            && self.category.is_none()
            && self.importance.is_none()
            && self.keywords.is_none()
            && self.entities.is_none()
            && self.retention_policy.is_none()
            && self.metadata.is_none()
    }

    fn apply(self, entry: &mut MemoryEntry) -> Result<bool, MemoryError> {
        let mut invalidate = false;
        if let Some(text) = self.text {
            let text = crate::noise::scrub_think_tags(&text);
            if text.trim().is_empty() {
                return Err(MemoryError::InvalidArg("empty memory body".into()));
            }
            invalidate = text != entry.text;
            entry.text = text;
        }
        if let Some(summary) = self.summary {
            let summary = crate::noise::scrub_think_tags(&summary);
            invalidate |= summary != entry.summary;
            entry.summary = summary;
        }
        if let Some(path) = self.path {
            entry.path = crate::path_router::normalize_path(&path);
        }
        if let Some(category) = self.category {
            entry.category = category;
        }
        if let Some(importance) = self.importance {
            if !importance.is_finite() {
                return Err(MemoryError::InvalidArg("importance must be finite".into()));
            }
            entry.importance = importance.clamp(0.0, 1.0);
        }
        if let Some(keywords) = self.keywords {
            entry.keywords = keywords;
        }
        if let Some(entities) = self.entities {
            entry.entities = entities;
            entry.fold_persons_into_entities();
        }
        if let Some(retention) = self.retention_policy {
            entry.retention_policy = retention;
        }
        if let Some(metadata) = self.metadata {
            entry.metadata = metadata;
        }
        Ok(invalidate)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LifecycleAction {
    Archive,
    Restore,
    Delete,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LifecycleResult {
    Applied,
    AlreadyApplied,
    NotFound,
    RevisionConflict,
    Forbidden,
}

/// FTS5 starts an automatic merge at four segments on one level, so a healthy
/// index sits at or below this.
const FTS_COMPACT_SEGMENTS: i64 = 4;

impl MemoryStore {
    fn allow_env_superseded_override(&self) -> bool {
        self.store_profile() != db::StoreProfile::PortableKernel
    }

    /// Fill `options.recall_config`/`decay_policy` from this store's
    /// host-injected [`crate::KernelPolicy`] when the caller left them
    /// unset. A caller-supplied per-call override always wins (tachi#1585
    /// D5 point 6) — this only supplies the store-level default that the
    /// `SearchOptions` seam falls back to, in place of the process-wide
    /// `RecallConfig::get()`/`DEFAULT_DECAY_POLICY` fallbacks those seams
    /// used before a store existed to ask.
    fn apply_kernel_policy_defaults(&self, options: &mut SearchOptions) {
        if options.recall_config.is_none() {
            options.recall_config = Some(self.policy.recall.clone());
        }
        if options.decay_policy.is_none() {
            options.decay_policy = Some(self.policy.decay.clone());
        }
    }

    /// A handle opened read-only cannot write access history. Recording is
    /// switched off for it rather than left to fail the whole search with
    /// `attempt to write a readonly database`; the rows keep their stored
    /// counters.
    fn withhold_access_recording_on_read_only(&self, options: &mut SearchOptions) {
        if options.record_access && self.conn.is_readonly("main").unwrap_or(false) {
            options.record_access = false;
        }
    }

    /// Hybrid search: Text + FTS5 + optional vector channel.
    pub fn search(
        &self,
        query: &str,
        opts: Option<SearchOptions>,
    ) -> Result<Vec<SearchResult>, MemoryError> {
        let mut options = opts.unwrap_or_default();
        options.vec_available = self.vec_available;
        // tachi#1569: this is the only layer where both the store and the
        // options exist, so it is where store identity enters the query. A
        // caller-supplied value is overwritten on purpose — the store, not the
        // request, is the authority on which database this is.
        options.wiki_corpus_store = self.is_wiki_corpus_store();
        self.apply_kernel_policy_defaults(&mut options);
        self.withhold_access_recording_on_read_only(&mut options);
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let allow_env_superseded = self.allow_env_superseded_override();
        retry_search_locked(&self.db_label, || {
            hybrid_search_for_store(&self.conn, query, &options, allow_env_superseded)
        })
    }

    /// Prepare one store's contribution to a merged search without writing
    /// access evidence. The returned plan can be finalized only against the
    /// same store instance or another handle opened on the same stable
    /// physical database file, and only for IDs returned by this search.
    pub fn search_prepare_access(
        &self,
        query: &str,
        opts: Option<SearchOptions>,
    ) -> Result<(Vec<SearchResult>, SearchAccessPlan), MemoryError> {
        let mut options = opts.unwrap_or_default();
        options.vec_available = self.vec_available;
        options.wiki_corpus_store = self.is_wiki_corpus_store();
        self.apply_kernel_policy_defaults(&mut options);
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let allow_env_superseded = self.allow_env_superseded_override();
        let (results, mut plan) = retry_search_locked(&self.db_label, || {
            hybrid_search_prepare_access(&self.conn, query, &options, allow_env_superseded)
        })?;
        plan.store_instance_id = self.instance_id;
        plan.physical_db_identity = self.stable_physical_db_identity().map(str::to_owned);
        Ok((results, plan))
    }

    /// Commit one prepared plan after the caller has chosen final winners.
    /// Each store commits once; this deliberately provides no cross-store
    /// transaction or proof that the caller subsequently delivered a response.
    pub fn finalize_search_access<'a>(
        &self,
        mut plan: SearchAccessPlan,
        results: impl IntoIterator<Item = &'a mut SearchResult>,
    ) -> Result<(), MemoryError> {
        let same_store = plan.store_instance_id == self.instance_id
            || (plan.physical_db_identity.is_some()
                && plan.physical_db_identity.as_deref() == self.stable_physical_db_identity());
        if !same_store {
            return Err(MemoryError::InvalidArg(format!(
                "search access plan belongs to store instance {}, not {}",
                plan.store_instance_id, self.instance_id
            )));
        }
        let mut results = results.into_iter().collect::<Vec<_>>();
        let eligible = plan
            .local_display_ids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        if results
            .iter()
            .any(|result| !eligible.contains(result.entry.id.as_str()))
        {
            return Err(MemoryError::InvalidArg(
                "merged display contains an ID absent from this store's prepared results".into(),
            ));
        }
        if !plan.writable || self.conn.is_readonly("main").unwrap_or(false) {
            return Ok(());
        }
        let displayed_ids = results
            .iter()
            .map(|result| result.entry.id.clone())
            .collect::<Vec<_>>();
        if let Some(impression) = plan.impression.as_mut() {
            impression.finalize_displayed(&displayed_ids);
        }
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        retry_search_locked(&self.db_label, || {
            let updates = db::record_access_with_updates(
                &self.conn,
                &displayed_ids,
                &plan.scored_ids,
                &plan.fts_hit_ids,
                Some(&plan.query),
                &plan.recall_config,
                plan.impression.as_ref(),
                Some(crate::search::AccessConstraints {
                    domains: plan.domains.as_deref(),
                    expected_identities: plan.prepared_identities.as_ref(),
                }),
            )?;
            for result in &mut results {
                if let Some(update) = updates.get(&result.entry.id) {
                    result.entry.access_count = update.access_count;
                    result.entry.scored_count = update.scored_count;
                    result.entry.last_access = update.last_access.clone();
                }
            }
            Ok(())
        })
    }

    /// Instrumented search for benchmark/evaluation fixtures. Unlike the
    /// bare-connection helper, this preserves the store's actual vector
    /// capability and adds the manifest DB label without disclosing a path.
    pub fn search_with_receipt(
        &self,
        query: &str,
        opts: Option<SearchOptions>,
    ) -> Result<(Vec<SearchResult>, SearchPhaseReceipt), MemoryError> {
        let mut options = opts.unwrap_or_default();
        options.vec_available = self.vec_available;
        // Same store-identity injection as `search` (tachi#1569); the
        // instrumented path must not measure a differently-gated query.
        options.wiki_corpus_store = self.is_wiki_corpus_store();
        self.apply_kernel_policy_defaults(&mut options);
        self.withhold_access_recording_on_read_only(&mut options);
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let allow_env_superseded = self.allow_env_superseded_override();
        let (results, mut receipt) = retry_search_locked(&self.db_label, || {
            hybrid_search_with_receipt_for_store(&self.conn, query, &options, allow_env_superseded)
        })?;
        receipt.operation = SearchReceiptOperation::MemoryStoreSearch;
        receipt.database_scope = SearchReceiptDatabaseScope::Label(self.db_label.clone());
        Ok((results, receipt))
    }

    /// Fetch a single entry by ID.
    pub fn get(&self, id: &str) -> Result<Option<MemoryEntry>, MemoryError> {
        self.get_with_options(id, false)
    }

    /// Patch an existing ordinary note without replacing its history or identity.
    pub fn update_ordinary_memory_scoped(
        &mut self,
        id: &str,
        expected_revision: i64,
        allowed: &DomainFilter,
        patch: PortableMemoryPatch,
    ) -> Result<MemoryEntry, MemoryError> {
        allowed.validate()?;
        if id.is_empty() || id.trim() != id {
            return Err(MemoryError::InvalidArg(
                "expected a nonempty ID without surrounding whitespace".into(),
            ));
        }
        if expected_revision < 1 || patch.is_empty() {
            return Err(MemoryError::InvalidArg(
                "update requires a positive revision and a nonempty patch".into(),
            ));
        }
        if self.admitted_partition.is_some() {
            return Err(MemoryError::PrivatePartitionRefused);
        }
        if self.is_wiki_corpus_store() {
            return Err(MemoryError::InvalidArg("cannot edit Wiki stores".into()));
        }
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (mut entry, identity, valid_from) = tx
            .query_row(
                &format!(
                    "SELECT {}, idless_identity FROM memories WHERE id = ?1",
                    db::MEMORY_SELECT_COLUMNS
                ),
                [id],
                |row| {
                    Ok((
                        db::row_to_entry(row)?,
                        row.get::<_, Option<String>>("idless_identity")?,
                        row.get::<_, String>("valid_from")?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| MemoryError::NotFound(id.into()))?;
        if !allowed.allows(entry.domain.as_deref()) {
            return Err(MemoryError::InvalidArg("Forbidden domain".into()));
        }
        db::refuse_retired_sticky_row_within_tx(&tx, id, "updated")?;
        let ordinary = |row: &MemoryEntry| {
            if crate::is_anchor_entry(row) || crate::is_recall_cache_entry(row) {
                return Err(MemoryError::InvalidArg(
                    "update requires an ordinary memory".into(),
                ));
            }
            db::refuse_reserved_write_identity(id, &row.path, &row.topic, false, false)
        };
        ordinary(&entry)?;
        if entry.archived {
            return Err(MemoryError::InvalidArg(
                "memory is archived; restore before updating".into(),
            ));
        }
        if entry.revision != expected_revision {
            return Err(MemoryError::InvalidArg(format!(
                "revision conflict: expected {expected_revision}, found {}",
                entry.revision
            )));
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| MemoryError::InvalidArg("revision overflow".into()))?;
        let invalidate = patch.apply(&mut entry)?;
        ordinary(&entry)?;
        self.validate_write_path(&entry)?;
        if invalidate {
            super::enrichment::clear_embedding(&tx, id)?;
        }
        // Reuse the ordinary reserved-metadata merge, revision bump and both FTS projections.
        db::upsert_within_tx(&tx, &entry, self.vec_available, identity.as_deref())?;
        // Restore exact historical values if the save path normalized them. A patch
        // also has explicit retention and importance semantics independent of insert defaults.
        tx.execute(
            "UPDATE memories SET importance = ?1, retention_policy = ?2, source = ?3,
                 timestamp = ?4, valid_from = ?5, valid_until = ?6, last_access = ?7
             WHERE id = ?8 AND revision = ?9
               AND (importance, retention_policy, source, timestamp, valid_from, valid_until, last_access)
                   IS NOT (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![entry.importance, entry.retention_policy, entry.source, entry.timestamp,
                valid_from, entry.valid_until, entry.last_access, id, revision],
        )?;
        let updated = self
            .get(id)?
            .filter(|row| row.revision == revision)
            .ok_or_else(|| MemoryError::InvalidArg("memory revision conflict".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Replace an ordinary memory's body, or soft-archive it when text is absent.
    /// The active-row check and explicit-ID write share the same writer lock.
    pub fn edit_active_memory(
        &mut self,
        id: &str,
        expected_revision: i64,
        text: Option<&str>,
    ) -> Result<i64, MemoryError> {
        self.edit_active_memory_with(id, expected_revision, text, |_, _| Ok(()))
            .map(|(revision, _)| revision)
    }

    fn validate_editable_memory_entry(
        id: &str,
        entry: &MemoryEntry,
        allow_archived: bool,
    ) -> Result<(), MemoryError> {
        use crate::namespace;

        db::refuse_reserved_write_identity(
            id,
            &crate::path_router::normalize_path(&entry.path),
            &entry.topic,
            false,
            false,
        )?;
        // Ordinary MCP saves default to durable. Automatic lifecycle cleanup
        // skips those, but explicit revision-checked edits may change them.
        let mut check_entry = entry.clone();
        if allow_archived {
            check_entry.archived = false;
        }
        let protected = match super::memory_lifecycle::lifecycle_protection_reason(&check_entry) {
            Some("retention_policy") => !entry
                .retention_policy
                .as_deref()
                .is_some_and(|policy| policy.trim().eq_ignore_ascii_case("durable")),
            Some(_) => true,
            None => false,
        };
        // Model receipts and capture replay keys attest to the original
        // artifact. Only plain MCP saves (including legacy notes) are editable.
        // DB writes canonicalize mcp to external:mcp. Accept only those
        // two spellings, never arbitrary external producers. Checkpoints
        // share this origin, even when saved with a custom path and topic.
        // Enrichment deduplicates tags without regard to case and can
        // truncate the list. Also recognize the dated checkpoint envelope.
        let checkpoint = namespace::path_in_namespace(&entry.path, "/agent/checkpoints")
            || (entry.text.starts_with("Checkpoint: ")
                && entry
                    .text
                    .rsplit_once("\n\nRecorded at: ")
                    .is_some_and(|(_, at)| at.trim().parse::<jiff::Timestamp>().is_ok()))
            || ["checkpoint", "agent-session"].iter().all(|marker| {
                entry
                    .keywords
                    .iter()
                    .any(|keyword| keyword.trim().eq_ignore_ascii_case(marker))
            });
        let ordinary_save = matches!(entry.source.as_str(), "mcp" | "external:mcp")
            && !checkpoint
            && entry.metadata.get("capture_replay_key").is_none()
            && entry.metadata.get("provenance").is_none_or(|p| {
                p["tool_name"] == "save_memory"
                    && p["source_kind"] == "memory_write"
                    && p.get("model_invocation").is_none()
            });
        if !ordinary_save
            || namespace::is_internal_only_row(entry)
            || namespace::is_continuity_projection_entry(entry)
            || namespace::is_kanban_entry(entry)
            || namespace::is_handoff_entry(entry)
            || namespace::is_eval_entry(entry)
            || namespace::surface_of(entry) != namespace::Surface::Memory
            || protected
        {
            return Err(MemoryError::InvalidArg("protected memory".into()));
        }
        Ok(())
    }

    /// Replace an ordinary memory's body with caller-supplied in-transaction
    /// field preparation, or soft-archive it when text is absent.
    pub fn edit_active_memory_with<F>(
        &mut self,
        id: &str,
        expected_revision: i64,
        text: Option<&str>,
        prepare_update: F,
    ) -> Result<(i64, Option<MemoryEntry>), MemoryError>
    where
        F: FnOnce(&mut MemoryEntry, &str) -> Result<(), MemoryError>,
    {
        self.edit_active_memory_with_meta(id, expected_revision, text, "", "", prepare_update)
    }

    /// Same as [`Self::edit_active_memory_with`], recording caller-supplied
    /// `actor` and `reason` metadata in `memory_revisions` within the same
    /// SQLite transaction.
    pub fn edit_active_memory_with_meta<F>(
        &mut self,
        id: &str,
        expected_revision: i64,
        text: Option<&str>,
        actor: &str,
        reason: &str,
        prepare_update: F,
    ) -> Result<(i64, Option<MemoryEntry>), MemoryError>
    where
        F: FnOnce(&mut MemoryEntry, &str) -> Result<(), MemoryError>,
    {
        if self.admitted_partition.is_some() {
            return Err(MemoryError::PrivatePartitionRefused);
        }
        if self.is_wiki_corpus_store() {
            return Err(MemoryError::InvalidArg("cannot edit Wiki stores".into()));
        }
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut entry = db::get_active_resource_entry(&tx, id)?
            .ok_or_else(|| MemoryError::NotFound("active memory".into()))?;
        if !crate::temporal_normalize::entry_valid_at(
            &entry.valid_from,
            entry.valid_until.as_deref(),
            &entry.timestamp,
            &crate::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        ) {
            return Err(MemoryError::NotFound("active memory".into()));
        }
        Self::validate_editable_memory_entry(id, &entry, false)?;
        let conflict = || MemoryError::InvalidArg("memory revision conflict".into());
        if entry.revision != expected_revision {
            return Err(conflict());
        }
        let revision = expected_revision.checked_add(1).ok_or_else(conflict)?;
        let previous_text = entry.text.clone();
        let updated = if let Some(body) = text {
            db::refuse_retired_sticky_row_within_tx(&tx, id, "edited")?;
            let clean_body = crate::noise::scrub_think_tags(body);
            if clean_body.trim().is_empty() {
                return Err(MemoryError::InvalidArg("empty memory body".into()));
            }
            prepare_update(&mut entry, body)?;
            entry.text = body.to_owned();
            entry.vector = None;
            db::upsert_within_tx(&tx, &entry, self.vec_available, None)?;
            db::memory_revisions::record_memory_revision_within_tx(
                &tx,
                id,
                revision,
                "update",
                &previous_text,
                &clean_body,
                false,
                actor,
                reason,
                None,
            )?;
            db::get_active_resource_entry(&tx, id)?
        } else {
            if !db::archive_memory_revision_within_tx(&tx, id, expected_revision)? {
                return Err(conflict());
            }
            db::memory_revisions::record_memory_revision_within_tx(
                &tx,
                id,
                revision,
                "archive",
                &previous_text,
                &previous_text,
                true,
                actor,
                reason,
                None,
            )?;
            None
        };
        tx.commit()?;
        Ok((revision, updated))
    }

    /// Restore an archived ordinary memory (when `target_revision` is `None`),
    /// or roll back an active or archived ordinary memory to a prior revision's
    /// text (when `target_revision` is `Some`).
    ///
    /// Enforces optimistic concurrency control via `expected_revision` and the
    /// same reserved-identity and protected-memory guards as
    /// [`Self::edit_active_memory_with`]. Records one immutable row in
    /// `memory_revisions` within the same SQLite transaction.
    pub fn restore_memory_with<F>(
        &mut self,
        id: &str,
        expected_revision: i64,
        target_revision: Option<i64>,
        actor: &str,
        reason: &str,
        prepare_rollback: F,
    ) -> Result<(i64, Option<MemoryEntry>), MemoryError>
    where
        F: FnOnce(&mut MemoryEntry, &mut String) -> Result<(), MemoryError>,
    {
        if self.admitted_partition.is_some() {
            return Err(MemoryError::PrivatePartitionRefused);
        }
        if self.is_wiki_corpus_store() {
            return Err(MemoryError::InvalidArg("cannot edit Wiki stores".into()));
        }
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids = vec![id.to_string()];
        let mut entry = db::fetch_by_ids(&tx, &ids, true)?
            .remove(id)
            .ok_or_else(|| MemoryError::NotFound("memory".into()))?;
        Self::validate_editable_memory_entry(id, &entry, true)?;
        let conflict = || MemoryError::InvalidArg("memory revision conflict".into());
        if entry.revision != expected_revision {
            return Err(conflict());
        }
        let revision = expected_revision.checked_add(1).ok_or_else(conflict)?;
        let restored = if let Some(target_rev) = target_revision {
            if target_rev < 1 {
                return Err(MemoryError::InvalidArg(
                    "target_revision must be positive".into(),
                ));
            }
            db::refuse_retired_sticky_row_within_tx(&tx, id, "restored")?;
            let mut target_text =
                db::memory_revisions::resolve_revision_text_within_tx(&tx, id, target_rev)?
                    .ok_or_else(|| {
                        MemoryError::NotFound(format!("memory revision {target_rev}"))
                    })?;
            prepare_rollback(&mut entry, &mut target_text)?;
            let clean_body = crate::noise::scrub_think_tags(&target_text);
            if clean_body.trim().is_empty() {
                return Err(MemoryError::InvalidArg("empty memory body".into()));
            }
            let previous_text = entry.text.clone();
            entry.text = target_text;
            entry.archived = false;
            entry.vector = None;
            db::upsert_within_tx(&tx, &entry, self.vec_available, None)?;
            db::memory_revisions::record_memory_revision_within_tx(
                &tx,
                id,
                revision,
                "rollback",
                &previous_text,
                &clean_body,
                false,
                actor,
                reason,
                None,
            )?;
            db::get_active_resource_entry(&tx, id)?
        } else {
            if !entry.archived {
                return Err(MemoryError::InvalidArg("memory is not archived".into()));
            }
            if !db::restore_archived_revision_with_meta_within_tx(
                &tx,
                id,
                expected_revision,
                actor,
                reason,
            )? {
                return Err(conflict());
            }
            db::get_active_resource_entry(&tx, id)?
        };
        tx.commit()?;
        Ok((revision, restored))
    }

    /// List revision history rows for `memory_id` in descending revision order.
    pub fn list_memory_revisions(
        &self,
        memory_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<db::MemoryRevision>, usize), MemoryError> {
        if self.admitted_partition.is_some() {
            return Err(MemoryError::PrivatePartitionRefused);
        }
        db::memory_revisions::list_memory_revisions(&self.conn, memory_id, limit, offset)
    }

    /// Fetch a single entry by ID with archive visibility control.
    ///
    /// tachi#1569 deliberately leaves this route ungated, unlike the list
    /// family above. An id-addressed read has no `path_prefix`, so it has no
    /// shape to opt back in with (see
    /// [`crate::namespace::is_internal_only_row`]'s doc), and the store's own
    /// machinery addresses its bookkeeping rows by id through this exact
    /// wrapper — `foundry_runtime_ops::wiki_evolver`'s REM ledger validation
    /// calls `wiki_store.get_with_options("wiki-rem:…", true)` and treats a
    /// `None` as a hard "ledger missing" error. Gating here would break that
    /// on the Wiki store. The user-facing `get` surface stays filtered by
    /// `tachi-server`'s `readable_entry`, whose predicate
    /// (`is_internal_only_row`) is the exact negation of the wiki clause.
    pub fn get_with_options(
        &self,
        id: &str,
        include_archived: bool,
    ) -> Result<Option<MemoryEntry>, MemoryError> {
        let ids = vec![id.to_string()];
        let mut map = db::fetch_by_ids(&self.conn, &ids, include_archived)?;
        Ok(map.remove(id))
    }

    /// Read one current active entry for an MCP Resource response.
    ///
    /// The selected body, revision and lifecycle columns are materialized by
    /// one query so callers can hash and return the same row. Generic-store
    /// openers continue to refuse stamped private-partition databases before
    /// this accessor can be reached.
    pub fn get_active_resource_entry(&self, id: &str) -> Result<Option<MemoryEntry>, MemoryError> {
        if self.admitted_partition.is_some() {
            return Err(MemoryError::PrivatePartitionRefused);
        }
        db::get_active_resource_entry(&self.conn, id)
    }

    pub fn list_user_facing_wiki_entries(
        &self,
        path_prefix: &str,
        limit: usize,
        include_superseded: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_user_facing_wiki_entries(&self.conn, path_prefix, limit, include_superseded)
    }

    /// Compatibility access for diagnostics and typed helpers that operate on
    /// non-memory tables. `rusqlite::Connection` is inherently write-capable
    /// even through `&Connection`, so a connection authorizer
    /// (`db::open::install_reserved_reference_authorizer`) sits on every store
    /// connection. Auxiliary-table DML and non-protected `memories` content
    /// columns remain available through this seam; fixed typed store
    /// operations arm a private scoped token for the rest.
    ///
    /// # What is denied, stated without euphemism
    ///
    /// * **Every schema mutation.** CREATE/DROP of table, index, view,
    ///   trigger and virtual table — including all TEMP variants — plus ALTER
    ///   TABLE, ANALYZE and REINDEX. Not "protected DDL": *all* DDL. The
    ///   authorizer's allowlist is two byte-exact internal shapes (the
    ///   canonical `memories_reserved_refs_*`/search-generation triggers under
    ///   an armed schema-migration token, and the `ingest_stable_owner_fence`
    ///   temp pair under an armed owner-fence token). No name, table or
    ///   temp-ness a caller can choose lands inside it.
    /// * Raw `memories` INSERTs and UPDATEs of authority-bearing columns.
    /// * `ATTACH`/`DETACH` and `PRAGMA writable_schema`.
    ///
    /// Denied statements fail at prepare time with SQLite's generic
    /// `not authorized`, which names neither the rule nor the alternative —
    /// hence this comment.
    ///
    /// # Injecting a mid-transaction store-write failure in a test
    ///
    /// Do **not** reach for `CREATE TEMP TRIGGER` through this seam. It is
    /// denied, so the fixture dies on `not authorized` before it ever reaches
    /// the code under test, and the test asserts nothing (tachi#1443 — four
    /// such fixtures in two PRs in one day).
    ///
    /// The sanctioned route is a **second, unguarded connection to the same
    /// database file**, which carries no authorizer. Install the failing
    /// trigger there, then drive the code under test through the store:
    ///
    /// * from `tachi-server`:
    ///   `crate::test_support::with_unrestricted_fixture_connection(path, op)`
    ///   (see `tests/skill_tests/builtin_ingest/ingest_source.rs`);
    /// * from `memcore`: `rusqlite::Connection::open(&path)` against the
    ///   store's own file (see `store/vault.rs`'s
    ///   `vault_replace_api_key_pool_rolls_back_when_rotation_write_fails`).
    ///
    /// Two constraints come with it, both fail-closed if ignored:
    ///
    /// 1. The store must be **file-backed**. An `open_in_memory()` store has
    ///    no path for a second connection to open, so a fixture that needs
    ///    injected failure must use a `tempfile`-backed store instead.
    /// 2. A temp trigger dies with the connection that created it, so the
    ///    injected trigger must be **persistent** — and a persistent
    ///    non-canonical trigger left behind makes the database refuse to open
    ///    (`db::open::validate_persistent_trigger_inventory`). Drop it before
    ///    anything reopens the file, or keep the file disposable.
    ///
    /// When no injected failure is needed at all, prefer a deterministic
    /// no-DDL failure (a missing row, a violated constraint): see
    /// `store/vault.rs`'s
    /// `vault_touch_entries_atomic_rolls_back_every_touch_when_one_name_is_missing`.
    /// Operator-authorized ACP capability grant on an admitted identity
    /// (#1960): one write transaction (row update + audit receipt) under
    /// the reserved-reference authorization the audit row guard requires.
    #[cfg(feature = "admin")]
    pub fn grant_agent_acp_capability(
        &mut self,
        agent_identity_id: &str,
        grant: &crate::db::agent_capability::AcpCapabilityGrant,
        actor: &str,
    ) -> Result<serde_json::Value, crate::error::MemoryError> {
        let flag = std::sync::Arc::clone(&self.reserved_reference_write);
        crate::db::agent_capability::grant_agent_acp_capability(
            self.connection_mut(),
            &flag,
            agent_identity_id,
            grant,
            actor,
        )
    }

    /// Operator-authorized ACP capability revoke (#1960); same transaction
    /// and audit guarantees as the grant.
    #[cfg(feature = "admin")]
    pub fn revoke_agent_acp_capability(
        &mut self,
        agent_identity_id: &str,
        actor: &str,
    ) -> Result<serde_json::Value, crate::error::MemoryError> {
        let flag = std::sync::Arc::clone(&self.reserved_reference_write);
        crate::db::agent_capability::revoke_agent_acp_capability(
            self.connection_mut(),
            &flag,
            agent_identity_id,
            actor,
        )
    }

    /// Absent from non-test portable builds (#1585 review round 2): a bare
    /// `&Connection` is a raw-SQL bypass of the `store_identity` write-once
    /// guards, so external portable consumers do not get it. Admin builds
    /// (tachi-server and friends) and in-crate tests keep it.
    #[cfg(any(feature = "admin", test))]
    pub fn connection(&self) -> &Connection {
        assert!(
            self.admitted_partition.is_none(),
            "private partition handles do not expose a raw SQLite connection"
        );
        &self.conn
    }

    /// Compatibility access for typed helpers that need a transaction on
    /// non-memory tables (`Connection::transaction` requires `&mut`), notably
    /// exec-env/resource/claim and recall-proposal operations. It carries the
    /// same connection-level restrictions as [`Self::connection`] — including
    /// the blanket DDL denial and the fault-injection guidance documented
    /// there, which is what a test wanting to break one of these transactions
    /// needs to read first.
    /// Gated identically to [`Self::connection`] and for the same reason
    /// (#1585 review round 2): a `&mut Connection` is the same raw-SQL bypass
    /// with strictly more power.
    #[cfg(any(feature = "admin", test))]
    pub fn connection_mut(&mut self) -> &mut Connection {
        assert!(
            self.admitted_partition.is_none(),
            "private partition handles do not expose a raw SQLite connection"
        );
        &mut self.conn
    }

    /// Run a TRUNCATE WAL checkpoint to reclaim the `-wal` file.
    ///
    /// Default PASSIVE auto-checkpoints merge WAL frames into the DB but never
    /// shrink the `-wal` file, so a write burst (or long-lived readers blocking
    /// truncation) lets it balloon — observed as a 25 MB orphaned WAL on a busy
    /// agent DB. A periodic TRUNCATE checkpoint reclaims it when readers are
    /// quiet. Best-effort: returns Ok even if SQLite reports a busy checkpoint.
    pub fn checkpoint_wal_truncate(&self) -> Result<(), MemoryError> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(MemoryError::from)
    }

    /// Opportunistic background checkpoint: do not wait for external readers
    /// while the host holds its writer gate. The ordinary timeout is restored
    /// before returning. SQLite reports zero for both a disabled timeout and
    /// an opaque custom busy callback; leave those policies untouched.
    pub fn checkpoint_wal_truncate_if_idle(&self) -> Result<(), MemoryError> {
        let previous_ms: u32 = self
            .conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        if previous_ms == 0 {
            return Ok(());
        }
        let mut restore = CheckpointBusyTimeout {
            conn: &self.conn,
            previous: Duration::from_millis(u64::from(previous_ms)),
            restored: false,
        };
        self.conn.busy_timeout(Duration::ZERO)?;
        let checkpoint = self.checkpoint_wal_truncate();
        restore.restore()?;
        checkpoint
    }

    /// Run `PRAGMA optimize` on the write connection.
    ///
    /// SQLite's query planner relies on `sqlite_stat1` (populated by
    /// `ANALYZE`) to choose between candidate indexes; on a long-lived,
    /// heavily-written DB that table goes stale as row-count/value
    /// distributions shift, and the planner can mis-pick an index that made
    /// sense at `ANALYZE` time but no longer reflects the data (observed:
    /// the planner favoring `idx_memories_archived` over a more selective
    /// index once `memories` grew past its original shape). `PRAGMA
    /// optimize` runs SQLite's own heuristic — a lightweight `ANALYZE` only
    /// on tables it judges likely to have stale statistics — so it's safe
    /// and cheap to call often; the project's own docs recommend it "run
    /// occasionally, or once before closing the database." Best-effort: a
    /// failure here should never fail whatever else the caller was doing.
    pub fn run_optimize(&self) -> Result<(), MemoryError> {
        let _authorization = db::authorize_planner_maintenance(&self.reserved_reference_write)?;
        self.conn
            .execute_batch("PRAGMA optimize;")
            .map_err(MemoryError::from)
    }

    /// Merge each full-text index that has split into more than
    /// [`FTS_COMPACT_SEGMENTS`] segments, returning how many were merged.
    ///
    /// Every upsert deletes and reinserts its FTS rows. FTS5's automatic merge
    /// leaves the superseded entries in its larger segments, so a rewrite-heavy
    /// store keeps growing and every MATCH reads the dead entries. A merged
    /// index stays under the threshold, so an idle store is not rewritten.
    pub fn compact_fts(&self) -> Result<usize, MemoryError> {
        let mut merged = 0;
        for table in ["memories_fts", "memories_symbolic_fts"] {
            if !db::table_exists(&self.conn, table)? {
                continue;
            }
            let segments: i64 = self.conn.query_row(
                &format!("SELECT COUNT(DISTINCT segid) FROM {table}_idx"),
                [],
                |row| row.get(0),
            )?;
            if segments <= FTS_COMPACT_SEGMENTS {
                continue;
            }
            // Writers take the FTS lock inside their transaction; take them in
            // the same order here.
            let tx = rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            {
                let _fts = db::acquire_fts_sync_lock();
                tx.execute(
                    &format!("INSERT INTO {table}({table}) VALUES('optimize')"),
                    [],
                )?;
            }
            tx.commit()?;
            merged += 1;
        }
        Ok(merged)
    }

    /// Fetch multiple newest entries up to a limit (used for dedup).
    pub fn get_all(&self, limit: usize) -> Result<Vec<MemoryEntry>, MemoryError> {
        self.get_all_with_options(limit, false)
    }

    /// Fetch newest entries with archive visibility control.
    ///
    /// tachi#1569: like every list route on this store, the Wiki corpus's
    /// internal rows are excluded in SQL when this handle *is* the Wiki
    /// corpus — before the `limit` is applied, so bookkeeping rows can no
    /// longer starve the caller's budget and then be dropped downstream.
    pub fn get_all_with_options(
        &self,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::get_all(
            &self.conn,
            limit,
            include_archived,
            self.is_wiki_corpus_store(),
        )
    }

    /// Id of an active non-REM row with the EXACT `path` and `text`, via a
    /// direct SQL predicate (no recency-window cutoff to hide behind — see
    /// `db::find_exact_path_text_id`'s doc for the #1041 F6 bug this fixes).
    pub fn find_exact_path_text_id(
        &self,
        path: &str,
        text: &str,
    ) -> Result<Option<String>, MemoryError> {
        db::find_exact_path_text_id(&self.conn, path, text)
    }

    /// List entries under a path (exact + descendants) with SQL pushdown.
    pub fn list_by_path(
        &self,
        path_prefix: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_by_path(
            &self.conn,
            path_prefix,
            limit,
            include_archived,
            self.is_wiki_corpus_store(),
        )
    }

    /// User-visible rows under a prefix, newest first. Explicit namespace opt-ins
    /// apply before the requested limit; only accepted rows have their bodies read.
    pub fn list_visible_by_path(
        &self,
        path_prefix: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_visible_by_path(
            &self.conn,
            path_prefix,
            limit,
            include_archived,
            self.is_wiki_corpus_store(),
        )
    }

    /// List active, unsuperseded entries under a path (exact + descendants).
    pub fn list_by_path_active_unsuperseded(
        &self,
        path_prefix: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_by_path_active_unsuperseded(
            &self.conn,
            path_prefix,
            limit,
            self.is_wiki_corpus_store(),
        )
    }

    /// List entries under a path (exact + descendants), newest-first by
    /// `timestamp`. Use this instead of `list_by_path` when the caller wants
    /// a recency-first view and applies `limit` as a hard cutoff — see
    /// `list_by_path_recent`'s doc comment for why `list_by_path`'s
    /// `path ASC` primary sort can silently drop the newest rows.
    pub fn list_by_path_recent(
        &self,
        path_prefix: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_by_path_recent(
            &self.conn,
            path_prefix,
            limit,
            include_archived,
            self.is_wiki_corpus_store(),
        )
    }

    /// Automatic context read: exclude fixtures before the recency limit.
    /// Explicit audit lists and id-addressed reads retain their existing view.
    pub fn list_by_path_recent_for_recall(
        &self,
        path_prefix: &str,
        limit: usize,
        include_archived: bool,
        include_test: bool,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_by_path_recent_for_recall(
            &self.conn,
            path_prefix,
            limit,
            include_archived,
            self.is_wiki_corpus_store(),
            include_test,
        )
    }

    /// Check both sides of an overwrite under the same writer lock.
    pub fn upsert_scoped(
        &mut self,
        entry: &MemoryEntry,
        domains: &crate::DomainFilter,
    ) -> Result<bool, MemoryError> {
        Ok(self
            .upsert_scoped_for_embedding(entry, domains, false)?
            .is_some())
    }

    /// Domain-checked upsert that atomically invalidates any stale embedding
    /// and generation stamp inside the same `BEGIN IMMEDIATE` transaction
    /// whenever the active embedding input document (`text` or `summary` under
    /// `summary_first`) changes and no replacement vector is supplied.
    /// Returns `Some(was_archived)` when the ID already existed, or `None` for
    /// a newly created row.
    pub fn upsert_scoped_for_embedding(
        &mut self,
        entry: &MemoryEntry,
        domains: &crate::DomainFilter,
        summary_first: bool,
    ) -> Result<Option<bool>, MemoryError> {
        self.upsert_scoped_for_embedding_inner(entry, domains, summary_first, false, false, None)
    }

    /// Portable ordinary-note save: inside one `BEGIN IMMEDIATE` transaction,
    /// enforces domain admission, optionally refuses absent IDs (for cross-store
    /// shadow guards), refuses implicit revival of archived rows, carries over
    /// active `access_count`/`scored_count`/`last_access`, and invalidates stale
    /// embeddings when the active embedding document changes.
    pub fn upsert_portable_note_for_embedding(
        &mut self,
        entry: &MemoryEntry,
        domains: &crate::DomainFilter,
        summary_first: bool,
        refuse_if_absent_error: Option<&str>,
    ) -> Result<bool, MemoryError> {
        self.upsert_scoped_for_embedding_inner(
            entry,
            domains,
            summary_first,
            true,
            true,
            refuse_if_absent_error,
        )
        .map(|previous| previous.is_some())
    }

    fn upsert_scoped_for_embedding_inner(
        &mut self,
        entry: &MemoryEntry,
        domains: &crate::DomainFilter,
        summary_first: bool,
        refuse_archived: bool,
        preserve_active_access: bool,
        refuse_if_absent_error: Option<&str>,
    ) -> Result<Option<bool>, MemoryError> {
        fn embedding_doc<'a>(text: &'a str, summary: &'a str, summary_first: bool) -> &'a str {
            let (first, fallback) = if summary_first {
                (summary, text)
            } else {
                (text, summary)
            };
            if first.trim().is_empty() {
                fallback.trim()
            } else {
                first.trim()
            }
        }
        domains.validate()?;
        self.validate_write_path(entry)?;
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        type ExistingRow = (
            Option<String>,
            String,
            String,
            bool,
            i64,
            i64,
            Option<String>,
        );
        let previous: Option<ExistingRow> = tx
            .query_row(
                "SELECT domain, text, summary, archived, access_count, scored_count, last_access \
                 FROM memories WHERE id = ?1",
                [&entry.id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        if !domains.allows(entry.domain.as_deref())
            || previous
                .as_ref()
                .is_some_and(|(old_domain, ..)| !domains.allows(old_domain.as_deref()))
        {
            return Err(MemoryError::InvalidArg("Forbidden domain".into()));
        }
        if previous.is_none() {
            if let Some(message) = refuse_if_absent_error {
                return Err(MemoryError::InvalidArg(message.to_string()));
            }
        }
        if refuse_archived
            && previous
                .as_ref()
                .is_some_and(|(_, _, _, archived, ..)| *archived)
        {
            return Err(MemoryError::InvalidArg(format!(
                "memory '{}' is archived; restore it first with memory_restore",
                entry.id
            )));
        }
        let mut effective = entry.clone();
        if preserve_active_access {
            if let Some((_, _, _, false, access_count, scored_count, last_access)) = &previous {
                effective.access_count = *access_count;
                effective.scored_count = *scored_count;
                effective.last_access = last_access.clone();
            }
        }
        db::upsert_within_tx(&tx, &effective, self.vec_available, None)?;
        if effective.vector.is_none() {
            if let Some((_, old_text, old_summary, ..)) = &previous {
                let (new_text, new_summary): (String, String) = tx.query_row(
                    "SELECT text, summary FROM memories WHERE id = ?1",
                    [&effective.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if embedding_doc(old_text, old_summary, summary_first)
                    != embedding_doc(&new_text, &new_summary, summary_first)
                {
                    super::enrichment::clear_embedding(&tx, &effective.id)?;
                }
            }
        }
        tx.commit()?;
        Ok(previous.map(|(_, _, _, archived, ..)| archived))
    }
    pub fn delete_if_revision(
        &mut self,
        id: &str,
        expected_revision: i64,
        expected_domain: Option<&str>,
    ) -> Result<LifecycleResult, MemoryError> {
        self.apply_lifecycle(
            id,
            LifecycleAction::Delete,
            expected_domain,
            Some(expected_revision),
        )
    }
    /// None leaves the domain unrestricted. A supplied name never matches SQL NULL.
    pub fn apply_lifecycle(
        &mut self,
        id: &str,
        action: LifecycleAction,
        expected_domain: Option<&str>,
        expected_revision: Option<i64>,
    ) -> Result<LifecycleResult, MemoryError> {
        let domains = expected_domain
            .map(|name| crate::DomainFilter::One(name.into()))
            .unwrap_or_default();
        self.apply_lifecycle_scoped(id, action, &domains, expected_revision)
    }

    /// Authorize the current row under the same write lock as the mutation.
    pub fn apply_lifecycle_scoped(
        &mut self,
        id: &str,
        action: LifecycleAction,
        domains: &crate::DomainFilter,
        expected_revision: Option<i64>,
    ) -> Result<LifecycleResult, MemoryError> {
        domains.validate()?;
        // Canonical deletion trims IDs. Never let that redirect a lifecycle request.
        if id.is_empty() || id != id.trim() {
            return Err(MemoryError::InvalidArg(
                "expected a nonempty ID without surrounding whitespace".into(),
            ));
        }
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT domain,revision,archived FROM memories WHERE id=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((domain, rev, archived)) = row else {
            return Ok(LifecycleResult::NotFound);
        };
        if !domains.allows(domain.as_deref()) {
            return Ok(LifecycleResult::Forbidden);
        }
        if expected_revision.is_some_and(|v| v != rev) {
            return Ok(LifecycleResult::RevisionConflict);
        }
        let changed = match action {
            LifecycleAction::Archive if archived => return Ok(LifecycleResult::AlreadyApplied),
            LifecycleAction::Restore if !archived => return Ok(LifecycleResult::AlreadyApplied),
            LifecycleAction::Archive => db::archive_memory_revision_within_tx(&tx, id, rev)?,
            LifecycleAction::Restore => db::restore_archived_revision_within_tx(&tx, id, rev)?,
            LifecycleAction::Delete => {
                db::delete_memory_within_tx(&tx, id, self.vec_available, self.profile)?
            }
        };
        if !changed {
            return Ok(LifecycleResult::RevisionConflict);
        }
        tx.commit()?;
        Ok(LifecycleResult::Applied)
    }
    /// Delete a memory entry by ID. Returns true if found and deleted.
    pub fn delete(&mut self, id: &str) -> Result<bool, MemoryError> {
        let _authorization =
            db::authorize_reserved_reference_write(&self.reserved_reference_write)?;
        let db_label = self.db_label.clone();
        let profile = self.profile;
        db::retry_memory_locked("delete", &db_label, || {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let deleted = db::delete_memory_within_tx(&tx, id, self.vec_available, profile)?;
            tx.commit()?;
            Ok(deleted)
        })
    }

    /// Whether canonical deletion has permanently retired this projection ID
    /// in this store. This read does not modify source events or create state.
    pub fn is_projection_retired(&self, id: &str) -> Result<bool, MemoryError> {
        db::is_projection_retired(&self.conn, id)
    }

    /// Confirm a projection fixed point under the same writer exclusion and
    /// retirement gate as an upsert. Never accept a stale planning read.
    pub fn verify_projection_replay(&self, expected: &MemoryEntry) -> Result<bool, MemoryError> {
        self.validate_write_path(expected)?;
        db::retry_memory_locked("verify projection replay", &self.db_label, || {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            db::refuse_retired_projection_write(&tx, &expected.id)?;
            let matches = self.get(&expected.id)?.as_ref() == Some(expected);
            tx.commit()?;
            Ok(matches)
        })
    }

    pub fn list_wiki_duplicate_candidates(
        &self,
        path: &str,
        topic: &str,
        parent_path: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        db::list_wiki_duplicate_candidates(&self.conn, path, topic, parent_path, Some(limit))
    }

    /// Run PRAGMA quick_check to detect database corruption early.
    /// Returns Ok(true) if healthy, Ok(false) if corrupt.
    pub fn quick_check(&self) -> Result<bool, MemoryError> {
        let result: String = self
            .conn
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        Ok(result == "ok")
    }

    /// Get aggregate statistics about the memory store.
    pub fn stats(&self, include_archived: bool) -> Result<StatsResult, MemoryError> {
        db::stats(&self.conn, include_archived)
    }

    /// Count only the rows needed by lightweight status surfaces.
    pub fn memory_count(&self, include_archived: bool) -> Result<u64, MemoryError> {
        self.memory_count_scoped(include_archived, &crate::DomainFilter::AllAuthorized)
    }
    pub fn memory_count_scoped(
        &self,
        include_archived: bool,
        domains: &crate::DomainFilter,
    ) -> Result<u64, MemoryError> {
        domains.validate()?;
        let count = self.conn.query_row(
            "SELECT COUNT(*) FROM memories WHERE (?1 = 1 OR archived = 0)
             AND (?2 IS NULL OR domain IN (SELECT value FROM json_each(?2)))",
            rusqlite::params![
                include_archived,
                domains.names().map(crate::search::domain_json)
            ],
            |row| row.get::<_, i64>(0),
        )?;
        u64::try_from(count)
            .map_err(|_| MemoryError::Internal("memory count was negative".to_string()))
    }

    /// Verify that the admitted memory table can be read, touching at most one
    /// row. This is a readiness probe; use `quick_check` for integrity checks
    /// and `stats` for whole-store aggregates.
    pub fn probe_readable(&self) -> Result<(), MemoryError> {
        self.conn
            .query_row("SELECT EXISTS(SELECT 1 FROM memories LIMIT 1)", [], |_| {
                Ok(())
            })?;
        Ok(())
    }
}

struct CheckpointBusyTimeout<'a> {
    conn: &'a rusqlite::Connection,
    previous: Duration,
    restored: bool,
}

impl CheckpointBusyTimeout<'_> {
    fn restore(&mut self) -> rusqlite::Result<()> {
        self.conn.busy_timeout(self.previous)?;
        self.restored = true;
        Ok(())
    }
}

impl Drop for CheckpointBusyTimeout<'_> {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore();
        }
    }
}

/// Search is the user-visible read boundary where a short-lived startup or
/// migration lock must not leak into otherwise healthy Memory/Wiki sections.
/// SQLite's busy handler covers `BUSY`, but `LOCKED` can return immediately;
/// this bounded policy covers both without changing unrelated read methods.
const SEARCH_LOCK_RETRY_BUDGET: Duration = Duration::from_secs(3);
const SEARCH_LOCK_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(25);
const SEARCH_LOCK_RETRY_MAX_BACKOFF: Duration = Duration::from_millis(400);

fn retry_search_locked<T>(
    db_label: &str,
    mut operation: impl FnMut() -> Result<T, MemoryError>,
) -> Result<T, MemoryError> {
    let started = Instant::now();
    let mut backoff = SEARCH_LOCK_RETRY_INITIAL_BACKOFF;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        match operation() {
            Ok(value) => {
                if attempt > 1 {
                    tracing::info!(
                        op = "search",
                        db_label,
                        attempts = attempt,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "memcore search lock retry: recovered from database busy/locked"
                    );
                }
                return Ok(value);
            }
            Err(MemoryError::Sqlite(error))
                if db::sqlite_error_is_locked(&error)
                    && started.elapsed().saturating_add(backoff) < SEARCH_LOCK_RETRY_BUDGET =>
            {
                tracing::warn!(
                    op = "search",
                    db_label,
                    attempt,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    backoff_ms = backoff.as_millis() as u64,
                    "memcore search lock retry: database busy/locked, backing off"
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(SEARCH_LOCK_RETRY_MAX_BACKOFF);
            }
            Err(error) => {
                if attempt > 1
                    || matches!(&error, MemoryError::Sqlite(e) if db::sqlite_error_is_locked(e))
                {
                    let error_kind = if matches!(&error, MemoryError::Sqlite(e) if db::sqlite_error_is_locked(e))
                    {
                        "sqlite_locked"
                    } else if matches!(&error, MemoryError::Sqlite(_)) {
                        "sqlite_other"
                    } else {
                        "non_sqlite"
                    };
                    tracing::error!(
                        op = "search",
                        db_label,
                        attempts = attempt,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        error_kind,
                        "memcore search lock retry: giving up after database busy/locked retries"
                    );
                }
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "admin")]
    #[test]
    fn portable_store_ignores_include_superseded_env() {
        // Isolate the override from every other test, including concurrent readers.
        if std::env::var("TACHI_SEARCH_INCLUDE_SUPERSEDED").as_deref() != Ok("1") {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "store::crud::tests::portable_store_ignores_include_superseded_env",
                ])
                .env("TACHI_SEARCH_INCLUDE_SUPERSEDED", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert!(crate::search::include_superseded_env_override_active());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("portable.db");
        let context =
            db::DbOpenContext::create_fresh().with_exact_profile(db::StoreProfile::PortableKernel);
        let mut store = MemoryStore::open_with_context(path.to_str().unwrap(), &context).unwrap();
        for id in ["old", "new"] {
            store
                .upsert(&store_identity_entry(id, "/notes", "citrine"))
                .unwrap();
        }
        assert!(store.supersede_memory("old", "new").unwrap());
        for hits in [
            store.search("citrine", None).unwrap(),
            store.search_with_receipt("citrine", None).unwrap().0,
            store.search_prepare_access("citrine", None).unwrap().0,
        ] {
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entry.id, "new");
        }
        let explicit = SearchOptions {
            include_superseded: true,
            ..Default::default()
        };
        assert_eq!(store.search("citrine", Some(explicit)).unwrap().len(), 2);
    }

    #[test]
    fn update_ordinary_memory_preserves_history_and_refreshes_projections() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let mut note = store_identity_entry("cas", "/notes", "quartz");
        note.domain = Some("blue".into());
        note.retention_policy = Some("durable".into());
        note.vector = Some(vec![1.; 1024]);
        store.upsert(&note).unwrap();
        assert_eq!(store.search("quartz", None).unwrap().len(), 1);
        let before = store.get("cas").unwrap().unwrap();
        assert!(before.access_count > 0 && before.scored_count > 0);
        let blue = DomainFilter::One("blue".into());
        let patch = PortableMemoryPatch {
            path: Some("notes//edited".into()),
            keywords: Some(vec!["heliotrope".into()]),
            importance: Some(2.0),
            retention_policy: Some(None),
            metadata: Some(serde_json::json!({"source_refs":["forged"], "color":"pink"})),
            ..Default::default()
        };
        let row = store
            .update_ordinary_memory_scoped("cas", 1, &blue, patch.clone())
            .unwrap();
        assert_eq!(row.revision, 2);
        assert_eq!(row.path, "/notes/edited");
        assert_eq!(row.retention_policy, None);
        assert_eq!(row.importance, 1.0);
        assert_eq!(row.metadata["color"], "pink");
        assert!(row.metadata.get("source_refs").is_none());
        assert_eq!(row.access_count, before.access_count);
        assert_eq!(row.scored_count, before.scored_count);
        assert_eq!(row.recall_count, before.recall_count);
        assert_eq!(row.query_diversity, before.query_diversity);
        assert_eq!(row.last_access, before.last_access);
        assert_eq!(row.timestamp, before.timestamp);
        assert_eq!(row.valid_from, before.valid_from);
        assert_eq!(row.tier, before.tier);
        assert_eq!(row.source, before.source);
        assert_eq!(row.domain, before.domain);
        assert_eq!(row.vector, before.vector);
        let stale = store
            .update_ordinary_memory_scoped("cas", 1, &blue, patch)
            .unwrap_err();
        assert!(stale
            .to_string()
            .contains("revision conflict: expected 1, found 2"));
        let row = store
            .update_ordinary_memory_scoped(
                "cas",
                2,
                &blue,
                PortableMemoryPatch {
                    summary: Some("<think>ignore</think>amethyst".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(row.summary, "amethyst");
        assert!(row.vector.is_none());
        for table in ["memories_fts", "memories_symbolic_fts"] {
            let summary: String = store
                .conn
                .query_row(
                    &format!("SELECT summary FROM {table} WHERE id='cas'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(summary, "amethyst");
        }
    }

    #[test]
    fn update_ordinary_memory_rejects_forbidden_archived_and_reserved_rows() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let patch = PortableMemoryPatch {
            text: Some("edited".into()),
            ..Default::default()
        };
        for (id, path) in [
            ("ordinary", "/notes"),
            ("cache", "/recall-cache/v1"),
            ("endpoint", "/anchors/probe"),
        ] {
            store
                .upsert(&store_identity_entry(id, path, "original"))
                .unwrap();
        }
        let all = DomainFilter::AllAuthorized;
        let denied = store
            .update_ordinary_memory_scoped(
                "ordinary",
                1,
                &DomainFilter::One("blue".into()),
                patch.clone(),
            )
            .unwrap_err();
        assert!(denied.to_string().contains("Forbidden domain"));
        for id in ["cache", "endpoint"] {
            assert!(store
                .update_ordinary_memory_scoped(id, 1, &all, patch.clone())
                .is_err());
        }
        store
            .apply_lifecycle("ordinary", LifecycleAction::Archive, None, Some(1))
            .unwrap();
        let archived = store
            .update_ordinary_memory_scoped("ordinary", 2, &all, patch)
            .unwrap_err();
        assert!(archived.to_string().contains("restore before updating"));
        assert_eq!(
            store
                .get_with_options("ordinary", true)
                .unwrap()
                .unwrap()
                .text,
            "original"
        );
    }

    #[test]
    fn access_plan_cannot_finalize_against_another_store_with_the_same_label() {
        let mut a = MemoryStore::open_in_memory().expect("store A");
        let mut b = MemoryStore::open_in_memory().expect("store B");
        assert_eq!(a.db_label, b.db_label);
        assert_ne!(a.instance_id, b.instance_id);
        for store in [&mut a, &mut b] {
            store
                .upsert(&store_identity_entry("shared-id", "/probe", "shared query"))
                .unwrap();
        }
        let (mut results, plan) = a
            .search_prepare_access("shared query", None)
            .expect("prepare A");
        assert!(!results.is_empty());
        let error = b
            .finalize_search_access(plan, results.iter_mut())
            .expect_err("cross-store finalize must fail");
        assert!(error.to_string().contains("store instance"), "{error}");
        let b_entry = b.get("shared-id").unwrap().unwrap();
        assert_eq!(b_entry.access_count, 0);
        assert_eq!(b_entry.scored_count, 0);
    }

    #[test]
    fn access_plan_prepared_on_read_only_handle_finalizes_on_same_physical_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("project.db");
        let mut writer =
            MemoryStore::open_with_label(db_path.to_str().unwrap(), "proj").expect("writer");
        writer
            .upsert(&store_identity_entry(
                "pooled-hit",
                "/probe",
                "pooled search needle",
            ))
            .unwrap();
        let reader = MemoryStore::open_read_only_with_label(db_path.to_str().unwrap(), "proj")
            .expect("reader");
        assert_ne!(reader.instance_id, writer.instance_id);
        assert!(reader.shares_physical_database(&writer));

        let (mut results, plan) = reader
            .search_prepare_access("pooled search needle", None)
            .expect("prepare on read-only handle");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].entry.access_count, 0);

        writer
            .finalize_search_access(plan, results.iter_mut())
            .expect("finalize on matching physical writer");
        assert_eq!(results[0].entry.access_count, 1);
        assert_eq!(results[0].entry.scored_count, 1);
        assert!(results[0].entry.last_access.is_some());
        let persisted = writer.get("pooled-hit").unwrap().unwrap();
        assert_eq!(persisted.access_count, 1);
        assert_eq!(persisted.scored_count, 1);
    }

    #[test]
    fn access_plan_prepared_on_file_store_refuses_different_physical_file_with_same_label() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path_a = dir.path().join("a.db");
        let path_b = dir.path().join("b.db");
        let mut writer_a =
            MemoryStore::open_with_label(path_a.to_str().unwrap(), "proj").expect("writer A");
        let mut writer_b =
            MemoryStore::open_with_label(path_b.to_str().unwrap(), "proj").expect("writer B");
        for store in [&mut writer_a, &mut writer_b] {
            store
                .upsert(&store_identity_entry(
                    "same-id",
                    "/probe",
                    "distinct file needle",
                ))
                .unwrap();
        }
        let reader_a = MemoryStore::open_read_only_with_label(path_a.to_str().unwrap(), "proj")
            .expect("reader A");
        let (mut results, plan) = reader_a
            .search_prepare_access("distinct file needle", None)
            .expect("prepare A");
        let error = writer_b
            .finalize_search_access(plan, results.iter_mut())
            .expect_err("different physical DB must refuse");
        assert!(error.to_string().contains("store instance"), "{error}");
        let entry_b = writer_b.get("same-id").unwrap().unwrap();
        assert_eq!(entry_b.access_count, 0);
        assert_eq!(entry_b.scored_count, 0);
    }

    #[test]
    fn access_plan_finalize_on_read_only_handle_is_a_safe_noop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ro.db");
        {
            let mut writer =
                MemoryStore::open_with_label(db_path.to_str().unwrap(), "proj").expect("writer");
            writer
                .upsert(&store_identity_entry("ro-hit", "/probe", "readonly needle"))
                .unwrap();
        }
        let reader = MemoryStore::open_read_only_with_label(db_path.to_str().unwrap(), "proj")
            .expect("reader");
        let (mut results, plan) = reader
            .search_prepare_access("readonly needle", None)
            .expect("prepare on ro");
        reader
            .finalize_search_access(plan, results.iter_mut())
            .expect("finalize on read-only store must stay a safe noop");
        assert_eq!(results[0].entry.access_count, 0);
    }

    #[test]
    fn readiness_probe_is_bounded_but_still_reads_the_memory_table() {
        let mut store = MemoryStore::open_in_memory().expect("fixture store");
        for index in 0..128 {
            store
                .upsert(&store_identity_entry(
                    &format!("probe-{index}"),
                    "/probe",
                    "fixture",
                ))
                .expect("seed memories");
        }
        // A full stats scan exhausts this VM budget, while a one-row probe
        // still succeeds. No wall-clock threshold depends on runner speed.
        store
            .conn
            .progress_handler(100, Some(|| true))
            .expect("install VM budget");
        store.probe_readable().expect("bounded readiness read");
        assert!(
            store.stats(false).is_err(),
            "full scan must exceed the budget"
        );
        store
            .conn
            .progress_handler(0, None::<fn() -> bool>)
            .expect("clear VM budget");

        // An injected read fault must propagate rather than return a constant
        // success from a SELECT that never touches the admitted memory table.
        store
            .conn
            .progress_handler(1, Some(|| true))
            .expect("inject read failure");
        assert!(
            store.probe_readable().is_err(),
            "read errors must propagate"
        );
        store
            .conn
            .progress_handler(0, None::<fn() -> bool>)
            .expect("clear read failure");
        store
            .probe_readable()
            .expect("read recovers after the fault");
    }

    #[test]
    fn background_checkpoint_skips_external_readers_and_later_reclaims_wal() {
        let dir = tempfile::tempdir().expect("checkpoint fixture");
        let path = dir.path().join("checkpoint.db");
        let mut store = MemoryStore::open(path.to_str().unwrap()).expect("open store");
        store
            .conn
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        store
            .upsert(&store_identity_entry("before", "/checkpoint", "before"))
            .unwrap();
        store.checkpoint_wal_truncate().unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM memories;")
            .unwrap();
        store
            .upsert(&store_identity_entry("after", "/checkpoint", "after"))
            .unwrap();
        let started = Instant::now();
        store
            .checkpoint_wal_truncate_if_idle()
            .expect("busy checkpoint is best effort");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must not spend the foreground 5s busy budget"
        );
        assert_eq!(
            reader
                .query_row("SELECT COUNT(*) FROM memories", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(
            store.get("after").unwrap().is_some(),
            "committed write survives a skipped checkpoint"
        );
        let wal = path.with_extension("db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        reader.execute_batch("ROLLBACK").unwrap();
        store
            .checkpoint_wal_truncate_if_idle()
            .expect("quiet checkpoint");
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert_eq!(
            store
                .conn
                .pragma_query_value(None, "busy_timeout", |row| row.get::<_, u32>(0))
                .unwrap(),
            5000
        );
    }

    #[test]
    fn background_checkpoint_preserves_timeout_on_error_and_custom_handler() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().expect("checkpoint policy fixture");
        let path = dir.path().join("checkpoint.db");
        let mut store = MemoryStore::open(path.to_str().unwrap()).unwrap();
        store
            .upsert(&store_identity_entry("row", "/checkpoint", "row"))
            .unwrap();
        store
            .conn
            .busy_timeout(Duration::from_millis(1234))
            .unwrap();
        store
            .conn
            .execute_batch("BEGIN; SELECT COUNT(*) FROM memories;")
            .unwrap();
        assert!(
            store.checkpoint_wal_truncate_if_idle().is_err(),
            "checkpoint inside a read transaction must fail"
        );
        assert_eq!(
            store
                .conn
                .pragma_query_value(None, "busy_timeout", |row| row.get::<_, u32>(0))
                .unwrap(),
            1234
        );
        store.conn.execute_batch("ROLLBACK").unwrap();

        store
            .conn
            .busy_handler(Some(|_| {
                CALLS.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .unwrap();
        store
            .checkpoint_wal_truncate_if_idle()
            .expect("opaque handler is left untouched");
        assert_eq!(CALLS.load(Ordering::SeqCst), 0);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(store.conn.execute_batch("BEGIN IMMEDIATE").is_err());
        assert!(
            CALLS.load(Ordering::SeqCst) > 0,
            "custom callback must still handle foreground contention"
        );
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn search_retries_a_real_sqlite_lock_and_preserves_exhaustion_errors() {
        let path = crate::test_fixtures::test_fixture_path(format!(
            "memcore-search-lock-retry-{}.db",
            uuid::Uuid::new_v4()
        ));
        let path_string = path.to_string_lossy().into_owned();
        let store = MemoryStore::open(&path_string).expect("open search store");
        store
            .conn
            .busy_timeout(Duration::ZERO)
            .expect("disable SQLite's opaque busy wait for discrimination");
        store
            .conn
            .pragma_update(None, "journal_mode", "DELETE")
            .expect("use rollback journal so an exclusive lock blocks readers");

        let locker = Connection::open(&path).expect("open independent lock owner");
        locker
            .busy_timeout(Duration::ZERO)
            .expect("disable locker busy wait");
        locker
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .expect("hold a real exclusive SQLite lock");

        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            locker.execute_batch("ROLLBACK;").expect("release lock");
        });
        store
            .search(
                "first search after health",
                Some(SearchOptions {
                    record_access: false,
                    ..Default::default()
                }),
            )
            .expect("search should recover when the real lock clears within budget");
        release.join().expect("lock owner thread");

        let persistent_locker = Connection::open(&path).expect("open persistent lock owner");
        persistent_locker
            .busy_timeout(Duration::ZERO)
            .expect("disable locker busy wait");
        persistent_locker
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .expect("hold persistent real lock");
        let error = store
            .search(
                "honest exhaustion",
                Some(SearchOptions {
                    record_access: false,
                    ..Default::default()
                }),
            )
            .expect_err("persistent lock must remain an honest failure");
        assert!(
            matches!(error, MemoryError::Sqlite(ref sqlite) if db::sqlite_error_is_locked(sqlite)),
            "retry exhaustion must preserve the typed SQLite lock error: {error}"
        );
        persistent_locker
            .execute_batch("ROLLBACK;")
            .expect("release persistent lock");
        drop(store);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn search_with_receipt_preserves_store_vector_capability_and_db_label() {
        let store = MemoryStore::open_in_memory().expect("open test store");
        let (_, receipt) = store
            .search_with_receipt(
                "no matching content",
                Some(SearchOptions {
                    vec_available: !store.vec_available,
                    record_access: false,
                    ..Default::default()
                }),
            )
            .expect("receipt search");

        assert_eq!(receipt.operation, SearchReceiptOperation::MemoryStoreSearch);
        assert_eq!(
            receipt.database_scope,
            SearchReceiptDatabaseScope::Label("unknown".to_string())
        );
        assert_eq!(
            receipt
                .candidates
                .expect("candidate phase ran")
                .vec_available,
            store.vec_available,
            "store capability, not caller input, controls the vector channel"
        );
    }

    fn store_identity_entry(id: &str, path: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            path: path.to_string(),
            summary: text.to_string(),
            text: text.to_string(),
            importance: 0.7,
            timestamp: "2026-07-31T00:00:00Z".to_string(),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".to_string(),
            topic: String::new(),
            keywords: Vec::new(),
            persons: Vec::new(),
            entities: Vec::new(),
            location: String::new(),
            source: "manual".to_string(),
            scope: "general".to_string(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            vector: None,
            retention_policy: None,
            domain: None,
            metadata: serde_json::json!({}),
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        }
    }

    /// tachi#1569 fixture: a file-backed store opened with an explicit
    /// manifest label, seeded with one ordinary row and one recall-cache row.
    /// Both ids carry the same needle so one query reaches both, and both
    /// paths are write-legal in *any* labelled store, so the wiki and
    /// non-wiki fixtures differ only by the store's identity — which is the
    /// whole point of the comparison.
    fn store_with_internal_rows(label: &str) -> (MemoryStore, std::path::PathBuf) {
        let path = crate::test_fixtures::test_fixture_path(format!(
            "memcore-store-identity-{}-{}.db",
            label,
            uuid::Uuid::new_v4()
        ));
        let path_string = path.to_string_lossy().into_owned();
        let mut store =
            MemoryStore::open_with_label(&path_string, label).expect("open labelled store");

        store
            .upsert(&store_identity_entry(
                "store-identity-ordinary",
                "/notes/store-identity",
                "StoreIdentityNeedle ordinary user-facing content",
            ))
            .expect("seed ordinary row");
        store
            .upsert(&store_identity_entry(
                "store-identity-cache",
                "/recall-cache/store-identity",
                "StoreIdentityNeedle rendered recall rows",
            ))
            .expect("seed recall-cache row");

        (store, path)
    }

    fn search_ids(store: &MemoryStore, path_prefix: Option<&str>) -> Vec<String> {
        let mut ids = store
            .search(
                "StoreIdentityNeedle",
                Some(SearchOptions {
                    top_k: 20,
                    candidates_per_channel: 20,
                    record_access: false,
                    path_prefix: path_prefix.map(str::to_owned),
                    ..Default::default()
                }),
            )
            .expect("search")
            .into_iter()
            .map(|result| result.entry.id)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    /// (a) An unscoped query against the Wiki store must not return the
    /// store's internal rows — and the reason must be the store's identity,
    /// not the request's shape, which is what the identical query against an
    /// identically-seeded non-wiki store proves is *not* doing the work here.
    /// A handle opened read-only cannot write access history. Recording used
    /// to stay on by default there and fail the whole search with `attempt to
    /// write a readonly database`.
    #[test]
    fn read_only_store_searches_with_default_options_instead_of_failing_to_record() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("read-only-search.sqlite");
        let path = path.to_str().expect("utf8 path");
        {
            let mut writer = MemoryStore::open(path).expect("open writable store");
            writer
                .upsert(&store_identity_entry(
                    "read-only-entry",
                    "/probe/read-only",
                    "zebra habitat in the savanna",
                ))
                .expect("seed entry");
        }

        let reader = MemoryStore::open_read_only_with_label(path, "probe").expect("open read-only");

        let by_default = reader.search("zebra", None).expect("default options");
        assert_eq!(by_default.len(), 1);
        let requested = SearchOptions {
            record_access: true,
            ..SearchOptions::default()
        };
        let explicit = reader
            .search("zebra", Some(requested))
            .expect("recording requested");
        assert_eq!(explicit.len(), 1);
        assert_eq!(
            explicit[0].entry.access_count, 0,
            "a read-only handle reports the stored counters"
        );
    }

    #[test]
    fn unscoped_search_of_the_wiki_store_excludes_internal_rows() {
        let (wiki_store, wiki_path) = store_with_internal_rows("wiki");
        assert!(wiki_store.is_wiki_corpus_store());
        assert_eq!(
            search_ids(&wiki_store, None),
            vec!["store-identity-ordinary".to_string()],
            "an unscoped read of the wiki store must not surface its recall-cache rows"
        );
        drop(wiki_store);
        let _ = std::fs::remove_file(wiki_path);
    }

    /// (b) The frozen tachi#1569 decision: an explicit `/recall-cache`
    /// `path_prefix` still reaches those rows through the store-keyed gate.
    /// Without this the SQL clause would drop them before the Rust classifier
    /// (`is_namespace_search_noise`'s opt-in) could hand them back.
    #[test]
    fn recall_cache_opt_in_survives_the_store_keyed_gate() {
        let (wiki_store, wiki_path) = store_with_internal_rows("wiki");
        assert_eq!(
            search_ids(&wiki_store, Some("/recall-cache")),
            vec!["store-identity-cache".to_string()],
            "an explicit /recall-cache prefix is an opt-in, not a leak"
        );
        drop(wiki_store);
        let _ = std::fs::remove_file(wiki_path);
    }

    /// (c) A store that is not the Wiki corpus is unaffected: same rows, same
    /// query, no gate. (The rows still reach the caller here because the Rust
    /// noise classifier is a ranking-time filter for search *results*, and
    /// this store is not the wiki corpus, so nothing in SQL excludes them.)
    #[test]
    fn a_non_wiki_store_is_not_gated_by_store_identity() {
        let (project_store, project_path) = store_with_internal_rows("some-project");
        assert!(!project_store.is_wiki_corpus_store());
        assert!(
            project_store
                .list_by_path("/recall-cache", 10, false)
                .expect("list")
                .iter()
                .any(|entry| entry.id == "store-identity-cache"),
            "a non-wiki store must keep returning every row it did before"
        );
        drop(project_store);
        let _ = std::fs::remove_file(project_path);
    }

    /// The list family is the surface tachi#1561 had to patch server-side
    /// because it never reached the wiki clause at all. Store identity now
    /// excludes internal rows *before* the `LIMIT` is applied.
    #[test]
    fn list_routes_of_the_wiki_store_exclude_internal_rows_before_the_limit() {
        let (wiki_store, wiki_path) = store_with_internal_rows("wiki");
        let listed = wiki_store.list_by_path("/", 10, false).expect("list");
        assert!(
            listed
                .iter()
                .any(|entry| entry.id == "store-identity-ordinary"),
            "ordinary rows must still list"
        );
        assert!(
            !listed
                .iter()
                .any(|entry| entry.id == "store-identity-cache"),
            "the wiki store's internal rows must not consume a list budget"
        );

        // …and the same opt-in applies here.
        let opted_in = wiki_store
            .list_by_path("/recall-cache", 10, false)
            .expect("list opted in");
        assert!(
            opted_in
                .iter()
                .any(|entry| entry.id == "store-identity-cache"),
            "an explicit /recall-cache list prefix opts back in, exactly as search does"
        );

        let recent = wiki_store
            .list_by_path_recent("/", 10, false)
            .expect("list recent");
        assert!(!recent
            .iter()
            .any(|entry| entry.id == "store-identity-cache"));
        let all = wiki_store.get_all(10).expect("get_all");
        assert!(!all.iter().any(|entry| entry.id == "store-identity-cache"));

        // Id-addressed reads stay ungated on purpose: the store's own
        // machinery fetches its bookkeeping rows this way (see
        // `get_with_options`' doc).
        assert!(
            wiki_store
                .get("store-identity-cache")
                .expect("get by id")
                .is_some(),
            "an id-addressed read must still resolve internal rows"
        );
        drop(wiki_store);
        let _ = std::fs::remove_file(wiki_path);
    }

    #[test]
    fn upsert_portable_note_enforces_archived_and_counters_atomically_across_handles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("portable-save-race.db");
        let path_str = path.to_string_lossy().to_string();
        let ctx =
            db::DbOpenContext::create_fresh().with_exact_profile(db::StoreProfile::PortableKernel);
        let mut handle_a = MemoryStore::open_with_context(&path_str, &ctx).expect("open a");
        let mut handle_b = MemoryStore::open_with_context(
            &path_str,
            &db::DbOpenContext::open_existing_deny()
                .with_exact_profile(db::StoreProfile::PortableKernel),
        )
        .expect("open b");

        let mut note = MemoryEntry {
            id: "cross-handle-note".into(),
            path: "/notes".into(),
            summary: String::new(),
            text: "cobalt beacon".into(),
            importance: 0.6,
            timestamp: "2026-12-29T00:00:00Z".into(),
            valid_from: "2026-12-29T00:00:00Z".into(),
            valid_until: None,
            category: "fact".into(),
            topic: String::new(),
            keywords: vec![],
            persons: vec![],
            entities: vec![],
            location: String::new(),
            source: "portable-server".into(),
            scope: "project".into(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            vector: None,
            retention_policy: None,
            domain: None,
            metadata: serde_json::Value::Null,
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".into(),
        };
        assert!(!handle_a
            .upsert_portable_note_for_embedding(&note, &DomainFilter::AllAuthorized, false, None)
            .expect("initial save"));

        // Handle B searches and advances access_count/scored_count/last_access.
        let hits = handle_b.search("cobalt beacon", None).expect("search b");
        assert_eq!(hits.len(), 1);
        let after_search = handle_b
            .get(&note.id)
            .expect("get b")
            .expect("present after search");
        assert_eq!(after_search.access_count, 1);
        assert!(after_search.last_access.is_some());

        // Handle A overwrites with zeroed access_count in incoming MemoryEntry;
        // atomic in-tx carry-over preserves Handle B's counters.
        note.text = "cobalt beacon updated".into();
        note.access_count = 0;
        note.scored_count = 0;
        note.last_access = None;
        assert!(handle_a
            .upsert_portable_note_for_embedding(&note, &DomainFilter::AllAuthorized, false, None)
            .expect("overwrite a"));
        let after_overwrite = handle_b
            .get(&note.id)
            .expect("get after overwrite")
            .expect("present");
        assert_eq!(after_overwrite.text, "cobalt beacon updated");
        assert_eq!(after_overwrite.access_count, 1);
        assert_eq!(after_overwrite.scored_count, after_search.scored_count);
        assert_eq!(after_overwrite.last_access, after_search.last_access);

        // Handle B archives the row; Handle A's save must refuse atomically
        // without reviving the archived row.
        handle_b
            .apply_lifecycle(&note.id, crate::LifecycleAction::Archive, None, None)
            .expect("archive b");
        note.text = "must not revive".into();
        let err = handle_a
            .upsert_portable_note_for_embedding(&note, &DomainFilter::AllAuthorized, false, None)
            .unwrap_err();
        assert!(err.to_string().contains("archived"), "got: {err}");
        let still_archived = handle_b
            .get_with_options(&note.id, true)
            .expect("get archived")
            .expect("row remains");
        assert!(still_archived.archived);
        assert_eq!(still_archived.text, "cobalt beacon updated");
    }
}
