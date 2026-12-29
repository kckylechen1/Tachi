//! Portable MCP memory, lifecycle and embedding tools over portable-kernel.
//!
//! Deliberately excluded (the #924 "denied surface"): briefing/checkpoint
//! (entangled with dispatch/handoff), the removed `tachi_gh`, dispatch/ship, hub CLI,
//! foundry job queue, vault secrets, PR lifecycle. Those live in `tachi-server`
//! and cannot be reached from here — this crate does not depend on it.

use crate::config::HostPolicy;
#[cfg(test)]
use portable_kernel::DomainFilter;
use portable_kernel::{LifecycleAction, MemoryError, ReadOnlyStorePool};
use std::sync::{Arc, Mutex};

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use serde_json::json;

use portable_kernel::{DecayPolicy, MemoryEntry, MemoryStore, RecordWriter, SearchOptions};
use tachi_params::portable::{
    normalized_candidates_per_channel, normalized_top_k, GetParams as ScopedGetParams, UpdateParams,
};
pub use tachi_params::portable::{
    BackfillParams, EmbeddingParams, LifecycleParams, MemoryActionParams, SaveParams, SearchParams,
    StatusParams,
};
#[cfg(test)]
use tachi_params::portable::{HybridWeightsParams, DEFAULT_SEARCH_TOP_K, MAX_SEARCH_TOP_K};

// The typed startup and record fixtures still construct the original two-field request.
#[cfg(test)]
pub(crate) struct GetParams {
    pub id: String,
    pub typed: bool,
}

#[cfg(test)]
impl From<GetParams> for ScopedGetParams {
    fn from(params: GetParams) -> Self {
        Self {
            id: params.id,
            typed: params.typed,
            scope: None,
        }
    }
}

#[derive(Clone)]
struct StoreHandle {
    name: String,
    path: String,
    store: Arc<Mutex<MemoryStore>>,
    readers: Option<ReadOnlyStorePool>,
}

impl StoreHandle {
    fn new(name: String, path: String, store: MemoryStore) -> Self {
        let readers = if path != crate::config::IN_MEMORY
            && !path.is_empty()
            && std::path::Path::new(&path).exists()
        {
            ReadOnlyStorePool::from_writer(&store, &path, 4).ok()
        } else {
            None
        };
        Self {
            name,
            path,
            store: Arc::new(Mutex::new(store)),
            readers,
        }
    }

    fn read<T>(
        &self,
        work: impl FnOnce(&MemoryStore) -> Result<T, MemoryError>,
    ) -> Result<T, String> {
        if let Some(readers) = &self.readers {
            let reader = readers.checkout().map_err(|e| e.to_string())?;
            work(&reader)
        } else {
            let store = self.store.lock().map_err(|_| "store lock poisoned")?;
            work(&store)
        }
        .map_err(|e| e.to_string())
    }
}

#[derive(Clone)]
struct StoreSet {
    global: StoreHandle,
    attached: Vec<StoreHandle>,
}

impl StoreSet {
    fn new(
        global: MemoryStore,
        global_path: String,
        attached: Vec<(String, String, MemoryStore)>,
    ) -> Self {
        let global = StoreHandle::new("global".into(), global_path, global);
        let mut unique: Vec<StoreHandle> = Vec::new();
        for (name, path, store) in attached {
            if global
                .store
                .lock()
                .unwrap()
                .shares_physical_database(&store)
                || unique.iter().any(|existing| {
                    existing
                        .store
                        .lock()
                        .unwrap()
                        .shares_physical_database(&store)
                })
            {
                eprintln!("[portable] ignoring duplicate physical database attachment '{name}'");
                continue;
            }
            unique.push(StoreHandle::new(name, path, store));
        }
        Self {
            global,
            attached: unique,
        }
    }

    fn all(&self) -> impl Iterator<Item = &StoreHandle> {
        std::iter::once(&self.global).chain(self.attached.iter())
    }

    #[cfg(test)]
    fn project(&self) -> Option<&StoreHandle> {
        self.attached.iter().find(|store| store.name == "project")
    }
}

/// An omitted selector defaults to project for saves and all stores for searches.
fn validated_scope(scope: Option<&str>) -> Result<Option<&str>, String> {
    let Some(scope) = scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if scope.eq_ignore_ascii_case("project") || scope.eq_ignore_ascii_case("global") {
        Ok(Some(scope))
    } else {
        Err(format!(
            "scope '{scope}' is not available in this profile (use global or project)"
        ))
    }
}

/// Run synchronous store work on tokio's blocking pool (audit B6).
///
/// Every store call is blocking SQLite work behind a `std::sync::Mutex`; run
/// inline in an `async fn` it pinned an executor worker for the whole search
/// (including the `record_access` write transaction) and a concurrent call
/// pinned a second worker waiting on the mutex. A panic inside `work` is
/// re-raised unchanged; a task cancelled by runtime shutdown is a typed `Err`.
async fn run_store_work<T, F>(work: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(join_error) if join_error.is_panic() => {
            std::panic::resume_unwind(join_error.into_panic())
        }
        Err(join_error) => Err(format!("store task did not complete: {join_error}")),
    }
}

/// The per-store copy of the merged search's options. `SearchOptions` is not
/// `Clone`; every field the tool sets is copied and the rest (including the
/// default `record_access = true`) come from `Default`, exactly as the
/// previous inline literal did.
fn per_store_search_options(options: &SearchOptions) -> SearchOptions {
    SearchOptions {
        weights: options.weights.clone(),
        top_k: options.top_k,
        path_prefix: options.path_prefix.clone(),
        domain: options.domain.clone(),
        domains: options.domains.clone(),
        query_vec: options.query_vec.clone(),
        include_archived: options.include_archived,
        include_test: options.include_test,
        candidates_per_channel: options.candidates_per_channel,
        mmr_threshold: options.mmr_threshold,
        graph_expand_hops: options.graph_expand_hops,
        graph_relation_filter: options.graph_relation_filter.clone(),
        as_of: options.as_of.clone(),
        decay_policy: options.decay_policy.clone(),
        ..Default::default()
    }
}

/// The rmcp service. Owns the kernel store behind a mutex (rusqlite `Connection`
/// is `Send` but not `Sync`) plus the injected #791 decay policy. All store
/// work runs synchronously on the blocking pool via [`run_store_work`] and
/// never awaits while the lock is held.
#[derive(Clone)]
pub struct PortableServer {
    pub(crate) host: HostPolicy,
    #[cfg(feature = "remote-retrieval")]
    pub(crate) retrieval: portable_kernel::retrieval::RetrievalService,
    stores: StoreSet,
    decay_policy: Option<Arc<dyn DecayPolicy>>,
    decay_policy_name: String,
    db_path: String,
    typed_records_enabled: bool,
    typed_writer: Option<RecordWriter>,
}

// A single #[tool_router] block covers this whole tool surface (no
// multi-router combination like tachi-server's per-facade routers), so
// #[tool_handler] below uses its default `Self::tool_router()` expression
// instead of a stored field.
#[tool_router]
impl PortableServer {
    pub fn new(
        store: MemoryStore,
        attached_stores: Vec<(String, String, MemoryStore)>,
        decay_policy: Option<Arc<dyn DecayPolicy>>,
        decay_policy_name: String,
        db_path: String,
    ) -> Self {
        Self {
            #[cfg(feature = "remote-retrieval")]
            retrieval: Default::default(),
            host: Default::default(),
            stores: StoreSet::new(store, db_path.clone(), attached_stores),
            decay_policy,
            decay_policy_name,
            db_path,
            typed_records_enabled: false,
            typed_writer: None,
        }
    }

    fn single_store(&self, scope: Option<&str>) -> Result<&StoreHandle, String> {
        if self.stores.attached.is_empty() {
            validated_scope(scope)?;
            return Ok(&self.stores.global);
        }
        match scope.map(str::trim).filter(|name| !name.is_empty()) {
            None => Err("explicit scope required with multiple stores".into()),
            Some(name) => {
                let mut matches = self
                    .stores
                    .all()
                    .filter(|s| s.name.eq_ignore_ascii_case(name));
                match (matches.next(), matches.next()) {
                    (Some(store), None) => Ok(store),
                    _ => Err("scope must identify one attached store".into()),
                }
            }
        }
    }

