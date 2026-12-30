use crate::tool_params::{SearchMemoryParams, StoreRef};
use crate::MemoryServer;
use memcore::{MemoryStore, RecallConfig};
#[cfg(test)]
use memory_server_runtime::ReadPoolCheckoutReceipt;
use memory_server_runtime::RequestScopedReadStore;
use std::collections::HashMap;
use std::path::Path;

/// Physical stores read by pipeline row augmentation. Both the row producer
/// and recall-cache generation planner consume this list; adding a source
/// therefore requires an exhaustive match in both places.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PipelineRuleReadSource {
    BoundProject,
    Global,
}

pub(super) fn pipeline_rule_read_sources(server: &MemoryServer) -> Vec<PipelineRuleReadSource> {
    if !server.pipeline_enabled {
        return Vec::new();
    }

    let mut sources = Vec::with_capacity(2);
    if server.has_project_db() {
        sources.push(PipelineRuleReadSource::BoundProject);
    }
    sources.push(PipelineRuleReadSource::Global);
    sources
}

/// Direct read-only stores retained for one cache-capable request. Entries are
/// installed only for currently unattached named paths; attached paths retain
/// their established pool routing instead.
pub(super) struct RequestScopedNamedProjectReads {
    stores: HashMap<String, RequestScopedReadStore>,
}

impl RequestScopedNamedProjectReads {
    pub(super) fn new() -> Self {
        Self {
            stores: HashMap::new(),
        }
    }

    pub(super) fn open_if_unattached(
        &mut self,
        server: &MemoryServer,
        project_name: &str,
        canonical_path: &Path,
    ) -> Result<(), String> {
        if self.stores.contains_key(project_name) {
            return Ok(());
        }
        let binding = server.resolve_named_project_store_binding(project_name)?;
        if std::fs::canonicalize(&binding.db_path).map_err(|error| error.to_string())?
            != std::fs::canonicalize(canonical_path).map_err(|error| error.to_string())?
        {
            return Err(format!(
                "project '{project_name}' search identity changed during resolution"
            ));
        }
        if let Some(store) = server
            .db
            .open_unattached_path_store_read_session_with_label(
                &binding.db_path,
                &binding.store_label,
            )?
        {
            self.stores.insert(project_name.to_string(), store);
        }
        Ok(())
    }

    pub(super) fn with_store<T>(
        &mut self,
        project_name: &str,
        f: impl FnOnce(&mut MemoryStore) -> Result<T, String>,
    ) -> Option<Result<T, String>> {
        self.stores
            .get_mut(project_name)
            .map(|store| store.with_store(f))
    }
}

fn search_store(
    store: &mut MemoryStore,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
) -> Result<Vec<memcore::SearchResult>, String> {
    let mut opts =
        params.to_search_options_with_recall_config(store.vec_available, recall_config.cloned());
    opts.record_access = record_access;
    opts.bypass_wiki_lifecycle_gate = bypass_wiki_lifecycle_gate;
    let mut results = store
        .search(&params.query, Some(opts))
        .map_err(|e| e.to_string())?;
    // Strong access signal: results were recalled and access was recorded
    // ("recalled and used"). Opt-in personal /eval corpus capture lives here so
    // it cannot break the search path (log + skip on any capture error).
    if record_access {
        crate::memory_search_ops::eval_capture::maybe_capture_after_access(store, params, &results);
    }
    crate::memory_search_ops::checkpoint_freshness::annotate_search_results(
        store,
        params,
        &mut results,
    )?;
    Ok(results)
}

fn search_store_prepare(
    store: &mut MemoryStore,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
) -> Result<
    (
        Vec<memcore::SearchResult>,
        Option<memcore::search::SearchAccessPlan>,
    ),
    String,
