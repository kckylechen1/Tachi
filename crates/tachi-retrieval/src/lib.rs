//! Portable retrieval. Hosts own credentials, provider deadlines and execution of
//! blocking store work. No store guard crosses a provider await.
use memcore::{
    DomainFilter, EmbeddingGeneration, MemoryEntry, MemoryError, MemoryStore, ReadOnlyStorePool,
    SearchOptions, SearchResult, VectorBackfillEntry, VectorBackfillScope,
};
use serde::Serialize;
use serde_json::json;
use std::sync::{Arc, Mutex, MutexGuard};
use tachi_model_api::{Embedder, EmbeddingSpec, InputKind, ModelError, Reranker};

pub const NATIVE_DIMENSIONS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RetrievalMode {
    Offline,
    Auto,
    Required,
}

pub type EgressFilter = dyn Fn(&str) -> bool + Send + Sync;

#[derive(Clone, Default)]
pub struct RetrievalProviders {
    pub embedder: Option<Arc<dyn Embedder>>,
    pub reranker: Option<Arc<dyn Reranker>>,
    /// Additional host policy. Return true to allow this exact provider input.
    pub egress_filter: Option<Arc<EgressFilter>>,
}

#[derive(Clone, Debug)]
pub struct RetrievalPolicy {
    pub mode: RetrievalMode,
    pub embed_on_save: bool,
    pub rerank_enabled: bool,
    pub adaptive_rerank: bool,
    pub screen_secrets_before_egress: bool,
    pub rerank_candidates: usize,
    pub max_batch_size: usize,
    /// Applied by the host when constructing its transport.
    pub remote_timeout_ms: u64,
}