    async fn lifecycle(
        &self,
        p: LifecycleParams,
        action: LifecycleAction,
    ) -> Result<String, String> {
        if action == LifecycleAction::Delete && !self.host.allow_delete {
            return Err("Forbidden: deletion disabled".into());
        }
        let target = self.single_store(p.scope.as_deref())?;
        let store = target.store.clone();
        let domains = self.host.filter(p.domain, None)?;
        let result = run_store_work(move || {
            let mut db = store.lock().map_err(|_| "store lock poisoned")?;
            db.apply_lifecycle_scoped(&p.id, action, &domains, p.expected_revision)
                .map_err(|e| e.to_string())
        })
        .await?;
        Ok(json!({"scope":target.name,"result":result}).to_string())
    }
    #[tool(description = "Archive a memory in one store.")]
    pub async fn memory_archive(
        &self,
        Parameters(p): Parameters<LifecycleParams>,
    ) -> Result<String, String> {
        self.lifecycle(p, LifecycleAction::Archive).await
    }
    #[tool(description = "Restore an archived memory in one store.")]
    pub async fn memory_restore(
        &self,
        Parameters(p): Parameters<LifecycleParams>,
    ) -> Result<String, String> {
        self.lifecycle(p, LifecycleAction::Restore).await
    }
    #[tool(description = "Permanently delete a memory when enabled by the host.")]
    pub async fn memory_delete(
        &self,
        Parameters(p): Parameters<LifecycleParams>,
    ) -> Result<String, String> {
        self.lifecycle(p, LifecycleAction::Delete).await
    }

    #[tool(description = "Read embedding coverage in one store.")]
    pub async fn memory_embedding_status(
        &self,
        Parameters(p): Parameters<EmbeddingParams>,
    ) -> Result<String, String> {
        let store = self.single_store(p.scope.as_deref())?.store.clone();
        let domains = self.host.filter(p.domain, p.domains)?;
        #[cfg(feature = "remote-retrieval")]
        let service = self.retrieval.clone();
        run_store_work(move || {
            #[cfg(feature = "remote-retrieval")]
            {
                let status = service.status_scoped(&store, false, &domains).map_err(|e| e.to_string())?;
                serde_json::to_string(&status).map_err(|e| e.to_string())
            }
            #[cfg(not(feature = "remote-retrieval"))]
            {
                let counts = store.lock().map_err(|_| "store lock poisoned")?
                    .vector_backfill_counts_scoped(Default::default(), &domains).map_err(|e| e.to_string())?;
                Ok(json!({"mode":"offline","spec":null,"eligible":counts.total,"pending":counts.pending,"mismatched_generation":0}).to_string())
            }
        }).await
    }

    #[tool(description = "Backfill missing embeddings in one store. Defaults to dry run.")]
    pub async fn memory_backfill(
        &self,
        Parameters(p): Parameters<BackfillParams>,
    ) -> Result<String, String> {
        let dry = p.dry_run.unwrap_or(true);
        #[cfg(not(feature = "remote-retrieval"))]
        {
            if !dry {
                return Err("offline: embedding unavailable".into());
            }
            self.memory_embedding_status(Parameters(p.selection)).await
        }
        #[cfg(feature = "remote-retrieval")]
        {
            let store = self
                .single_store(p.selection.scope.as_deref())?
                .store
                .clone();
            let domains = self.host.filter(p.selection.domain, p.selection.domains)?;
            let service = self.retrieval.clone();
            let runtime = tokio::runtime::Handle::current();
            run_store_work(move || {
                let report = runtime
                    .block_on(service.backfill(
                        &store,
                        portable_kernel::retrieval::BackfillRequest {
                            domains,
                            dry_run: dry,
                            reembed_mismatched: p.reembed_mismatched.unwrap_or_default(),
                            ..Default::default()
                        },
                    ))
                    .map_err(|e| e.to_string())?;
                serde_json::to_string(&report).map_err(|e| e.to_string())
            })
            .await
        }
    }

    /// The caller is the embedding host, never a request deserializer.
    pub fn with_typed_writer(mut self, writer: RecordWriter) -> Self {
        self.typed_records_enabled = true;
        self.typed_writer = Some(writer);
        self
    }

    /// HTTP has no authenticated per-caller typed capability. Reads remain
    /// available only if the host already configured typed records explicitly.
    pub fn without_typed_writer(mut self) -> Self {
        self.typed_writer = None;
        self
    }