> {
    if !record_access {
        let results = search_store(
            store,
            params,
            false,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )?;
        return Ok((results, None));
    }
    let mut opts =
        params.to_search_options_with_recall_config(store.vec_available, recall_config.cloned());
    opts.record_access = true;
    opts.bypass_wiki_lifecycle_gate = bypass_wiki_lifecycle_gate;
    let (mut results, plan) = store
        .search_prepare_access(&params.query, Some(opts))
        .map_err(|e| e.to_string())?;
    crate::memory_search_ops::checkpoint_freshness::annotate_search_results(
        store,
        params,
        &mut results,
    )?;
    Ok((results, Some(plan)))
}

fn finalize_store_search_access(
    store: &mut MemoryStore,
    params: &SearchMemoryParams,
    results: &mut [memcore::SearchResult],
    plan: memcore::search::SearchAccessPlan,
) -> Result<(), String> {
    store
        .finalize_search_access(plan, results.iter_mut())
        .map_err(|e| e.to_string())?;
    // Strong access signal: results were recalled and access was recorded
    // ("recalled and used"). Opt-in personal /eval corpus capture lives here so
    // it cannot break the search path (log + skip on any capture error).
    crate::memory_search_ops::eval_capture::maybe_capture_after_access(store, params, results);
    Ok(())
}

pub(super) fn with_recall_store_search(
    server: &MemoryServer,
    source: &StoreRef,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
) -> Result<Vec<memcore::SearchResult>, String> {
    if let StoreRef::NamedProject { project } = source {
        return with_named_project_search(
            server,
            project,
            None,
            params,
            record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
            format!("Search failed in project '{project}'"),
        );
    }
    let read_action = |store: &mut MemoryStore| {
        search_store_prepare(
            store,
            params,
            record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )
        .map_err(|error| format!("Search failed in {source:?}: {error}"))
    };
    let (mut results, plan) = match source {
        StoreRef::BoundProject => server.with_project_store_read_identity_checked(read_action)?,
        StoreRef::LegacyGlobal => server.with_global_store_read_identity_checked(read_action)?,
        StoreRef::NamedProject { .. } => unreachable!(),
    };
    if let Some(plan) = plan {
        let write_action = |store: &mut MemoryStore| {
            finalize_store_search_access(store, params, &mut results, plan)
                .map_err(|error| format!("Search failed in {source:?}: {error}"))
        };
        match source {
            StoreRef::BoundProject => server.with_project_store_identity_checked(write_action)?,
            StoreRef::LegacyGlobal => server.with_global_store_identity_checked(write_action)?,
            StoreRef::NamedProject { .. } => unreachable!(),
        }
    }
    Ok(results)
}

/// Test-proven, production-dormant (#1125): the consumer that flips search
/// sampling on operationally does not exist yet — same dormancy as the whole
/// receipt API. Lift this gate in the leaf that adds that consumer.
#[cfg(test)]
/// #1125 recording twin of [`search_store`]: identical search + access-capture
/// behavior, but runs `MemoryStore::search_with_receipt` (the sampled path)
/// instead of the plain `search`, returning the per-phase `SearchPhaseReceipt`
/// alongside the results. The receipt's `pool_wait` arrives here as
/// `LayerAvailability::Unavailable` — `hybrid_search` takes a bare
/// `&Connection` and cannot see the pool checkout that happened ABOVE this
/// closure. The caller (`with_*_search_recording`) returns the pool checkout
/// receipt separately; the rows.rs call site assembles the two (injecting
/// `Measured` only where a checkout was actually measured). This function
/// performs NO `Instant::now` of its own beyond what the existing sampled
/// search already does — it rides the receipt API's own `sample` plumbing.
fn search_store_recording(
    store: &mut MemoryStore,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
) -> Result<(Vec<memcore::SearchResult>, memcore::SearchPhaseReceipt), String> {
    let mut opts =
        params.to_search_options_with_recall_config(store.vec_available, recall_config.cloned());
    opts.record_access = record_access;
    opts.bypass_wiki_lifecycle_gate = bypass_wiki_lifecycle_gate;
    let (mut results, receipt) = store
        .search_with_receipt(&params.query, Some(opts))
        .map_err(|e| e.to_string())?;
    if record_access {
        crate::memory_search_ops::eval_capture::maybe_capture_after_access(store, params, &results);
    }
    crate::memory_search_ops::checkpoint_freshness::annotate_search_results(
        store,
        params,
        &mut results,
    )?;
    Ok((results, receipt))
}