impl Default for RetrievalPolicy {
    fn default() -> Self {
        Self {
            mode: RetrievalMode::Auto,
            embed_on_save: true,
            rerank_enabled: true,
            adaptive_rerank: false,
            screen_secrets_before_egress: true,
            rerank_candidates: 40,
            max_batch_size: 128,
            remote_timeout_ms: 10000,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct EmbeddingInputPolicy {
    pub summary_first: bool,
}

impl EmbeddingInputPolicy {
    fn generation(self, spec: &EmbeddingSpec) -> EmbeddingGeneration {
        EmbeddingGeneration {
            provider: spec.provider.clone(),
            model: spec.model.clone(),
            dimensions: spec.dimensions,
            input_version: spec.input_version,
            summary_first: self.summary_first,
        }
    }
}

pub fn prepare_document(text: &str, summary: &str, policy: EmbeddingInputPolicy) -> String {
    let (first, fallback) = if policy.summary_first {
        (summary, text)
    } else {
        (text, summary)
    };
    if first.trim().is_empty() {
        fallback.trim()
    } else {
        first.trim()
    }
    .to_owned()
}

#[derive(Debug, Serialize, PartialEq)]
pub enum EmbeddingOutcome {
    Stored { model: String, dimensions: usize },
    Pending { reason: String },
    Skipped { reason: String },
}

#[derive(Debug, Serialize)]
pub struct EmbeddingStatus {
    pub mode: RetrievalMode,
    pub spec: Option<EmbeddingSpec>,
    pub eligible: usize,
    pub pending: usize,
    pub mismatched_generation: usize,
}

#[derive(Clone, Debug)]
pub struct BackfillRequest {
    pub domains: DomainFilter,
    pub limit: usize,
    pub batch_size: usize,
    pub include_cache: bool,
    pub dry_run: bool,
    pub reembed_mismatched: bool,
}

impl Default for BackfillRequest {
    fn default() -> Self {
        Self {
            limit: 1000,
            domains: DomainFilter::default(),
            batch_size: 32,
            include_cache: false,
            dry_run: false,
            reembed_mismatched: false,
        }
    }
}

#[derive(Default, Debug, Serialize)]
pub struct BackfillReport {
    pub eligible: usize,
    pub pending: usize,
    pub attempted: usize,
    pub written: usize,
    pub skipped_revision: usize,
    pub skipped_policy: usize,
    pub failed: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum RetrievalError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Store(#[from] MemoryError),
    #[error("store lock poisoned")]
    Poisoned,
    #[error("remote retrieval blocked by egress policy")]
    EgressBlocked,
    #[error("retrieval offline")]
    Offline,
    #[error("batch size must be positive")]
    InvalidBatch,
}

fn lock(store: &Mutex<MemoryStore>) -> Result<MutexGuard<'_, MemoryStore>, RetrievalError> {
    store.lock().map_err(|_| RetrievalError::Poisoned)
}

#[derive(Clone, Default)]
pub struct RetrievalService {
    pub providers: RetrievalProviders,
    pub policy: RetrievalPolicy,
    pub input: EmbeddingInputPolicy,
}

/// Snapshot read back under the same lock as the upsert.
pub struct SavedDocument {
    row: VectorBackfillEntry,
    document: String,
    input: EmbeddingInputPolicy,
}

impl SavedDocument {
    fn write(
        &self,
        store: &mut MemoryStore,
        vector: &[f32],
        spec: &EmbeddingSpec,
    ) -> Result<bool, MemoryError> {
        // A deleted ID can be reinserted at the same revision during the request.
        let Some(current) = store.get_with_options(&self.row.id, true)? else {
            return Ok(false);
        };
        if current.domain != self.row.domain
            || current.revision != self.row.revision
            || current.text != self.row.text
            || current.summary != self.row.summary
        {
            return Ok(false);
        }
        store.update_embedding_with_generation_if_current(
            &current,
            vector,
            &self.input.generation(spec),
        )
    }
}

pub struct VectorWrite {
    snapshot: SavedDocument,
    vector: Vec<f32>,
    spec: EmbeddingSpec,
}

impl VectorWrite {
    pub fn commit(self, store: &mut MemoryStore) -> EmbeddingOutcome {
        match self.snapshot.write(store, &self.vector, &self.spec) {
            Ok(true) => EmbeddingOutcome::Stored {
                model: self.spec.model,
                dimensions: self.spec.dimensions,
            },
            Ok(false) => EmbeddingOutcome::Skipped {
                reason: "document changed or deleted".into(),
            },
            Err(_) => EmbeddingOutcome::Pending {
                reason: "vector write failed".into(),
            },
        }
    }
}

impl RetrievalService {
    fn allows_egress(&self, text: &str) -> bool {
        !(self.policy.screen_secrets_before_egress
            && memcore::secret_scan::contains_secret_like(text))
            && self
                .providers
                .egress_filter
                .as_ref()
                .is_none_or(|allow| allow(text))
    }

    fn check_saved_egress(&self, document: &str) -> Result<(), EmbeddingOutcome> {
        if self.allows_egress(document) {
            Ok(())
        } else {
            Err(EmbeddingOutcome::Skipped {
                reason: "excluded by egress policy".into(),
            })
        }
    }

    fn embedder(&self) -> Result<&dyn Embedder, RetrievalError> {
        if self.policy.mode == RetrievalMode::Offline {
            return Err(RetrievalError::Offline);
        }
        self.providers
            .embedder
            .as_deref()
            .ok_or(ModelError::NotConfigured.into())
    }

    fn reranker(&self) -> Option<&dyn Reranker> {
        self.providers
            .reranker
            .as_deref()
            .filter(|_| self.policy.mode != RetrievalMode::Offline && self.policy.rerank_enabled)
    }

    async fn embed(
        &self,
        texts: &[String],
        kind: InputKind,
    ) -> Result<(EmbeddingSpec, Vec<Vec<f32>>), RetrievalError> {
        let provider = self.embedder()?;
        let spec = provider.spec();
        if spec.dimensions != NATIVE_DIMENSIONS {
            return Err(ModelError::DimensionMismatch {
                expected: NATIVE_DIMENSIONS,
                actual: spec.dimensions,
            }
            .into());
        }
        let vectors = provider.embed(texts, kind).await?;
        if vectors.len() != texts.len() {
            return Err(ModelError::InvalidResponse.into());
        }
        for vector in &vectors {
            if vector.len() != spec.dimensions {
                return Err(ModelError::DimensionMismatch {
                    expected: spec.dimensions,
                    actual: vector.len(),
                }
                .into());
            }
            if !vector.iter().all(|x| x.is_finite()) {
                return Err(ModelError::InvalidResponse.into());
            }
        }
        Ok((spec, vectors))
    }

    /// Call immediately after upsert, before releasing the writer's lock.
    pub fn saved_document(
        &self,
        store: &MemoryStore,
        id: &str,
    ) -> Result<SavedDocument, EmbeddingOutcome> {
        self.saved_document_scoped(store, id, &DomainFilter::AllAuthorized)
    }
    pub fn saved_document_scoped(
        &self,
        store: &MemoryStore,
        id: &str,
        domains: &DomainFilter,
    ) -> Result<SavedDocument, EmbeddingOutcome> {
        if !self.policy.embed_on_save || self.embedder().is_err() {
            return Err(EmbeddingOutcome::Skipped {
                reason: "embedding inactive".into(),
            });
        }
        let entry = store
            .get(id)
            .map_err(|_| EmbeddingOutcome::Pending {
                reason: "read failed".into(),
            })?
            .ok_or_else(|| EmbeddingOutcome::Skipped {
                reason: "deleted".into(),
            })?;
        let document = self.document(&entry);
        if !domains.allows(entry.domain.as_deref())
            || memcore::is_anchor_entry(&entry)
            || memcore::is_recall_cache_entry(&entry)
            || document.is_empty()
        {
            return Err(EmbeddingOutcome::Skipped {
                reason: "excluded by input policy".into(),
            });
        }
        self.check_saved_egress(&document)?;
        Ok(SavedDocument {
            row: VectorBackfillEntry {
                domain: entry.domain,
                id: entry.id,
                revision: entry.revision,
                text: entry.text,
                summary: entry.summary,
            },
            document,
            input: self.input,
        })
    }

    pub fn document(&self, entry: &MemoryEntry) -> String {
        prepare_document(&entry.text, &entry.summary, self.input)
    }

    /// Run under the save lock even when provider calls are disabled.
    pub fn invalidate_stale_embedding_if_document_changed(
        &self,
        store: &mut MemoryStore,
        id: &str,
        previous_document: Option<&str>,
    ) -> Result<bool, MemoryError> {
        let Some(old) = previous_document else {
            return Ok(false);
        };
        let Some(current) = store.get_with_options(id, true)? else {
            return Ok(false);
        };
        if self.document(&current) == old {
            return Ok(false);
        }
        store.clear_embedding_if_revision(&current.id, current.revision)
    }

    pub async fn embed_saved(
        &self,
        snapshot: SavedDocument,
    ) -> Result<VectorWrite, EmbeddingOutcome> {
        // A host may pass a snapshot prepared under a different service's policy.
        self.check_saved_egress(&snapshot.document)?;
        let (spec, mut vectors) = self
            .embed(
                std::slice::from_ref(&snapshot.document),
                InputKind::Document,
            )
            .await
            .map_err(|error| EmbeddingOutcome::Pending {
                reason: error.to_string(),
            })?;
        Ok(VectorWrite {
            snapshot,
            vector: vectors.remove(0),
            spec,
        })
    }

    pub async fn save(
        &self,
        store: &Mutex<MemoryStore>,
        entry: &MemoryEntry,
    ) -> Result<EmbeddingOutcome, RetrievalError> {
        let snapshot = {
            let mut db = lock(store)?;
            db.upsert_scoped_for_embedding(
                entry,
                &DomainFilter::AllAuthorized,
                self.input.summary_first,
            )?;
            self.saved_document(&db, &entry.id)
        };
        let snapshot = match snapshot {
            Ok(s) => s,
            Err(outcome) => return Ok(outcome),
        };
        Ok(match self.embed_saved(snapshot).await {
            Ok(write) => write.commit(&mut *lock(store)?),
            Err(outcome) => outcome,
        })
    }

    /// Prepare once per query, even when the host fans out to several stores.
    pub async fn prepare_query(
        &self,
        query: &str,
        options: &mut SearchOptions,
    ) -> Result<(), RetrievalError> {
        if self.policy.mode == RetrievalMode::Offline {
            return Ok(());
        }
        if !self.allows_egress(query) {
            return if self.policy.mode == RetrievalMode::Required {
                Err(RetrievalError::EgressBlocked)
            } else {
                Ok(())
            };
        }
        if options.query_vec.is_none() {
            match self.embed(&[query.to_owned()], InputKind::Query).await {
                Ok((_, mut vectors)) => options.query_vec = vectors.pop(),
                Err(error) if self.policy.mode == RetrievalMode::Required => return Err(error),
                Err(_) => {}
            }
        }
        if self.reranker().is_some() {
            options.top_k = options.top_k.max(self.policy.rerank_candidates);
            options.candidates_per_channel = options.candidates_per_channel.max(options.top_k);
        }
        Ok(())
    }

    /// Preserve source store indices so only the selected rows are finalized.
    pub async fn rerank(
        &self,
        query: &str,
        results: &mut Vec<(usize, SearchResult)>,
        top_k: usize,
    ) {
        let Some(provider) = self.reranker() else {
            return;
        };
        if results.is_empty()
            || (self.policy.adaptive_rerank && confident_local_ranking(results, top_k))
        {
            return;
        }
        if !self.allows_egress(query) {
            return;
        }
        let limit = top_k.max(self.policy.rerank_candidates);
        let mut documents = Vec::with_capacity(results.len().min(limit));
        for (_, result) in results.iter() {
            let document = self.document(&result.entry);
            if !self.allows_egress(&document) {
                return;
            }
            if documents.len() < limit {
                documents.push(document);
            }
        }
        if documents.is_empty() {
            return;
        }
        results.truncate(documents.len());
        let Ok(ranked) = provider.rerank(query, &documents, documents.len()).await else {
            return;
        };
        let mut seen = vec![false; results.len()];
        if ranked.len() != results.len()
            || ranked.iter().any(|r| {
                !r.score.is_finite()
                    || r.index >= seen.len()
                    || std::mem::replace(&mut seen[r.index], true)
            })
        {
            return;
        }
        let order: Vec<_> = ranked.iter().map(|r| (r.index, r.score)).collect();
        let rows: Vec<_> = results
            .iter()
            .enumerate()
            .map(|(i, (_, r))| json!({"index":i,"score":{"final":r.score.final_score}}))
            .collect();
        *results = memcore::search::merge_rerank_order_with_hybrid_floor(&rows, &order, top_k)
            .into_iter()
            .map(|row| {
                let mut winner = results[row["index"].as_u64().unwrap() as usize].clone();
                winner.1.score.final_score = row["score"]["final"].as_f64().unwrap();
                winner
            })
            .collect();
    }

    pub async fn search(
        &self,
        store: &Mutex<MemoryStore>,
        query: &str,
        mut options: SearchOptions,
    ) -> Result<Vec<SearchResult>, RetrievalError> {
        let top_k = options.top_k;
        self.prepare_query(query, &mut options).await?;
        let (results, plan) = lock(store)?.search_prepare_access(query, Some(options))?;
        self.finish_search(store, query, top_k, results, plan).await
    }

    pub async fn search_with_read_pool(
        &self,
        readers: &ReadOnlyStorePool,
        writer: &Mutex<MemoryStore>,
        query: &str,
        mut options: SearchOptions,
    ) -> Result<Vec<SearchResult>, RetrievalError> {
        let top_k = options.top_k;
        self.prepare_query(query, &mut options).await?;
        let (results, plan) = readers
            .checkout()?
            .search_prepare_access(query, Some(options))?;
        self.finish_search(writer, query, top_k, results, plan)
            .await
    }

    async fn finish_search(
        &self,
        store: &Mutex<MemoryStore>,
        query: &str,
        top_k: usize,
        results: Vec<SearchResult>,
        plan: memcore::search::SearchAccessPlan,
    ) -> Result<Vec<SearchResult>, RetrievalError> {
        let mut candidates = results.into_iter().map(|r| (0, r)).collect();
        self.rerank(query, &mut candidates, top_k).await;
        let mut winners: Vec<_> = candidates.into_iter().take(top_k).map(|(_, r)| r).collect();
        lock(store)?.finalize_search_access(plan, &mut winners)?;
        Ok(winners)
    }

    pub fn status(
        &self,
        store: &Mutex<MemoryStore>,
        include_cache: bool,
    ) -> Result<EmbeddingStatus, RetrievalError> {
        self.status_scoped(store, include_cache, &DomainFilter::AllAuthorized)
    }
    pub fn status_scoped(
        &self,
        store: &Mutex<MemoryStore>,
        include_cache: bool,
        domains: &DomainFilter,
    ) -> Result<EmbeddingStatus, RetrievalError> {
        let scope = VectorBackfillScope { include_cache };
        let spec = self.providers.embedder.as_ref().map(|p| p.spec());
        let db = lock(store)?;
        let counts = db.vector_backfill_counts_scoped(scope, domains)?;
        let mismatched_generation = match &spec {
            Some(spec) if self.policy.mode != RetrievalMode::Offline => db
                .count_mismatched_embedding_generations_scoped(
                    scope,
                    domains,
                    &self.input.generation(spec),
                )?,
            _ => 0,
        };
        Ok(EmbeddingStatus {
            mode: self.policy.mode,
            spec,
            mismatched_generation,
            eligible: counts.total,
            pending: counts.pending,
        })
    }

    pub async fn backfill(
        &self,
        store: &Mutex<MemoryStore>,
        request: BackfillRequest,
    ) -> Result<BackfillReport, RetrievalError> {
        let scope = VectorBackfillScope {
            include_cache: request.include_cache,
        };
        let counts = lock(store)?.vector_backfill_counts_scoped(scope, &request.domains)?;
        let mut report = BackfillReport {
            eligible: counts.total,
            pending: counts.pending,
            ..Default::default()
        };
        if request.dry_run {
            return Ok(report);
        }
        let provider = self.embedder()?;
        let size = request.batch_size.min(self.policy.max_batch_size);
        if size == 0 {
            return Err(RetrievalError::InvalidBatch);
        }
        let expected = request
            .reembed_mismatched
            .then(|| self.input.generation(&provider.spec()));
        let entries = {
            let db = lock(store)?;
            let mut entries = db.vector_backfill_entries_scoped(
                scope,
                Some(request.limit.min(counts.pending)),
                &request.domains,
            )?;
            let remaining = request.limit.saturating_sub(entries.len());
            if let Some(expected) = expected.filter(|_| remaining > 0) {
                entries.extend(db.mismatched_embedding_generation_entries_scoped(
                    scope,
                    Some(remaining),
                    &request.domains,
                    &expected,
                )?);
            }
            entries
        };
        for batch in entries.chunks(size) {
            let mut rows = Vec::new();
            let mut texts = Vec::new();
            for row in batch {
                let text = prepare_document(&row.text, &row.summary, self.input);
                if text.is_empty() || !self.allows_egress(&text) {
                    report.skipped_policy += 1;
                    continue;
                }
                rows.push(row);
                texts.push(text);
            }
            if texts.is_empty() {
                continue;
            }
            report.attempted += texts.len();
            let Ok((spec, vectors)) = self.embed(&texts, InputKind::Document).await else {
                report.failed += texts.len();
                continue;
            };
            for ((row, document), vector) in rows.into_iter().zip(texts).zip(vectors) {
                let snapshot = SavedDocument {
                    row: row.clone(),
                    document,
                    input: self.input,
                };
                match snapshot.write(&mut *lock(store)?, &vector, &spec) {
                    Ok(true) => report.written += 1,
                    Ok(false) => report.skipped_revision += 1,
                    Err(_) => report.failed += 1,
                }
            }
        }
        Ok(report)
    }
}

fn confident_local_ranking(results: &[(usize, SearchResult)], top_k: usize) -> bool {
    if results.len() < 2 {
        return true;
    }
    if results.len() > top_k {
        return false;
    }
    // Graph expansion may append rows out of score order. Keep the original order intact.
    let mut leader = &results[0].1.score;
    let mut runner_up = f64::NEG_INFINITY;
    for (_, row) in &results[1..] {
        if row.score.final_score > leader.final_score {
            runner_up = leader.final_score;
            leader = &row.score;
        } else {
            runner_up = runner_up.max(row.score.final_score);
        }
    }
    leader.final_score > 0.0
        && (runner_up <= 0.0 || leader.final_score >= runner_up * 1.35)
        && leader.symbolic >= 0.50
}

#[cfg(test)]
mod tests;