    #[tool(
        description = "Save an ordinary note (text required). Reusing an active id replaces ordinary fields. For partial CAS updates use hapi_memory or tachi_memory with action=update and expected_revision. Also accepts an immutable typed_record (trusted private-stdio startup configuration required). Typed writes use only configured global storage, accept no ordinary fields/scope, and corrections supply predecessor. External links validate shape, not external truth."
    )]
    pub async fn save(&self, Parameters(params): Parameters<SaveParams>) -> Result<String, String> {
        if params.id.as_deref().is_some_and(|raw| raw.trim() != raw) {
            return Err("id must not have leading or trailing whitespace".into());
        }
        let allowed = self.host.allowed.clone();
        let multi_store = !self.stores.attached.is_empty();
        let save_receipt = |target: &StoreHandle, mut receipt: serde_json::Value| {
            if multi_store {
                receipt["store"] = json!(target.name);
            }
            receipt.to_string()
        };
        let domain = match params.domain.clone() {
            Some(raw) => Some(self.host.resolve(raw)?),
            None if allowed.allows(None) => None,
            None => return Err("Forbidden domain".into()),
        };
        if params.typed_record.is_some() {
            params.require_typed_only()?;
            let writer = self.typed_writer.clone().ok_or_else(|| {
                "typed writes require a trusted private-stdio startup grant; HTTP typed writes are disabled".to_string()
            })?;
            let input = serde_json::from_value(params.typed_record.expect("checked typed input"))
                .map_err(|error| format!("invalid typed record input: {error}"))?;
            let store = Arc::clone(&self.stores.global.store);
            let written = run_store_work(move || {
                store
                    .lock()
                    .map_err(|_| "store lock poisoned".to_string())?
                    .append_typed_record(&writer, &input, params.predecessor.as_deref())
                    .map_err(|error| error.to_string())
            })
            .await?;
            return Ok(save_receipt(
                &self.stores.global,
                json!({
                    "id":written.record.id, "saved":true, "persisted":true,
                    "typed_record":written.record, "prior_idempotent":written.prior_idempotent,
                    "receipt":written.receipt,
                }),
            ));
        }
        if params.predecessor.is_some() {
            return Err(
                "predecessor requires typed_record; ordinary notes remain mutable".to_string(),
            );
        }
        let text = params
            .text
            .ok_or_else(|| "ordinary save requires text".to_string())?;
        let scope = validated_scope(params.scope.as_deref())?;
        let explicit_id = params.id.filter(|s| !s.is_empty());
        let check_global = (multi_store && scope.is_none() && explicit_id.is_some())
            .then(|| self.stores.global.clone());
        let scope = scope.unwrap_or("project");
        let target = self.single_store(Some(scope))?;
        let id = explicit_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let now = jiff::Timestamp::now().to_string();

        let mut entry = MemoryEntry {
            id,
            path: params.path.unwrap_or_else(|| "/notes".to_string()),
            summary: params.summary.unwrap_or_default(),
            text,
            importance: params.importance.unwrap_or(0.6).clamp(0.0, 1.0),
            timestamp: now.clone(),
            valid_from: now,
            valid_until: None,
            category: params.category.unwrap_or_else(|| "fact".to_string()),
            topic: String::new(),
            keywords: params.keywords.unwrap_or_default(),
            persons: Vec::new(),
            entities: params.entities.unwrap_or_default(),
            location: String::new(),
            source: "portable-server".to_string(),
            scope: scope.to_owned(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            vector: None,
            retention_policy: params.retention_policy,
            domain,
            metadata: params.metadata.unwrap_or(serde_json::Value::Null),
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        };
        entry.fold_persons_into_entities();

        let store = Arc::clone(&target.store);
        #[cfg(feature = "remote-retrieval")]
        let retrieval = self.retrieval.clone();
        let saved = run_store_work(move || {
            let global_exists = match check_global {
                Some(global) => global.read(|db| db.get_with_options(&entry.id, true))?.is_some(),
                None => false,
            };
            let mut store = store.lock().map_err(|_| "store lock poisoned")?;
            let id = &entry.id;
            let shadow_err = global_exists.then(|| {
                format!("id '{id}' already exists in global store; pass scope='global' to overwrite or scope='project' to create a separate project note")
            });
            #[cfg(feature = "remote-retrieval")]
            let summary_first = retrieval.input.summary_first;
            #[cfg(not(feature = "remote-retrieval"))]
            let summary_first = false;
            let existed = store
                .upsert_portable_note_for_embedding(
                    &entry,
                    &allowed,
                    summary_first,
                    shadow_err.as_deref(),
                )
                .map_err(|e| e.to_string())?;
            #[cfg(feature = "remote-retrieval")]
            let snapshot = retrieval.saved_document_scoped(&store, id, &allowed);
            Ok((
                existed,
                entry,
                #[cfg(feature = "remote-retrieval")]
                snapshot,
            ))
        })
        .await?;
        #[cfg(feature = "remote-retrieval")]
        self.embed_after_write(target, saved.2.ok()).await;
        let (existed, entry) = (saved.0, saved.1);
        let receipt = json!({
            "id": entry.id,
            "path": entry.path,
            "saved": true,
            "persisted": true,
            "operation": if existed { "updated" } else { "created" },
            "idempotency_key": entry.metadata.get("idempotency_key").cloned().unwrap_or(serde_json::Value::Null),
        });
        Ok(save_receipt(target, receipt))
    }

    #[cfg(feature = "remote-retrieval")]
    async fn embed_after_write(
        &self,
        target: &StoreHandle,
        snapshot: Option<portable_kernel::retrieval::SavedDocument>,
    ) {
        let Some(snapshot) = snapshot else { return };
        // Enrichment failure must never turn a committed note write into an error.
        if let Ok(write) = self.retrieval.embed_saved(snapshot).await {
            let store = target.store.clone();
            let _ = run_store_work(move || {
                let mut store = store.lock().map_err(|_| "store lock poisoned")?;
                Ok(write.commit(&mut store))
            })
            .await;
        }
    }

    async fn update(&self, params: UpdateParams) -> Result<String, String> {
        let target = self.single_store(params.scope.as_deref())?;
        let allowed = self.host.filter(params.domain, params.domains)?;
        let store = target.store.clone();
        #[cfg(feature = "remote-retrieval")]
        let retrieval = self.retrieval.clone();
        let saved = run_store_work(move || {
            let mut store = store.lock().map_err(|_| "store lock poisoned")?;
            #[cfg(feature = "remote-retrieval")]
            let embed = params.patch.text.is_some() || params.patch.summary.is_some();
            let updated = store
                .update_ordinary_memory_scoped(
                    &params.id,
                    params.expected_revision,
                    &allowed,
                    params.patch,
                )
                .map_err(|e| e.to_string())?;
            Ok((
                updated,
                #[cfg(feature = "remote-retrieval")]
                embed
                    .then(|| {
                        retrieval
                            .saved_document_scoped(&store, &params.id, &allowed)
                            .ok()
                    })
                    .flatten(),
            ))
        })
        .await?;
        #[cfg(feature = "remote-retrieval")]
        self.embed_after_write(target, saved.1).await;
        let updated = saved.0;
        Ok(
            json!({"id":updated.id, "path":updated.path, "updated":true, "persisted":true,
            "operation":"updated", "revision":updated.revision})
            .to_string(),
        )
    }

    #[tool(
        description = "Hybrid search over the kernel store (text + FTS + optional vector). Returns ranked results with scores. The configured decay policy (#791 hook) is applied."
    )]
    pub async fn search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<String, String> {
        let handles = match validated_scope(params.scope.as_deref())? {
            Some(scope) => vec![self.single_store(Some(scope))?.clone()],
            None => self.stores.all().cloned().collect(),
        };
        let names: Vec<_> = handles.iter().map(|handle| handle.name.clone()).collect();
        let top_k = normalized_top_k(params.top_k);
        let path_prefix = params.resolved_path_prefix();
        let query = params.query_with_context_symbols();
        let mut options = SearchOptions {
            top_k,
            path_prefix,
            domains: Some(self.host.filter(params.domain, params.domains)?),
            query_vec: params.query_vec,
            include_archived: params.include_archived,
            include_test: params.include_test,
            candidates_per_channel: normalized_candidates_per_channel(
                params.candidates_per_channel,
                top_k,
            ),
            mmr_threshold: params.mmr_threshold,
            graph_expand_hops: params.graph_expand_hops.unwrap_or(0).min(2),
            graph_relation_filter: params.graph_relation_filter,
            as_of: params.as_of,
            decay_policy: self.decay_policy.clone(),
            ..Default::default()
        };
        if let Some(weights) = params.weights {
            options.weights = weights.apply_to(options.weights);
        }
        #[cfg(feature = "remote-retrieval")]
        let rerank_query = {
            self.retrieval
                .prepare_query(&query, &mut options)
                .await
                .map_err(|e| e.to_string())?;
            query.clone()
        };
        // Release each reader before reranking. Only merged winners count as displays.
        let (mut results, plans) = run_store_work(move || {
            let mut ranked = Vec::new();
            let mut plans = Vec::new();
            let merge = handles.len() > 1;
            for (store_index, handle) in handles.into_iter().enumerate() {
                let (store_results, plan) = handle.read(|store| {
                    store.search_prepare_access(&query, Some(per_store_search_options(&options)))
                })?;
                for (rank, result) in store_results.into_iter().enumerate() {
                    // Scores from different stores can reflect different available channels.
                    let rrf = if merge {
                        1.0 / (60.0 + (rank + 1) as f64)
                    } else {
                        0.0
                    };
                    ranked.push((rrf, store_index, result));
                }
                plans.push((handle.store, plan));
            }
            ranked.sort_by(|a, b| {
                b.0.total_cmp(&a.0)
                    .then_with(|| b.2.score.final_score.total_cmp(&a.2.score.final_score))
            });
            let results = ranked
                .into_iter()
                .map(|(_, index, hit)| (index, hit))
                .collect::<Vec<_>>();
            Ok((results, plans))
        })
        .await?;

        #[cfg(feature = "remote-retrieval")]
        self.retrieval
            .rerank(&rerank_query, &mut results, top_k)
            .await;
        results.truncate(top_k);

        let results = run_store_work(move || {
            for (store_index, (store, plan)) in plans.into_iter().enumerate() {
                let recorded = store
                    .lock()
                    .map_err(|_| "store lock poisoned".to_string())
                    .and_then(|store| {
                        store
                            .finalize_search_access(
                                plan,
                                results
                                    .iter_mut()
                                    .filter(|(source, _)| *source == store_index)
                                    .map(|(_, result)| result),
                            )
                            .map_err(|e| e.to_string())
                    });
                if let Err(e) = recorded {
                    eprintln!("[portable-server] best-effort access recording skipped: {e}");
                }
            }
            Ok(results)
        })
        .await?;
        #[derive(serde::Serialize)]
        struct Hit<'a> {
            #[serde(flatten)]
            result: portable_kernel::SearchResult,
            #[serde(skip_serializing_if = "Option::is_none")]
            store: Option<&'a str>,
        }
        let multi_store = !self.stores.attached.is_empty();
        let results = results
            .into_iter()
            .map(|(index, result)| Hit {
                result,
                store: multi_store.then_some(names[index].as_str()),
            })
            .collect::<Vec<_>>();
        serde_json::to_string(&results).map_err(|e| e.to_string())
    }

    #[tool(
        name = "get",
        description = "Fetch an ordinary note by id, or use typed=true for an immutable record in the explicitly configured global typed store. Returns null when not found."
    )]
    async fn get_tool(
        &self,
        Parameters(params): Parameters<ScopedGetParams>,
    ) -> Result<String, String> {
        self.get(Parameters(params)).await
    }

    pub async fn get(
        &self,
        Parameters(params): Parameters<impl Into<ScopedGetParams>>,
    ) -> Result<String, String> {
        let params = params.into();
        let target = params
            .scope
            .as_deref()
            .map(str::trim)
            .filter(|scope| !scope.is_empty())
            .map(|scope| self.single_store(Some(scope)))
            .transpose()?;
        let allowed = self.host.allowed.clone();
        if params.typed {
            if target.is_some_and(|store| !store.name.eq_ignore_ascii_case("global")) {
                return Err("typed records are stored only in the global store".into());
            }
            if !allowed.allows(None) {
                return Err("Forbidden domain".into());
            }
            if !self.typed_records_enabled {
                return Err(
                    "typed records are disabled; require trusted startup configuration".to_string(),
                );
            }
            let handle = target.unwrap_or(&self.stores.global).clone();
            let record =
                run_store_work(move || handle.read(|store| store.get_typed_record(&params.id)))
                    .await?;
            return serde_json::to_string(&record).map_err(|error| error.to_string());
        }
        let stores = match target {
            Some(store) => vec![store.clone()],
            None => self.stores.all().cloned().collect(),
        };
        let found = run_store_work(move || {
            for handle in stores {
                if let Some(entry) = handle.read(|store| store.get(&params.id))? {
                    if allowed.allows(entry.domain.as_deref()) {
                        return Ok(Some(entry));
                    }
                }
            }
            Ok(None)
        })
        .await?;
        serde_json::to_string(&found).map_err(|e| e.to_string())
    }

    /// Blocking reachability probe for every store, using a reader when available.
    pub fn health_ok(&self) -> bool {
        self.stores
            .all()
            .all(|handle| handle.read(MemoryStore::probe_readable).is_ok())
    }

    /// Keep SQLite work and any checkout wait off the async executor.
    pub async fn health_ok_off_executor(&self) -> bool {
        let server = self.clone();
        run_store_work(move || Ok(server.health_ok()))
            .await
            .unwrap_or(false)
    }

    #[tool(
        description = "Report portable-server runtime status: db path, entry count, vector availability, active decay policy, and the exposed tool set."
    )]
    pub async fn status(
        &self,
        Parameters(_params): Parameters<StatusParams>,
    ) -> Result<String, String> {
        let allowed = self.host.allowed.clone();
        let database_status = move |handle: &StoreHandle| -> Result<serde_json::Value, String> {
            handle.read(|store| {
                let entry_count = store.memory_count_scoped(true, &allowed)?;
                Ok(json!({
                    "name": handle.name,
                    "path": handle.path,
                    "entry_count": entry_count,
                    "vec_available": store.vec_available,
                }))
            })
        };
        let stores = self.stores.clone();
        let (global, project, attached) = run_store_work(move || {
            let global = database_status(&stores.global)?;
            let attached = stores
                .attached
                .iter()
                .map(database_status)
                .collect::<Result<Vec<_>, _>>()?;
            let project = attached
                .iter()
                .find(|database| database["name"] == "project")
                .cloned();
            Ok((global, project, attached))
        })
        .await?;
        Ok(json!({
            "profile": "portable",
            "runtime": { "name": "tachi", "profile": "portable" },
            "db_path": self.db_path,
            "entry_count": global["entry_count"],
            "vec_available": global["vec_available"],
            "decay_policy": self.decay_policy_name,
            "typed_records": { "enabled":self.typed_records_enabled, "writes_enabled":self.typed_writer.is_some(), "store":"global" },
            "databases": { "global": global, "project": project, "attached": attached },
            "tools": ["save", "search", "get", "status", "hapi_memory", "hapi_save", "hapi_search", "hapi_runtime", "tachi_memory", "tachi_save", "tachi_search", "runtime_info"],
        })
        .to_string())
    }

    #[tool(description = "Quant-compatible alias for save.")]
    pub async fn hapi_save(
        &self,
        Parameters(params): Parameters<SaveParams>,
    ) -> Result<String, String> {
        self.save(Parameters(params)).await
    }

    #[tool(description = "Quant-compatible alias for search.")]
    pub async fn hapi_search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<String, String> {
        self.search(Parameters(params)).await
    }

    #[tool(
        description = "Quant-compatible memory facade. Supports action=save, action=update (ordinary note, id and expected_revision required), action=search, and action=recall_context in the portable profile."
    )]
    pub async fn hapi_memory(
        &self,
        Parameters(params): Parameters<MemoryActionParams>,
    ) -> Result<String, String> {
        if (params.typed_record.is_some() || params.predecessor.is_some())
            && !params.action.trim().eq_ignore_ascii_case("save")
        {
            return Err(
                "typed_record and predecessor are available only with action=save".to_string(),
            );
        }
        match params.action.trim().to_ascii_lowercase().as_str() {
            "save" => self.save(Parameters(params.save_params()?)).await,
            "update" => self.update(params.update_params()?).await,
            "search" | "recall_context" => self.search(Parameters(params.search_params()?)).await,
            action => Err(format!(
                "action '{action}' is not available in this profile"
            )),
        }
    }

    #[tool(description = "Quant-compatible runtime status alias.")]
    pub async fn hapi_runtime(
        &self,
        Parameters(params): Parameters<StatusParams>,
    ) -> Result<String, String> {
        self.status(Parameters(params)).await
    }

    #[tool(description = "Legacy Tachi alias for the portable memory facade.")]
    pub async fn tachi_memory(
        &self,
        Parameters(params): Parameters<MemoryActionParams>,
    ) -> Result<String, String> {
        self.hapi_memory(Parameters(params)).await
    }

    #[tool(description = "Legacy Tachi alias for save.")]
    pub async fn tachi_save(
        &self,
        Parameters(params): Parameters<SaveParams>,
    ) -> Result<String, String> {
        self.save(Parameters(params)).await
    }

    #[tool(description = "Legacy Tachi alias for search.")]
    pub async fn tachi_search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<String, String> {
        self.search(Parameters(params)).await
    }

    #[tool(description = "Legacy runtime status alias used by downstream session validation.")]
    pub async fn runtime_info(
        &self,
        Parameters(params): Parameters<StatusParams>,
    ) -> Result<String, String> {
        self.status(Parameters(params)).await
    }
}