pub(super) fn with_named_project_search(
    server: &MemoryServer,
    project_name: &str,
    named_project_reads: Option<&mut RequestScopedNamedProjectReads>,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
    context: impl Into<String>,
) -> Result<Vec<memcore::SearchResult>, String> {
    let context = context.into();
    let effective_record_access =
        record_access && named_project_is_bound_project(server, project_name);
    let read_action = |store: &mut MemoryStore| {
        search_store_prepare(
            store,
            params,
            effective_record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )
        .map_err(|e| format!("{context}: {e}"))
    };
    let (mut results, plan) = if let Some(result) =
        named_project_reads.and_then(|reads| reads.with_store(project_name, read_action))
    {
        result?
    } else {
        server.with_named_project_store_read(project_name, read_action)?
    };
    if let Some(plan) = plan {
        server.with_named_project_store_identity_checked(project_name, |store| {
            finalize_store_search_access(store, params, &mut results, plan)
                .map_err(|e| format!("{context}: {e}"))
        })?;
    }
    Ok(results)
}

/// Search a named project while retaining ResourceLinks only for rows proven
/// to have come from this exact project store. The sidecar is populated inside
/// the same store callback as `search_store_prepare`; it is never reconstructed
/// from a slim JSON row or looked up by ID in another store.
pub(super) fn with_named_project_search_with_resources(
    server: &MemoryServer,
    project_name: &str,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    context: impl Into<String>,
) -> Result<
    (
        Vec<memcore::SearchResult>,
        HashMap<String, rmcp::model::Resource>,
    ),
    String,
> {
    let context = context.into();
    let effective_record_access =
        record_access && named_project_is_bound_project(server, project_name);
    let read_action = |store: &mut MemoryStore| {
        let source_fingerprint =
            crate::memory_resources::verified_project_source(server, project_name, store);
        let (results, plan) =
            search_store_prepare(store, params, effective_record_access, recall_config, false)
                .map_err(|error| format!("{context}: {error}"))?;
        let mut links = HashMap::new();
        if let Some(source_fingerprint) = source_fingerprint.filter(|before| {
            crate::memory_resources::verified_project_source(server, project_name, store).as_ref()
                == Some(before)
        }) {
            for result in &results {
                if crate::memory_resources::eligible_search_entry(&result.entry, params) {
                    if let Some(link) = crate::memory_resources::resource_link_for_entry(
                        &source_fingerprint,
                        &result.entry,
                    ) {
                        links.insert(result.entry.id.clone(), link);
                    }
                }
            }
        }
        Ok((results, links, plan))
    };

    let (mut results, links, plan) =
        server.with_named_project_store_read(project_name, read_action)?;
    if let Some(plan) = plan {
        server.with_named_project_store_identity_checked(project_name, |store| {
            finalize_store_search_access(store, params, &mut results, plan)
                .map_err(|error| format!("{context}: {error}"))
        })?;
    }
    Ok((results, links))
}

fn named_project_is_bound_project(server: &MemoryServer, project_name: &str) -> bool {
    let Some(bound_project_db) = server.project_db_path_buf() else {
        return false;
    };
    let Ok(named_project_db) = server.resolve_server_named_project_db_path(project_name) else {
        return false;
    };

    same_file(&bound_project_db, &named_project_db)
}

fn same_file(left: &Path, right: &Path) -> bool {
    let Ok(left) = std::fs::canonicalize(left) else {
        return false;
    };
    let Ok(right) = std::fs::canonicalize(right) else {
        return false;
    };
    left == right
}

pub(super) fn with_project_search(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
    context: impl Into<String>,
) -> Result<Vec<memcore::SearchResult>, String> {
    let context = context.into();
    let (mut results, plan) = server.with_project_store_read(|store| {
        search_store_prepare(
            store,
            params,
            record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )
        .map_err(|e| format!("{context}: {e}"))
    })?;
    if let Some(plan) = plan {
        server.with_project_store(|store| {
            finalize_store_search_access(store, params, &mut results, plan)
                .map_err(|e| format!("{context}: {e}"))
        })?;
    }
    Ok(results)
}

pub(super) fn with_global_search(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
    context: impl Into<String>,
) -> Result<Vec<memcore::SearchResult>, String> {
    let context = context.into();
    let (mut results, plan) = server.with_global_store_read(|store| {
        search_store_prepare(
            store,
            params,
            record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )
        .map_err(|e| format!("{context}: {e}"))
    })?;
    if let Some(plan) = plan {
        server.with_global_store(|store| {
            finalize_store_search_access(store, params, &mut results, plan)
                .map_err(|e| format!("{context}: {e}"))
        })?;
    }
    Ok(results)
}

/// Test-proven, production-dormant (#1125): the consumer that flips search
/// sampling on operationally does not exist yet — same dormancy as the whole
/// receipt API. Lift this gate in the leaf that adds that consumer.
#[cfg(test)]
/// #1125 recording twin of [`with_global_search`]. The global read path
/// always checks a slot out of the global read pool, so the pool receipt is
/// `Some` whenever `record_access` is false; the write-store branch returns
/// `None` (no read pool). Project / named-project twins were deliberately NOT
/// kept: they had zero callers (test or production) — the leaf that needs
/// project-path sampling mints them WITH their discriminating tests.
pub(super) fn with_global_search_recording(
    server: &MemoryServer,
    params: &SearchMemoryParams,
    record_access: bool,
    recall_config: Option<&RecallConfig>,
    bypass_wiki_lifecycle_gate: bool,
    context: impl Into<String>,
) -> Result<
    (
        Vec<memcore::SearchResult>,
        memcore::SearchPhaseReceipt,
        Option<ReadPoolCheckoutReceipt>,
    ),
    String,
> {
    let context = context.into();
    let action = |store: &mut MemoryStore| {
        search_store_recording(
            store,
            params,
            record_access,
            recall_config,
            bypass_wiki_lifecycle_gate,
        )
        .map_err(|e| format!("{context}: {e}"))
    };
    if record_access {
        let (results, receipt) = server.with_global_store(action)?;
        Ok((results, receipt, None))
    } else {
        let ((results, receipt), pool) = server.db.with_global_store_read_recording(action)?;
        Ok((results, receipt, Some(pool)))
    }
}

#[cfg(test)]
mod project_store_identity_tests {
    use super::*;

    #[test]
    fn project_store_identity_unattached_search_uses_durable_role() {
        let server = crate::tests::make_server();
        let fixture = crate::test_support::non_skipped_fixture_tempdir("project-identity-");
        let root = fixture.path().join("Quant_Analyzer_2026");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let db = root.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let old = crate::path_utils::plan_c_previous_dir_name_from_root(&root).unwrap();
        let current = crate::path_utils::plan_c_dir_name_from_root(&root).unwrap();
        {
            let mut store = MemoryStore::open_with_label(db.to_str().unwrap(), &old).unwrap();
            let mut entry = crate::tests::make_entry("unattached-project-identity");
            entry.path = "/scratch/tachi/unattached-project-identity".to_string();
            entry.text =
                "UnattachedProjectIdentityNeedle original durable project memory".to_string();
            entry.keywords = vec!["UnattachedProjectIdentityNeedle".to_string()];
            store.upsert(&entry).unwrap();
        }
        crate::project_db_ops::register_repo_local_manifest_entry_in_home(
            &db,
            &current,
            &server.tachi_home_dir(),
        )
        .unwrap();
        // No server write has attached this project. Demand Some rather than
        // accepting the runtime's attached-path None fallback as coverage.
        let mut reads = RequestScopedNamedProjectReads::new();
        reads.open_if_unattached(&server, &current, &db).unwrap();
        let rows = reads
            .with_store(&current, |store| {
                assert_eq!(store.db_label(), old);
                let options = memcore::SearchOptions {
                    record_access: false,
                    ..Default::default()
                };
                store
                    .search("UnattachedProjectIdentityNeedle", Some(options))
                    .map_err(|error| error.to_string())
            })
            .expect("the new unattached door must supply the actual request store")
            .unwrap();
        assert!(rows
            .iter()
            .any(|row| row.entry.id == "unattached-project-identity"));
        let conn = crate::physical_db_identity::open_read_only_connection(&db).unwrap();
        assert_eq!(
            memcore::db::store_identity::store_role_stamp(&conn).unwrap(),
            Some(old)
        );
    }