/// Inline client context cannot borrow a previously initialized legacy session.
/// Reject partial or malformed context too, while retaining ordinary legacy metadata.
fn require_legacy_session(meta: &rmcp::model::RequestMetaObject) -> Result<(), rmcp::ErrorData> {
    if [
        "io.modelcontextprotocol/protocolVersion",
        "io.modelcontextprotocol/clientCapabilities",
        "io.modelcontextprotocol/clientInfo",
    ]
    .iter()
    .any(|key| meta.0.contains_key(*key))
    {
        return Err(rmcp::ErrorData::invalid_request(
            "legacy MCP initialize session required; inline requests are disabled",
            None,
        ));
    }
    Ok(())
}

#[tool_handler]
impl ServerHandler for PortableServer {
    fn supported_protocol_versions(
        &self,
    ) -> std::borrow::Cow<'static, [rmcp::model::ProtocolVersion]> {
        // Keep the portable endpoint on the same legacy protocol era as Tachi.
        // Modern protocol support is a separate, explicitly validated adapter.
        std::borrow::Cow::Borrowed(rmcp::model::ProtocolVersion::known_up_to(
            &rmcp::model::ProtocolVersion::V_2025_11_25,
        ))
    }

    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, rmcp::ErrorData> {
        if request.protocol_version >= rmcp::model::ProtocolVersion::V_2026_07_28 {
            return Err(rmcp::ErrorData::unsupported_protocol_version(
                request.protocol_version,
                rmcp::model::ProtocolVersion::known_up_to(
                    &rmcp::model::ProtocolVersion::V_2025_11_25,
                ),
            ));
        }
        let info = self.negotiate_initialize(&request)?;
        context.peer.set_peer_info(request);
        Ok(info)
    }

    async fn discover(
        &self,
        _context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::DiscoverResult, rmcp::ErrorData> {
        Err(rmcp::ErrorData::method_not_found::<
            rmcp::model::DiscoverRequestMethod,
        >())
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        Ok(rmcp::model::ListToolsResult {
            tools: Self::tool_router().list_all(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        Self::tool_router().call(call).await
    }

    // Preserve the SDK's legacy empty results while closing its inline defaults.
    async fn complete(
        &self,
        _request: rmcp::model::CompleteRequestParams,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::CompleteResult, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        Ok(Default::default())
    }

    async fn list_prompts(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::ListPromptsResult, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        Ok(Default::default())
    }

    async fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::ListResourcesResult, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        Ok(Default::default())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> Result<rmcp::model::ListResourceTemplatesResult, rmcp::ErrorData> {
        require_legacy_session(&context.meta)?;
        Ok(Default::default())
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Portable memory kernel (tachi #924): save/search/get/status plus Quant-compatible aliases. \
             Operator surfaces (dispatch, hub, foundry, vault, PR lifecycle) are \
             not available in this profile.",
        )
    }
}

#[cfg(test)]
mod tests {
    mod mcp_golden;
    mod protocol_boundaries;
    #[cfg(feature = "remote-retrieval")]
    mod remote_retrieval;
    mod typed_records;

    use super::*;

    fn boot(policy: Option<Arc<dyn DecayPolicy>>, name: &str) -> PortableServer {
        let store = MemoryStore::open_in_memory().expect("open_in_memory");
        PortableServer::new(
            store,
            Vec::new(),
            policy,
            name.to_string(),
            ":memory:".to_string(),
        )
    }

    fn save_params(text: &str, path: &str) -> SaveParams {
        SaveParams {
            text: Some(text.to_string()),
            id: None,
            summary: None,
            path: Some(path.to_string()),
            category: None,
            scope: None,
            domain: None,
            retention_policy: None,
            importance: Some(0.7),
            keywords: Some(vec!["portable".to_string()]),
            ..Default::default()
        }
    }

    /// Boot the rmcp service object in-process, save an entry, then prove
    /// search + get round-trip it back. This is the #924 smoke: the stripped
    /// server serves the memory kernel with no operator surface present.

    #[tokio::test]
    async fn domain_policy_covers_aliases_overwrites_reads_and_maintenance() {
        let mut server = boot(None, "default");
        for name in ["ani", "global", "rei", "untagged"] {
            let mut p = save_params(&format!("citrine {name}"), "/notes");
            p.id = Some(name.into());
            p.domain = (name != "untagged").then(|| name.into());
            server.save(Parameters(p)).await.unwrap();
        }
        let search = |domains| SearchParams {
            query: "citrine".into(),
            domains: Some(domains),
            ..Default::default()
        };
        assert!(server
            .search(Parameters(search(vec!["agent".into()])))
            .await
            .is_err());
        server.host =
            crate::config::Config::parse(["--allowed-domains".into(), "ani,global".into()], |k| {
                (k == "PORTABLE_AGENT_DOMAIN").then(|| "ani".into())
            })
            .unwrap()
            .host;
        for params in [
            search(vec![]),
            search(vec!["ani".into(), "rei".into()]),
            SearchParams {
                domain: Some("ani".into()),
                ..search(vec!["ani".into()])
            },
        ] {
            assert!(server.search(Parameters(params)).await.is_err());
        }
        let params = search(vec!["agent".into(), "ani".into(), "global".into()]);
        assert_eq!(
            server.host.filter(None, params.domains.clone()).unwrap(),
            DomainFilter::AnyOf(vec!["ani".into(), "global".into()])
        );
        for p in [
            params,
            SearchParams {
                query: "citrine".into(),
                ..Default::default()
            },
        ] {
            let hits = server.search(Parameters(p)).await.unwrap();
            let rows: Vec<serde_json::Value> = serde_json::from_str(&hits).unwrap();
            let mut ids = rows
                .iter()
                .map(|r| r["entry"]["id"].as_str().unwrap())
                .collect::<Vec<_>>();
            ids.sort();
            assert_eq!(ids, ["ani", "global"]);
        }
        let mut overwrite = save_params("stolen", "/notes");
        overwrite.id = Some("rei".into());
        overwrite.domain = Some("ani".into());
        assert!(server.save(Parameters(overwrite)).await.is_err());
        assert_eq!(
            server
                .get(Parameters(GetParams {
                    id: "rei".into(),
                    typed: false
                }))
                .await
                .unwrap(),
            "null"
        );
        let blocked = server
            .memory_archive(Parameters(
                serde_json::from_value(json!({"id":"rei"})).unwrap(),
            ))
            .await
            .unwrap();
        assert!(blocked.contains("Forbidden"));
        let counts = server
            .memory_backfill(Parameters(
                serde_json::from_value(json!({"domains":["agent"]})).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&counts).unwrap()["eligible"],
            1
        );
        let status = server.status(Parameters(StatusParams {})).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&status).unwrap()["entry_count"],
            2
        );
    }

    #[tokio::test]
    async fn save_rejects_padded_ids_but_get_keeps_historical_raw_ids() {
        let server = boot(None, "default");
        let raw: MemoryEntry = serde_json::from_value(json!({
            "id":" old ", "text":"historical", "timestamp":"2026-01-01T00:00:00Z"
        }))
        .unwrap();
        server
            .stores
            .global
            .store
            .lock()
            .unwrap()
            .upsert(&raw)
            .unwrap();
        for id in [" old", "old ", " old ", " \t"] {
            let mut params = save_params("replacement", "/notes");
            params.id = Some(id.into());
            assert_eq!(
                server.save(Parameters(params)).await.unwrap_err(),
                "id must not have leading or trailing whitespace"
            );
        }
        let got = server
            .get(Parameters(ScopedGetParams {
                id: raw.id,
                scope: None,
                typed: false,
            }))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&got).unwrap()["text"],
            "historical"
        );
        for id in [None, Some(String::new())] {
            let mut params = save_params("new", "/notes");
            params.id = id;
            let receipt = server.save(Parameters(params)).await.unwrap();
            let saved: serde_json::Value = serde_json::from_str(&receipt).unwrap();
            assert_eq!(
                uuid::Uuid::parse_str(saved["id"].as_str().unwrap())
                    .unwrap()
                    .get_version_num(),
                4
            );
        }
    }

    #[tokio::test]
    async fn update_ordinary_memory_is_scoped_revision_checked_and_rejects_typed_payloads() {
        let mut server = boot(None, "default");
        let mut note = save_params("original", "/notes");
        note.id = Some("cas".into());
        note.domain = Some("blue".into());
        note.retention_policy = Some("durable".into());
        server.save(Parameters(note)).await.unwrap();
        let request = json!({"action":"update","id":"cas","expected_revision":1,"text":"edited","retention_policy":null});
        for invalid in [
            json!({"action":"update","id":"cas","expected_revision":1}),
            json!({"action":"update","id":"cas","text":"invalid"}),
            json!({"action":"update","id":"cas","expected_revision":1,"text":"invalid","typed_record":{}}),
            json!({"action":"update","id":"cas","expected_revision":1,"text":"invalid","predecessor":"old"}),
        ] {
            assert!(server
                .hapi_memory(Parameters(serde_json::from_value(invalid).unwrap()))
                .await
                .is_err());
        }
        server.host.allowed = DomainFilter::One("red".into());
        let update = |revision| {
            let mut params = request.clone();
            params["expected_revision"] = json!(revision);
            Parameters(serde_json::from_value(params).unwrap())
        };
        assert!(server
            .hapi_memory(update(1))
            .await
            .unwrap_err()
            .contains("Forbidden domain"));
        server.host.allowed = DomainFilter::One("blue".into());
        let receipt = server.hapi_memory(update(1)).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&receipt).unwrap(),
            json!({
                "id":"cas","path":"/notes","updated":true,"persisted":true,"operation":"updated","revision":2
            })
        );
        assert!(server
            .tachi_memory(update(1))
            .await
            .unwrap_err()
            .contains("revision conflict"));
        let saved = server
            .stores
            .global
            .read(|db| db.get("cas"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.text, "edited");
        assert_eq!(saved.retention_policy, None);
        server
            .memory_archive(Parameters(
                serde_json::from_value(json!({"id":"cas"})).unwrap(),
            ))
            .await
            .unwrap();
        assert!(server
            .hapi_memory(update(3))
            .await
            .unwrap_err()
            .contains("restore before updating"));
    }

    #[tokio::test]
    async fn single_store_project_scope_preserves_access_and_protects_archived_notes() {
        let mut server = boot(None, "default");
        let mut note = save_params("citrine", "/notes");
        note.id = Some("gem".into());
        note.scope = Some("project".into());
        note.domain = Some("agent".into());
        assert!(server
            .save(Parameters(note.clone()))
            .await
            .unwrap_err()
            .contains("not configured"));
        server.host.agent_domain = Some("blue".into());
        server.host.allowed = DomainFilter::One("blue".into());
        let receipt = server.save(Parameters(note.clone())).await.unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&receipt)
                .unwrap()
                .as_object()
                .unwrap()
                .len(),
            6
        );
        let get = || async {
            let row = server
                .get(Parameters(ScopedGetParams {
                    id: "gem".into(),
                    scope: Some("project".into()),
                    typed: false,
                }))
                .await
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&row).unwrap()
        };
        let search = |scope: &str| {
            server.search(Parameters(SearchParams {
                scope: Some(scope.into()),
                query: "citrine".into(),
                ..Default::default()
            }))
        };
        assert!(search("user").await.is_err());
        search("project").await.unwrap();
        let before = get().await;
        assert_eq!(before["domain"], "blue");
        assert_eq!(before["access_count"], 1);
        note.text = Some("amber".into());
        server.save(Parameters(note.clone())).await.unwrap();
        let after = get().await;
        for field in ["access_count", "scored_count", "last_access"] {
            assert_eq!(after[field], before[field]);
        }
        let update = json!({
            "action":"update", "scope":"project", "id":"gem",
            "expected_revision":after["revision"], "text":"opal"
        });
        server
            .hapi_memory(Parameters(serde_json::from_value(update).unwrap()))
            .await
            .unwrap();
        assert_eq!(get().await["text"], "opal");
        server
            .memory_archive(Parameters(
                serde_json::from_value(json!({"id":"gem","scope":"project"})).unwrap(),
            ))
            .await
            .unwrap();
        assert!(server
            .save(Parameters(note))
            .await
            .unwrap_err()
            .contains("restore it first with memory_restore"));
        assert!(get().await.is_null());
    }

    #[tokio::test]
    async fn cross_store_rank_fusion_preserves_scores_and_promotes_project_leader() {
        let mut global = MemoryStore::open_in_memory().unwrap();
        let mut project = MemoryStore::open_in_memory().unwrap();
        let vector = vec![1.0; 1024];
        for id in ["first", "second", "local"] {
            let mut entry: MemoryEntry = serde_json::from_value(json!({
                "id": id, "text": format!("citrine {id}"), "timestamp":"2026-01-01T00:00:00Z"
            }))
            .unwrap();
            if id == "local" {
                project.upsert(&entry).unwrap();
            } else {
                entry.vector = Some(vector.clone());
                global.upsert(&entry).unwrap();
            }
        }
        let server = PortableServer::new(
            global,
            vec![("project".into(), ":memory:".into(), project)],
            None,
            "default".into(),
            ":memory:".into(),
        );
        let hits = server
            .search(Parameters(SearchParams {
                query: "citrine".into(),
                query_vec: Some(vector),
                top_k: Some(3),
                ..Default::default()
            }))
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&hits).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["store"], "global");
        assert_eq!(rows[1]["store"], "project");
        assert_eq!(rows[2]["store"], "global");
        assert_eq!(rows[1]["score"]["vector"], 0.0);
        assert!(rows[2]["score"]["vector"].as_f64().unwrap() > 0.9);
        assert!(
            rows[1]["score"]["final"].as_f64().unwrap()
                < rows[2]["score"]["final"].as_f64().unwrap()
        );
    }

    #[tokio::test]
    async fn pooled_search_returns_hits_when_writer_is_poisoned() {
        let dir = crate::typed_startup_tests::TestDir::new();
        let arg = format!("--global-db={}", dir.path().join("pool.db").display());
        let config = crate::config::Config::parse([arg], |_| None).unwrap();
        let server = crate::build_server(config).unwrap();
        server
            .save(Parameters(save_params("citrine", "/notes")))
            .await
            .unwrap();
        let writer = server.stores.global.store.clone();
        assert!(std::thread::spawn(move || {
            let _guard = writer.lock().unwrap();
            panic!("poison writer");
        })
        .join()
        .is_err());
        let hits = server
            .search(Parameters(SearchParams {
                query: "citrine".into(),
                ..Default::default()
            }))
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&hits).unwrap();
        assert_eq!(rows[0]["entry"]["text"], "citrine");
    }

    #[tokio::test]
    async fn duplicate_ids_keep_store_identity_and_require_explicit_mutation_scope() {
        let mut server = PortableServer::new(
            MemoryStore::open_in_memory().unwrap(),
            vec![(
                "project".into(),
                "project.db".into(),
                MemoryStore::open_in_memory().unwrap(),
            )],
            None,
            "default".into(),
            "global.db".into(),
        );
        for scope in ["global", "project"] {
            let mut p = save_params(&format!("quartz {scope}"), "/notes");
            p.scope = Some(scope.into());
            p.id = Some("shared".into());
            if scope == "project" {
                for omitted in [None, Some("  ".into())] {
                    let ambiguous = SaveParams {
                        scope: omitted,
                        ..p.clone()
                    };
                    let error = server.save(Parameters(ambiguous)).await.unwrap_err();
                    assert!(error.contains("already exists in global store"));
                }
            }
            let receipt = server.save(Parameters(p)).await.unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&receipt).unwrap()["store"],
                scope
            );
        }
        for (scope, expected) in [
            (None, "global"),
            (Some("  "), "global"),
            (Some("project"), "project"),
        ] {
            let row = server
                .get(Parameters(ScopedGetParams {
                    id: "shared".into(),
                    typed: false,
                    scope: scope.map(str::to_owned),
                }))
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&row).unwrap()["text"],
                format!("quartz {expected}")
            );
        }
        assert_eq!(
            server
                .get(Parameters(ScopedGetParams {
                    id: "shared".into(),
                    typed: true,
                    scope: Some(" project ".into()),
                }))
                .await
                .unwrap_err(),
            "typed records are stored only in the global store"
        );
        let update = MemoryActionParams {
            action: "update".into(),
            id: Some("shared".into()),
            expected_revision: Some(1),
            summary: Some("project only".into()),
            ..Default::default()
        };
        assert!(server
            .hapi_memory(Parameters(update.clone()))
            .await
            .unwrap_err()
            .contains("explicit scope"));
        server
            .hapi_memory(Parameters(MemoryActionParams {
                scope: Some("project".into()),
                ..update
            }))
            .await
            .unwrap();
        assert_eq!(
            server
                .stores
                .project()
                .unwrap()
                .read(|db| db.get("shared"))
                .unwrap()
                .unwrap()
                .summary,
            "project only"
        );
        assert_eq!(
            server
                .stores
                .global
                .read(|db| db.get("shared"))
                .unwrap()
                .unwrap()
                .revision,
            1
        );
        let hits = server
            .search(Parameters(SearchParams {
                query: "quartz".into(),
                ..Default::default()
            }))
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&hits).unwrap();
        assert_eq!(rows.len(), 2);
        for scope in ["global", "project"] {
            assert!(rows
                .iter()
                .any(|r| r["store"] == scope && r["entry"]["id"] == "shared"));
        }
        let global = server
            .search(Parameters(SearchParams {
                query: "quartz".into(),
                scope: Some("global".into()),
                ..Default::default()
            }))
            .await
            .unwrap();
        let project = server
            .hapi_memory(Parameters(MemoryActionParams {
                action: "search".into(),
                query: Some("quartz".into()),
                scope: Some("project".into()),
                ..Default::default()
            }))
            .await
            .unwrap();
        for (hits, scope) in [(global, "global"), (project, "project")] {
            let rows: Vec<serde_json::Value> = serde_json::from_str(&hits).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["store"], scope);
            assert_eq!(rows[0]["entry"]["text"], format!("quartz {scope}"));
        }
        let p = LifecycleParams {
            id: "shared".into(),
            domain: None,
            scope: Some("project".into()),
            expected_revision: None,
        };
        assert!(server
            .memory_delete(Parameters(p.clone()))
            .await
            .unwrap_err()
            .contains("Forbidden"));
        server.host.allow_delete = true;
        for action in [
            LifecycleAction::Archive,
            LifecycleAction::Restore,
            LifecycleAction::Delete,
        ] {
            assert!(server
                .lifecycle(
                    LifecycleParams {
                        scope: None,
                        ..p.clone()
                    },
                    action
                )
                .await
                .is_err());
            assert!(server
                .lifecycle(
                    LifecycleParams {
                        expected_revision: Some(-1),
                        ..p.clone()
                    },
                    action
                )
                .await
                .unwrap()
                .contains("RevisionConflict"));
            assert!(server
                .lifecycle(p.clone(), action)
                .await
                .unwrap()
                .contains("Applied"));
            assert!(server
                .stores
                .global
                .store
                .lock()
                .unwrap()
                .get("shared")
                .unwrap()
                .is_some());
        }
        assert!(server
            .stores
            .project()
            .unwrap()
            .store
            .lock()
            .unwrap()
            .get_with_options("shared", true)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn boot_save_search_round_trip() {
        let server = boot(None, "default");

        let saved = server
            .save(Parameters(save_params(
                "portable kernel round trip fact about trading decay",
                "/trading/notes",
            )))
            .await
            .expect("save");
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("save json");
        assert_eq!(saved["saved"], serde_json::json!(true));
        let id = saved["id"].as_str().expect("id").to_string();

        // search finds it
        let hits = server
            .search(Parameters(SearchParams {
                query: "trading decay fact".to_string(),
                top_k: Some(5),
                path: None,
                ..Default::default()
            }))
            .await
            .expect("search");
        let hits: serde_json::Value = serde_json::from_str(&hits).expect("search json");
        let arr = hits.as_array().expect("search returns array");
        assert!(
            !arr.is_empty(),
            "search should return the saved entry, got {hits}"
        );

        // get by id round-trips the exact entry
        let got = server
            .get(Parameters(GetParams {
                id: id.clone(),
                typed: false,
            }))
            .await
            .expect("get");
        let got: serde_json::Value = serde_json::from_str(&got).expect("get json");
        assert_eq!(got["id"], serde_json::json!(id));
        assert_eq!(got["path"], serde_json::json!("/trading/notes"));

        // status reflects the write and the exposed tool set
        let status = server
            .status(Parameters(StatusParams {}))
            .await
            .expect("status");
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
        assert_eq!(status["profile"], serde_json::json!("portable"));
        assert!(status["entry_count"].as_i64().unwrap_or(0) >= 1);
        assert_eq!(status["decay_policy"], serde_json::json!("default"));
    }

    /// Audit B6: while another holder keeps the store mutex, `/health`'s
    /// probe and a search wait on the blocking pool, not on the executor. On a
    /// current-thread runtime the pre-B6 inline lock would have frozen the only
    /// thread (and this ticker) until the holder let go. Answers are unchanged.
    #[tokio::test(flavor = "current_thread")]
    async fn store_work_waits_off_the_executor_while_the_store_is_busy() {
        use std::time::{Duration, Instant};

        let server = boot(None, "default");
        server
            .save(Parameters(save_params(
                "portable kernel busy store fact",
                "/busy/notes",
            )))
            .await
            .expect("save");

        let store = Arc::clone(&server.stores.global.store);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = store.lock().expect("hold store");
            locked_tx.send(()).expect("signal locked");
            std::thread::sleep(Duration::from_millis(400));
        });
        locked_rx.recv().expect("store is held");

        let started = Instant::now();
        let ticker = async {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            started.elapsed()
        };
        let search = server.search(Parameters(SearchParams {
            query: "busy store fact".to_string(),
            top_k: Some(5),
            ..Default::default()
        }));
        let (ticked, health_ok, hits) =
            tokio::join!(ticker, server.health_ok_off_executor(), search);
        holder.join().expect("holder thread");

        assert!(
            ticked < Duration::from_millis(250),
            "the executor must keep running while the store is busy; 5x10ms took {ticked:?}"
        );
        assert!(health_ok, "health still probes the store and reports ok");
        let hits: serde_json::Value = serde_json::from_str(&hits.expect("search")).expect("json");
        assert!(
            !hits.as_array().expect("array").is_empty(),
            "search still returns the saved entry: {hits}"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "health and search really waited for the busy store"
        );
    }

    #[tokio::test]
    async fn status_has_runtime_info_database_shape_for_downstream_clients() {
        let server = boot(None, "default");
        let status = server
            .status(Parameters(StatusParams {}))
            .await
            .expect("status");
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");

        assert_eq!(status["runtime"]["name"], serde_json::json!("tachi"));
        assert_eq!(
            status["databases"]["global"]["path"],
            serde_json::json!(":memory:")
        );
        assert!(
            status["databases"]["project"].is_null(),
            "the single-store profile must explicitly report that no project store is attached"
        );
    }

    #[tokio::test]
    async fn hapi_and_legacy_aliases_preserve_portable_memory_contract() {
        let server = boot(None, "default");
        let action = MemoryActionParams {
            action: "save".to_string(),
            text: Some("alias contract fact".to_string()),
            id: None,
            summary: None,
            path: Some("/compat".to_string()),
            category: None,
            scope: None,
            domain: None,
            retention_policy: None,
            importance: None,
            keywords: None,
            query: None,
            top_k: None,
            ..Default::default()
        };
        server
            .hapi_memory(Parameters(action))
            .await
            .expect("hapi save");

        let hits = server
            .tachi_search(Parameters(SearchParams {
                query: "alias contract".to_string(),
                top_k: Some(3),
                path: None,
                ..Default::default()
            }))
            .await
            .expect("legacy search");
        assert!(!serde_json::from_str::<Vec<serde_json::Value>>(&hits)
            .expect("hits")
            .is_empty());

        let runtime = server
            .hapi_runtime(Parameters(StatusParams {}))
            .await
            .expect("hapi runtime");
        let runtime: serde_json::Value = serde_json::from_str(&runtime).expect("runtime json");
        assert_eq!(runtime["runtime"]["name"], serde_json::json!("tachi"));

        let unsupported = server
            .tachi_memory(Parameters(MemoryActionParams {
                action: "wiki".to_string(),
                text: None,
                id: None,
                summary: None,
                path: None,
                category: None,
                scope: None,
                domain: None,
                retention_policy: None,
                importance: None,
                keywords: None,
                query: None,
                top_k: None,
                ..Default::default()
            }))
            .await
            .expect_err("unsupported action must fail clearly");
        assert!(unsupported.contains("not available in this profile"));
    }

    /// Quant sends these fields through its HAPI fallback path today. This
    /// fixture keeps the portable contract lossless and domain-neutral so the
    /// downstream adapter can cherry-pick it without carrying full Tachi.
    #[tokio::test]
    async fn quant_style_hapi_payload_preserves_write_receipt_and_search_controls() {
        let server = boot(None, "default");
        let id = "quant-compat-stable-id";
        let created = server
            .hapi_memory(Parameters(MemoryActionParams {
                action: "save".to_string(),
                text: Some("300502.SZ trade postmortem lesson".to_string()),
                id: Some(id.to_string()),
                path: Some("/trading/equity/postmortem/300502.SZ".to_string()),
                domain: Some("equity_trading".to_string()),
                entities: Some(vec!["300502.SZ".to_string(), "新易盛".to_string()]),
                metadata: Some(
                    json!({ "idempotency_key": "trade-20260712-300502", "symbol": "300502.SZ" }),
                ),
                ..Default::default()
            }))
            .await
            .expect("Quant-style hapi save");
        let created: serde_json::Value = serde_json::from_str(&created).expect("receipt json");
        assert_eq!(created["id"], json!(id));
        assert_eq!(
            created["path"],
            json!("/trading/equity/postmortem/300502.SZ")
        );
        assert_eq!(created["persisted"], json!(true));
        assert_eq!(created["operation"], json!("created"));
        assert_eq!(created["idempotency_key"], json!("trade-20260712-300502"));

        let updated = server
            .hapi_save(Parameters(SaveParams {
                text: Some("300502.SZ trade postmortem lesson updated".to_string()),
                id: Some(id.to_string()),
                path: Some("/trading/equity/postmortem/300502.SZ".to_string()),
                domain: Some("equity_trading".to_string()),
                entities: Some(vec!["300502.SZ".to_string(), "新易盛".to_string()]),
                metadata: Some(
                    json!({ "idempotency_key": "trade-20260712-300502", "symbol": "300502.SZ" }),
                ),
                ..Default::default()
            }))
            .await
            .expect("stable-id update");
        let updated: serde_json::Value = serde_json::from_str(&updated).expect("update receipt");
        assert_eq!(updated["operation"], json!("updated"));

        server
            .save(Parameters(save_params(
                "300502.SZ unrelated general note",
                "/notes/general",
            )))
            .await
            .expect("distractor save");

        let hits = server
            .hapi_search(Parameters(SearchParams {
                query: "postmortem lesson".to_string(),
                path_prefix: Some("/trading/equity/postmortem/300502.SZ".to_string()),
                domain: Some("equity_trading".to_string()),
                context_symbols: vec!["300502.SZ".to_string()],
                graph_expand_hops: Some(0),
                weights: Some(HybridWeightsParams {
                    symbolic: Some(0.4),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect("Quant-style hapi search");
        let hits: Vec<serde_json::Value> = serde_json::from_str(&hits).expect("hits json");
        assert_eq!(hits.len(), 1, "path/domain filter must exclude distractor");
        assert_eq!(hits[0]["entry"]["id"], json!(id));
        assert_eq!(hits[0]["entry"]["entities"], json!(["300502.SZ", "新易盛"]));
        assert_eq!(hits[0]["entry"]["metadata"]["symbol"], json!("300502.SZ"));

        let recalled = server
            .hapi_memory(Parameters(MemoryActionParams {
                action: "recall_context".to_string(),
                query: Some("postmortem".to_string()),
                path_prefix: Some("/trading/equity/postmortem/300502.SZ".to_string()),
                ..Default::default()
            }))
            .await
            .expect("recall_context alias");
        assert!(!serde_json::from_str::<Vec<serde_json::Value>>(&recalled)
            .expect("recall json")
            .is_empty());
    }

    #[tokio::test]
    async fn project_store_receives_project_writes_and_reads_merge_across_store_set() {
        let global = MemoryStore::open_in_memory().expect("global");
        let project = MemoryStore::open_in_memory().expect("project");
        let server = PortableServer::new(
            global,
            vec![(
                "project".to_string(),
                "/tmp/trading.db".to_string(),
                project,
            )],
            None,
            "default".to_string(),
            "/tmp/global.db".to_string(),
        );

        let mut global_params = save_params("global store fact", "/global");
        global_params.scope = Some("global".to_string());
        server
            .save(Parameters(global_params))
            .await
            .expect("global save");

        server
            .save(Parameters(save_params("project store fact", "/project")))
            .await
            .expect("default project save");

        let hits = server
            .search(Parameters(SearchParams {
                query: "store fact".to_string(),
                top_k: Some(10),
                path: None,
                ..Default::default()
            }))
            .await
            .expect("merged search");
        let hits: Vec<serde_json::Value> = serde_json::from_str(&hits).expect("hits json");
        assert_eq!(
            hits.len(),
            2,
            "search must merge global and attached project stores"
        );

        let status = server
            .status(Parameters(StatusParams {}))
            .await
            .expect("status");
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
        assert_eq!(
            status["databases"]["global"]["path"],
            serde_json::json!("/tmp/global.db")
        );
        assert_eq!(
            status["databases"]["project"]["path"],
            serde_json::json!("/tmp/trading.db")
        );
        assert_eq!(status["databases"]["global"]["entry_count"], 1);
        assert_eq!(status["databases"]["project"]["entry_count"], 1);
    }

    #[test]
    fn store_set_deduplicates_only_handles_to_the_same_physical_database() {
        let directory =
            std::env::temp_dir().join(format!("portable-store-set-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).expect("owned store-set fixture");
        let path = directory.join("shared.db");
        let global = MemoryStore::open(path.to_str().unwrap()).expect("global store");
        let duplicate = MemoryStore::open(path.to_str().unwrap()).expect("alias store");
        let independent = MemoryStore::open_in_memory().expect("independent memory store");
        let set = StoreSet::new(
            global,
            path.display().to_string(),
            vec![
                ("project".into(), path.display().to_string(), duplicate),
                (
                    "independent".into(),
                    "memory:independent".into(),
                    independent,
                ),
            ],
        );
        assert_eq!(set.all().count(), 2, "physical alias must be ignored once");
        assert_eq!(set.attached[0].name, "independent");
        std::fs::remove_dir_all(directory).expect("remove store-set fixture");
    }

    #[tokio::test]
    async fn merged_search_records_display_only_for_the_final_winner() {
        let global = MemoryStore::open_in_memory().expect("global");
        let project = MemoryStore::open_in_memory().expect("project");
        let server = PortableServer::new(
            global,
            vec![(
                "project".to_string(),
                "/tmp/project.db".to_string(),
                project,
            )],
            None,
            "default".to_string(),
            "/tmp/global.db".to_string(),
        );
        let mut global_save = save_params("merged display accounting", "/global");
        global_save.id = Some("global-winner".to_string());
        global_save.scope = Some("global".to_string());
        global_save.importance = Some(1.0);
        server
            .save(Parameters(global_save))
            .await
            .expect("global save");
        let mut project_save = save_params("merged display accounting", "/project");
        project_save.id = Some("project-loser".to_string());
        project_save.importance = Some(0.0);
        server
            .save(Parameters(project_save))
            .await
            .expect("project save");

        let response = server
            .search(Parameters(SearchParams {
                query: "merged display accounting".to_string(),
                top_k: Some(1),
                graph_expand_hops: Some(0),
                ..Default::default()
            }))
            .await
            .expect("merged search");
        let response: Vec<serde_json::Value> = serde_json::from_str(&response).unwrap();
        assert_eq!(response.len(), 1);
        assert_eq!(response[0]["entry"]["id"], "global-winner");

        let global = server.stores.global.store.lock().unwrap();
        let winner = global.get("global-winner").unwrap().unwrap();
        assert_eq!(winner.access_count, 1);
        assert_eq!(winner.recall_count, 1);
        drop(global);
        let project = server.stores.attached[0].store.lock().unwrap();
        let loser = project.get("project-loser").unwrap().unwrap();
        assert_eq!(loser.access_count, 0, "a local finalist was not displayed");
        assert_eq!(loser.recall_count, 0, "recall requires an actual display");
        assert_eq!(loser.scored_count, 1, "candidate scoring remains recorded");
        let display_days = project.distinct_access_days("project-loser").unwrap();
        assert_eq!(display_days, 0, "no display history may be written");
    }

    #[tokio::test]
    async fn synthetic_fixture_opt_in_survives_alias_and_per_store_options() {
        let server = PortableServer::new(
            MemoryStore::open_in_memory().unwrap(),
            vec![(
                "project".into(),
                "/tmp/fixture-project.db".into(),
                MemoryStore::open_in_memory().unwrap(),
            )],
            None,
            "default".into(),
            "/tmp/fixture-global.db".into(),
        );
        for (scope, synthetic) in [("global", true), ("project", true), ("project", false)] {
            let mut params = save_params("PortableFixtureNeedle shared context", "/notes/fixtures");
            params.id = Some(format!("portable-{scope}-{synthetic}"));
            params.scope = Some(scope.into());
            params.metadata = Some(serde_json::json!({"synthetic_fixture": synthetic}));
            server.save(Parameters(params)).await.unwrap();
        }
        for (include_test, expected) in [(false, 1), (true, 3), (false, 1)] {
            let params: MemoryActionParams = serde_json::from_value(serde_json::json!({
                "action":"search", "query":"PortableFixtureNeedle", "top_k":10,
                "mmr_threshold":null, "include_test":include_test,
            }))
            .unwrap();
            let rows = server.tachi_memory(Parameters(params)).await.unwrap();
            let rows: Vec<serde_json::Value> = serde_json::from_str(&rows).unwrap();
            assert_eq!(rows.len(), expected, "{rows:?}");
        }
    }

    /// #938 review fix: `scope="user"` (a valid scope on full-Tachi's
    /// `tachi_memory`, not implemented by this portable profile) must be
    /// rejected with a clear error instead of silently routing the write to
    /// the global store. Same for an arbitrary unknown scope string.
    /// `scope="GLOBAL"` (mixed case) must still route to the global store —
    /// pins the case-insensitivity `write_target` already relied on.
    #[tokio::test]
    async fn unknown_scope_is_rejected_and_global_scope_stays_case_insensitive() {
        let global = MemoryStore::open_in_memory().expect("global");
        let project = MemoryStore::open_in_memory().expect("project");
        let server = PortableServer::new(
            global,
            vec![(
                "project".to_string(),
                "/tmp/trading.db".to_string(),
                project,
            )],
            None,
            "default".to_string(),
            "/tmp/global.db".to_string(),
        );

        let mut user_scoped = save_params("user scope fact", "/user");
        user_scoped.scope = Some("user".to_string());
        let err = server
            .save(Parameters(user_scoped))
            .await
            .expect_err("scope=user must be rejected, not silently routed to global");
        assert!(
            err.contains("scope 'user' is not available in this profile"),
            "unexpected error message: {err}"
        );

        let mut general_scoped = save_params("general scope fact", "/general");
        general_scoped.scope = Some("general".to_string());
        server
            .save(Parameters(general_scoped))
            .await
            .expect_err("scope=general must also be rejected");

        let mut global_scoped = save_params("mixed case global fact", "/global");
        global_scoped.scope = Some("GLOBAL".to_string());
        server
            .save(Parameters(global_scoped))
            .await
            .expect("mixed-case scope=GLOBAL must still be accepted");

        let status = server
            .status(Parameters(StatusParams {}))
            .await
            .expect("status");
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
        assert_eq!(
            status["databases"]["global"]["entry_count"], 1,
            "the GLOBAL-scoped write must land in the global store, not project"
        );
        assert_eq!(
            status["databases"]["project"]["entry_count"], 0,
            "the rejected user/general scopes must not have written anywhere"
        );
    }

    /// The #791 hook is reachable from this profile: a `flat` policy injected
    /// via config flows into `SearchOptions::decay_policy` and is reported by
    /// status. Default (`None`) keeps the kernel's current behavior.
    #[tokio::test]
    async fn injected_decay_policy_is_wired() {
        let server = boot(Some(Arc::new(crate::decay::FlatDecayPolicy)), "flat");
        server
            .save(Parameters(save_params("flat policy fact", "/scratch")))
            .await
            .expect("save");
        let hits = server
            .search(Parameters(SearchParams {
                query: "flat policy fact".to_string(),
                top_k: Some(3),
                path: None,
                ..Default::default()
            }))
            .await
            .expect("search");
        let hits: serde_json::Value = serde_json::from_str(&hits).expect("search json");
        assert!(!hits.as_array().expect("array").is_empty());

        let status = server
            .status(Parameters(StatusParams {}))
            .await
            .expect("status");
        let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
        assert_eq!(status["decay_policy"], serde_json::json!("flat"));
    }

    /// Pure clamp logic: absent -> default; in-range passes through; huge or
    /// zero values clamp into `[1, MAX_SEARCH_TOP_K]`.
    #[test]
    fn normalized_top_k_clamps_range() {
        assert_eq!(normalized_top_k(None), DEFAULT_SEARCH_TOP_K);
        assert_eq!(normalized_top_k(Some(3)), 3);
        assert_eq!(normalized_top_k(Some(0)), 1);
        assert_eq!(normalized_top_k(Some(999_999)), MAX_SEARCH_TOP_K);
        assert_eq!(normalized_top_k(Some(MAX_SEARCH_TOP_K)), MAX_SEARCH_TOP_K);
    }

    // The portable HAPI facade must preserve the downstream JSON contract:
    // omitted fields select Quant defaults, while an explicit JSON null still
    // carries the caller's request to disable MMR.
    #[test]
    fn quant_search_controls_keep_defaults_null_semantics_and_candidate_floor() {
        let omitted: SearchParams = serde_json::from_value(json!({ "query": "memory" }))
            .expect("deserialize omitted search controls");
        assert_eq!(omitted.mmr_threshold, Some(0.85));
        assert_eq!(omitted.graph_expand_hops, Some(1));

        let disabled: SearchParams = serde_json::from_value(json!({
            "query": "memory",
            "mmr_threshold": null,
        }))
        .expect("deserialize explicit MMR disable");
        assert_eq!(disabled.mmr_threshold, None);

        assert_eq!(normalized_candidates_per_channel(None, 6), 20);
        assert_eq!(normalized_candidates_per_channel(Some(1), 100), 100);
        assert_eq!(normalized_candidates_per_channel(Some(999_999), 6), 500);

        let action: MemoryActionParams = serde_json::from_value(json!({
            "action": "search",
            "query": "memory",
        }))
        .expect("deserialize omitted HAPI search controls");
        let action_params = action.search_params().expect("HAPI search params");
        assert_eq!(action_params.mmr_threshold, Some(0.85));
        assert_eq!(action_params.graph_expand_hops, Some(1));

        let explicit_null: MemoryActionParams = serde_json::from_value(json!({
            "action":"search", "query":"memory", "mmr_threshold":null,
            "graph_expand_hops":null,
        }))
        .unwrap();
        let null_params = explicit_null.search_params().unwrap();
        assert_eq!(null_params.mmr_threshold, None);
        assert_eq!(null_params.graph_expand_hops, None);
    }

    /// A caller-forced `top_k=999999` (the DoS lever an uncapped value would
    /// open) must not error and must not be forwarded raw into
    /// `SearchOptions`: the search tool call succeeds and the result set is
    /// bounded by `MAX_SEARCH_TOP_K`, not by the requested value.
    #[tokio::test]
    async fn search_clamps_huge_top_k_without_error() {
        let server = boot(None, "default");
        server
            .save(Parameters(save_params(
                "uncapped top_k dos regression fact",
                "/scratch/dos",
            )))
            .await
            .expect("save");

        let hits = server
            .search(Parameters(SearchParams {
                query: "uncapped top_k dos regression fact".to_string(),
                top_k: Some(999_999),
                path: None,
                ..Default::default()
            }))
            .await
            .expect("search must not error on an oversized top_k");
        let hits: serde_json::Value = serde_json::from_str(&hits).expect("search json");
        let arr = hits.as_array().expect("search returns array");
        assert!(
            arr.len() <= MAX_SEARCH_TOP_K,
            "expected at most {MAX_SEARCH_TOP_K} results, got {}",
            arr.len()
        );
    }
}