    #[test]
    fn access_recording_search_splits_into_pooled_read_and_short_write() {
        let tmp = tempfile::tempdir().expect("tmp");
        let global_db = tmp.path().join("global.db");
        let project_db = tmp.path().join("project.db");
        let server = crate::MemoryServer::new(global_db, Some(project_db)).expect("server");
        let mut global_entry = crate::tests::make_entry("pooled-global-hit");
        global_entry.path = "/scratch/tachi/pooled-global-hit".to_string();
        global_entry.text = "PooledGlobalRecallNeedle unique global memory".to_string();
        global_entry.keywords = vec!["PooledGlobalRecallNeedle".to_string()];
        server
            .with_global_store(|store| store.upsert(&global_entry).map_err(|e| e.to_string()))
            .expect("seed global");

        let mut project_entry = crate::tests::make_entry("pooled-project-hit");
        project_entry.path = "/scratch/tachi/pooled-project-hit".to_string();
        project_entry.text = "PooledProjectRecallNeedle unique project memory".to_string();
        project_entry.keywords = vec!["PooledProjectRecallNeedle".to_string()];
        server
            .with_project_store(|store| store.upsert(&project_entry).map_err(|e| e.to_string()))
            .expect("seed project");

        let recorder = server.db.enable_global_contention_receipts();
        let global_params: SearchMemoryParams =
            serde_json::from_value(serde_json::json!({ "query": "PooledGlobalRecallNeedle" }))
                .expect("global params");
        let global_results = with_recall_store_search(
            &server,
            &StoreRef::LegacyGlobal,
            &global_params,
            true,
            None,
            false,
        )
        .expect("global recall search");
        assert_eq!(global_results.len(), 1);
        assert_eq!(global_results[0].entry.access_count, 1);
        assert_eq!(global_results[0].entry.scored_count, 1);
        let batch = recorder.drain();
        assert!(
            batch.receipts.iter().any(|sample| {
                sample.action == "read"
                    && sample.resource == "global_read_pool"
                    && sample.mode == "shared"
                    && sample.completed
            }),
            "global access-recording search must execute search on global_read_pool: {:?}",
            batch.receipts
        );
        assert!(
            batch.receipts.iter().any(|sample| {
                sample.action == "write"
                    && sample.resource == "global_store"
                    && sample.mode == "exclusive"
                    && sample.completed
            }),
            "global access-recording search must finalize access via global_store: {:?}",
            batch.receipts
        );

        let project_params: SearchMemoryParams =
            serde_json::from_value(serde_json::json!({ "query": "PooledProjectRecallNeedle" }))
                .expect("project params");
        let project_results = with_recall_store_search(
            &server,
            &StoreRef::BoundProject,
            &project_params,
            true,
            None,
            false,
        )
        .expect("project recall search");
        assert_eq!(project_results.len(), 1);
        assert_eq!(project_results[0].entry.access_count, 1);
        assert_eq!(project_results[0].entry.scored_count, 1);
        let persisted = server
            .with_project_store_read(|store| {
                store.get("pooled-project-hit").map_err(|e| e.to_string())
            })
            .expect("read back project hit")
            .expect("project hit exists");
        assert_eq!(persisted.access_count, 1);
        assert_eq!(persisted.scored_count, 1);
    }
}
