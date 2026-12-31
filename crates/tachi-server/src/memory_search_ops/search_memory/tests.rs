use serde_json::json;

use super::cache::{
    invalidate_recall_cache_after_write, recall_cache_epoch, recall_cache_generation_fingerprint,
    recall_cache_key as build_recall_cache_key, recall_cache_write_through,
    recall_cache_write_through_is_safe, unique_database_targets, RecallCacheRaceHook,
    RecallCacheRacePoint, RecallCacheTestOverride, SearchDatabaseTarget,
};
use super::filters::project_scope_allows_memory_with_config;
use super::handlers::handle_search_memory;
use crate::memory_search_ops::routing_config::RoutingConfig;
use crate::test_support::{enter_isolated_cache_transition_test, EnvRestore};
use crate::tests::{make_server, make_server_with_temp_home};
use crate::tool_params::SearchMemoryParams;

fn entry(domain: Option<&str>, path: &str) -> memcore::MemoryEntry {
    memcore::MemoryEntry {
        id: "id".into(),
        path: path.into(),
        summary: "summary".into(),
        text: "text".into(),
        importance: 0.7,
        timestamp: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".into(),
        topic: String::new(),
        keywords: vec![],
        persons: vec![],
        entities: vec![],
        location: String::new(),
        source: "test".into(),
        scope: "project".into(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: json!({}),
        vector: None,
        retention_policy: None,
        domain: domain.map(str::to_string),
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".into(),
    }
}

fn params(query: &str) -> SearchMemoryParams {
    SearchMemoryParams {
        query: query.into(),
        query_vec: None,
        top_k: 5,
        path_prefix: None,
        include_training: false,
        include_archived: false,
        candidates_per_channel: 5,
        mmr_threshold: None,
        graph_expand_hops: 0,
        graph_relation_filter: None,
        weights: None,
        context_symbols: Vec::new(),
        agent_role: None,
        project: Some("sigil".into()),
        domain: None,
        file_context: None,
        error_context: None,
        enable_rerank: false,
        conversation_scope: None,
        auto_conversation_scope: true,
        multi_evidence_pack: true,
        as_of: None,
        include_superseded: false,
        include_test: false,
        include_metadata: false,
        format: None,
        tags: Vec::new(),
        tag_match: None,
        category: None,
        after: None,
        before: None,
        limit: None,
        offset: 0,
    }
}

fn recall_cache_key(params: &SearchMemoryParams, top_k: usize, project_only: bool) -> String {
    build_recall_cache_key(params, top_k, project_only, false).expect("cache request key")
}

#[tokio::test]
async fn explicit_checkpoint_search_marks_a_newer_nonmatching_checkpoint() {
    let server = make_server();
    server
        .with_global_store(|store| {
            for (id, date, text) in [
                (
                    "checkpoint-old",
                    "2026-05-30",
                    "CheckpointUniqueOldEvidence decision",
                ),
                (
                    "checkpoint-new",
                    "2026-07-09",
                    "Unrelated current session progress",
                ),
            ] {
                let mut row = entry(None, &format!("/agent/checkpoints/{date}"));
                row.id = id.to_string();
                row.text = text.to_string();
                row.summary = text.to_string();
                row.timestamp = format!("{date}T10:00:00Z");
                row.metadata = json!({"provenance": {"agent_identity_id": "alice"}});
                store.upsert(&row).map_err(|error| error.to_string())?;
            }
            Ok(())
        })
        .unwrap();
    let mut request = params("CheckpointUniqueOldEvidence");
    request.project = None;
    request.top_k = 1;
    request.auto_conversation_scope = false;
    request.multi_evidence_pack = false;
    request.format = Some("json".to_string());
    let default = handle_search_memory(&server, request.clone(), false)
        .await
        .unwrap();
    assert!(!default.contains("checkpoint-old"), "{default}");
    request.path_prefix = Some("/agent/checkpoints/2026-05-30".to_string());
    let body = handle_search_memory(&server, request.clone(), false)
        .await
        .unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], "checkpoint-old");
    assert_eq!(
        rows[0]["checkpoint_freshness"]["newer_checkpoint_id"],
        "checkpoint-new"
    );
    assert_eq!(rows[0]["checkpoint_freshness"]["read_time_only"], true);
    assert!(rows[0].get("metadata").is_none());
    assert!(rows[0].get("superseded_by").is_none());
    request.format = None;
    let markdown = handle_search_memory(&server, request.clone(), false)
        .await
        .unwrap();
    assert!(
        markdown.contains("older checkpoint; newer checkpoint: 2026-07-09"),
        "{markdown}"
    );
    request.format = Some("json".to_string());
    request.as_of = Some("2026-06-01T00:00:00Z".to_string());
    let historical = handle_search_memory(&server, request, false).await.unwrap();
    assert!(!historical.contains("checkpoint_freshness"), "{historical}");
}

#[tokio::test]
async fn recall_cache_keeps_synthetic_opt_in_separate_from_default_recall() {
    let _cache = RecallCacheTestOverride::enabled();
    let (mut server, _home) = make_server_with_temp_home();
    server.db.global_vec_available = false;
    server
        .with_global_store(|store| {
            for (id, synthetic) in [
                ("cache-real-memory", false),
                ("cache-synthetic-memory", true),
            ] {
                let mut memory = entry(None, "/notes/cache-isolation");
                memory.id = id.to_string();
                memory.text = format!("SyntheticCacheBoundary {id}");
                memory.summary = memory.text.clone();
                memory.metadata = json!({"synthetic_fixture": synthetic});
                store.upsert(&memory).map_err(|error| error.to_string())?;
            }
            Ok(())
        })
        .unwrap();
    for include_test in [true, false, true, false] {
        let request = serde_json::from_value(json!({
            "query": "SyntheticCacheBoundary", "format": "json",
            "include_test": include_test, "mmr_threshold": null,
            "graph_expand_hops": 0, "auto_conversation_scope": false,
            "multi_evidence_pack": false
        }))
        .unwrap();
        let body = handle_search_memory(&server, request, false).await.unwrap();
        assert!(body.contains("cache-real-memory"), "{body}");
        assert_eq!(
            body.contains("cache-synthetic-memory"),
            include_test,
            "{body}"
        );
    }
    let cached = server
        .with_global_store_read(|store| {
            store
                .recall_cache_stats()
                .map_err(|error| error.to_string())
        })
        .unwrap();
    assert_eq!(
        cached.entries, 2,
        "both policies must reach the actual cache"
    );
}

#[tokio::test]
async fn heartbeat_queries_retrieve_evidence_and_host_pings_report_the_skip() {
    let server = make_server();
    let mut memory = entry(None, "/notes/heartbeat");
    memory.id = "heartbeat-evidence".to_string();
    memory.text = "The worker heartbeat interval for claim leases is ninety seconds; a worker heartbeat can go stale after lease renewal stops.".to_string();
    memory.summary = "Worker heartbeat and claim lease renewal".to_string();
    server
        .with_global_store(|store| store.upsert(&memory).map_err(|error| error.to_string()))
        .unwrap();

    let mut request = params("heartbeat");
    request.project = None;
    request.auto_conversation_scope = false;
    request.multi_evidence_pack = false;
    request.format = Some("json".to_string());
    for query in [
        "claim heartbeat interval",
        "why did the worker heartbeat go stale",
    ] {
        request.query = query.to_string();
        let body = handle_search_memory(&server, request.clone(), false)
            .await
            .unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert!(
            rows.iter().any(|row| row["id"] == "heartbeat-evidence"),
            "query={query}: {body}"
        );
    }
    // A bare heartbeat word is a host ping (#2236, decided in #2242).
    for query in [
        "heartbeat",
        "HEARTBEAT",
        "HEARTBEAT_OK",
        "[System] heartbeat check",
    ] {
        request.query = query.to_string();
        let body = handle_search_memory(&server, request.clone(), false)
            .await
            .unwrap();
        let skipped: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(skipped["skipped_reason"], "noise_query", "{body}");
        assert_eq!(skipped["rows"], json!([]));
    }
    request.format = None;
    let markdown = handle_search_memory(&server, request, false).await.unwrap();
    assert!(markdown.contains("Retrieval skipped: noise_query"));

    let facade = serde_json::from_value(json!({
        "action": "search", "scope": "memory", "query": "HEARTBEAT",
        "format": "json", "enable_rerank": false, "auto_conversation_scope": false
    }))
    .unwrap();
    let body = crate::facade_memory_ops::handle_tachi_memory(&server, facade)
        .await
        .unwrap();
    let response: serde_json::Value = serde_json::from_str(&body).unwrap();
    let section = &response["sections"][0];
    assert_eq!(section["skipped_reason"], "noise_query", "{body}");
    assert!(
        section.get("error").is_none(),
        "a skipped search is not a source failure"
    );
}

#[tokio::test]
async fn cacheable_unattached_named_project_reuses_one_read_store_and_rejects_stale_write_through()
{
    if !enter_isolated_cache_transition_test(
        "TACHI_UNATTACHED_NAMED_PROJECT_CHILD",
        "cacheable_unattached_named_project_reuses_one_read_store_and_rejects_stale_write_through",
    ) {
        return;
    }
    let _cache = RecallCacheTestOverride::enabled();
    let (mut server, _temp_home) = make_server_with_temp_home();
    let _embedding = EnvRestore::set("TACHI_SEARCH_DISABLE_QUERY_EMBEDDING", "0");
    // Keep this request cache-eligible on sqlite-vec-enabled builds while the
    // named DB below genuinely lacks its vector table. This test exercises the
    // named capability read; vector search itself is outside its contract.
    server.db.global_vec_available = false;

    let project_name = format!("one_open_{}", uuid::Uuid::new_v4().simple());
    let named_db = crate::path_utils::plan_c_global_db_path(&project_name);
    std::fs::create_dir_all(named_db.parent().expect("named project DB parent"))
        .expect("create named project DB parent");
    let needle = format!("OnePhysicalReadStore{}", uuid::Uuid::new_v4().simple());
    let seed_id = format!("one-open-seed-{}", uuid::Uuid::new_v4());
    let mut seed = entry(None, "/scratch/one-open/seed");
    seed.id = seed_id.clone();
    seed.text = format!("{needle} seed row");
    seed.summary = seed.text.clone();
    let mut named_store = memcore::MemoryStore::open_with_label(
        named_db.to_str().expect("named project DB path"),
        &project_name,
    )
    .expect("create named project DB");
    named_store.upsert(&seed).expect("seed named project DB");
    drop(named_store);
    crate::test_support::with_unrestricted_fixture_connection(&named_db, |connection| {
        connection.execute_batch("DROP TABLE memories_vec")
    })
    .expect("remove named vector table for capability probe");
    let named_vec_available =
        memcore::MemoryStore::open_read_only(named_db.to_str().expect("named project DB path"))
            .expect("inspect named vector availability")
            .vec_available;
    assert!(
        !named_vec_available,
        "this discriminator requires a vector-unavailable named store so handle_search_memory reads vec_available before caching"
    );
    assert!(
        server
            .db
            .attached_project_dbs
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "fixture must begin with no durable named-project attachment"
    );

    let later_id = format!("one-open-later-{}", uuid::Uuid::new_v4());
    let later_db = named_db.clone();
    let later_project = project_name.clone();
    let later_needle = needle.clone();
    let _race = RecallCacheRaceHook::install(
        RecallCacheRacePoint::AfterQueryBeforeValidation,
        move || {
            let mut later = entry(None, "/scratch/one-open/later");
            later.id = later_id;
            later.text = format!("{later_needle} row committed after search");
            later.summary = later.text.clone();
            memcore::MemoryStore::open_with_label(
                later_db.to_str().expect("named project DB path"),
                &later_project,
            )
            .expect("open independent named writer")
            .upsert(&later)
            .expect("commit independent named write");
        },
    );
    let observation = memory_server_runtime::observe_read_store_opens_for_test(&named_db)
        .expect("install named read-store observer");

    let mut request = params(&needle);
    request.project = Some(project_name);
    request.format = Some("json".to_string());
    let response = handle_search_memory(&server, request, false)
        .await
        .expect("cacheable named-project search");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&response).expect("named-project JSON response");
    assert!(
        rows.iter().any(|row| row["id"] == seed_id),
        "the cache-miss search must return the named seed row: {rows:#?}"
    );
    assert_eq!(
        observation.count(),
        1,
        "the whole handler request must reuse one direct named read store for vec_available, generation-before, rows, recall-quality, and generation-after"
    );
    let cache_entries = server
        .with_global_store_read(|store| {
            store
                .recall_cache_stats()
                .map_err(|error| error.to_string())
        })
        .expect("global recall cache stats")
        .entries;
    assert_eq!(
        cache_entries, 0,
        "the generation-after statement must reject the stale write-through after the independent named write"
    );
    assert!(
        server
            .db
            .attached_project_dbs
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "a read-only request must not create a durable named-project attachment"
    );
}

fn domain_pack_routing_config() -> RoutingConfig {
    RoutingConfig {
        fallback_projects: Vec::new(),
        fallback_workspaces: Vec::new(),

        domain_routes: Vec::new(),
        ticker_route_project: None,
        project_routes: Vec::new(),
        foreign_domain_word_terms: vec!["domainpack".into(), "v8".into()],
        foreign_domain_substring_terms: vec!["领域包".into(), "123456".into()],
        foreign_domains: vec!["domain_pack".into()],
        foreign_path_prefixes: vec!["/domain-pack/".into()],
    }
}

#[test]
fn context_symbols_prefix_plain_queries_for_recall_bias() {
    let query = super::rows::query_with_context_symbols(
        "dispatch smoke failure",
        &["Tachi".to_string(), "tachi-server".to_string()],
    );

    assert_eq!(query, "Tachi tachi-server dispatch smoke failure");
}

#[test]
fn context_symbols_do_not_pollute_id_like_exact_queries() {
    let query = super::rows::query_with_context_symbols(
        "RECALL_PROBE_ALPHA_20260607",
        &["Tachi".to_string(), "tachi-server".to_string()],
    );

    assert_eq!(query, "RECALL_PROBE_ALPHA_20260607");
}

#[test]
fn context_symbols_are_deduped_and_not_repeated_when_query_already_mentions_them() {
    let query = super::rows::query_with_context_symbols(
        "Tachi continuity recall",
        &[
            "tachi".to_string(),
            "tachi-server".to_string(),
            "TACHI-SERVER".to_string(),
            " ".to_string(),
        ],
    );

    assert_eq!(query, "tachi-server Tachi continuity recall");
}

#[test]
fn recall_cache_key_is_stable_and_preserves_exact_request_values() {
    let a = recall_cache_key(&params("Hello   World"), 5, false);
    let b = recall_cache_key(&params("hello world"), 5, false);
    assert_ne!(a, b, "distinct query bytes must not collapse");
    assert_eq!(
        a,
        recall_cache_key(&params("Hello   World"), 5, false),
        "key is deterministic"
    );
}

#[test]
fn recall_cache_key_separates_result_affecting_fields() {
    let base = params("same query");
    let base_key = recall_cache_key(&base, 5, false);
    let mut variants = Vec::new();

    let mut changed = base.clone();
    changed.query = "other query".into();
    variants.push(("query", changed));
    let mut changed = base.clone();
    changed.query_vec = Some(vec![0.25]);
    variants.push(("query_vec", changed));
    let mut changed = base.clone();
    changed.top_k = 0;
    variants.push(("top_k_requested_zero", changed));
    let mut changed = base.clone();
    changed.path_prefix = Some(String::new());
    variants.push(("path_prefix_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.include_training = true;
    variants.push(("include_training", changed));
    let mut changed = base.clone();
    changed.include_archived = true;
    variants.push(("include_archived", changed));
    let mut changed = base.clone();
    changed.candidates_per_channel = 0;
    variants.push(("candidates_per_channel_zero", changed));
    let mut changed = base.clone();
    changed.mmr_threshold = Some(0.0);
    variants.push(("mmr_threshold_absent_vs_zero", changed));
    let mut changed = base.clone();
    changed.graph_expand_hops = 1;
    variants.push(("graph_expand_hops", changed));
    let mut changed = base.clone();
    changed.graph_relation_filter = Some(String::new());
    variants.push(("graph_relation_filter_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.weights = Some(crate::tool_params::HybridWeightsParam {
        semantic: 0.0,
        fts: 0.0,
        symbolic: 0.0,
        decay: 0.0,
        use_rrf: false,
    });
    variants.push(("weights_absent_vs_zero", changed));
    for (field, weights) in [
        (
            "weights_semantic",
            crate::tool_params::HybridWeightsParam {
                semantic: 0.41,
                fts: 0.3,
                symbolic: 0.2,
                decay: 0.1,
                use_rrf: false,
            },
        ),
        (
            "weights_fts",
            crate::tool_params::HybridWeightsParam {
                semantic: 0.4,
                fts: 0.31,
                symbolic: 0.2,
                decay: 0.1,
                use_rrf: false,
            },
        ),
        (
            "weights_symbolic",
            crate::tool_params::HybridWeightsParam {
                semantic: 0.4,
                fts: 0.3,
                symbolic: 0.21,
                decay: 0.1,
                use_rrf: false,
            },
        ),
        (
            "weights_decay",
            crate::tool_params::HybridWeightsParam {
                semantic: 0.4,
                fts: 0.3,
                symbolic: 0.2,
                decay: 0.11,
                use_rrf: false,
            },
        ),
        (
            "weights_use_rrf",
            crate::tool_params::HybridWeightsParam {
                semantic: 0.4,
                fts: 0.3,
                symbolic: 0.2,
                decay: 0.1,
                use_rrf: true,
            },
        ),
    ] {
        let mut changed = base.clone();
        changed.weights = Some(weights);
        variants.push((field, changed));
    }
    let mut changed = base.clone();
    changed.context_symbols = vec!["Symbol".into()];
    variants.push(("context_symbols", changed));
    let mut changed = base.clone();
    changed.agent_role = Some(String::new());
    variants.push(("agent_role_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.project = None;
    variants.push(("project", changed));
    let mut changed = base.clone();
    changed.domain = Some(String::new());
    variants.push(("domain_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.file_context = Some(String::new());
    variants.push(("file_context_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.error_context = Some(String::new());
    variants.push(("error_context_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.enable_rerank = true;
    variants.push(("enable_rerank", changed));
    let mut changed = base.clone();
    changed.conversation_scope = Some(String::new());
    variants.push(("conversation_scope_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.auto_conversation_scope = false;
    variants.push(("auto_conversation_scope", changed));
    let mut changed = base.clone();
    changed.multi_evidence_pack = false;
    variants.push(("multi_evidence_pack", changed));
    let mut changed = base.clone();
    changed.as_of = Some(String::new());
    variants.push(("as_of_absent_vs_empty", changed));
    let mut changed = base.clone();
    changed.include_metadata = true;
    variants.push(("include_metadata", changed));
    let mut changed = base.clone();
    changed.format = Some(String::new());
    variants.push(("format_absent_vs_empty", changed));

    for (field, changed) in variants {
        assert_ne!(base_key, recall_cache_key(&changed, 5, false), "{field}");
    }
    assert_ne!(
        base_key,
        recall_cache_key(&base, 6, false),
        "top_k_effective"
    );
    assert_ne!(base_key, recall_cache_key(&base, 5, true), "project_only");
    assert_ne!(
        base_key,
        build_recall_cache_key(&base, 5, false, true).expect("pipeline key"),
        "pipeline_enabled"
    );
}

#[test]
fn recall_cache_key_rejects_non_finite_floats() {
    let mut invalid = params("q");
    invalid.mmr_threshold = Some(f64::NAN);
    assert!(build_recall_cache_key(&invalid, 5, false, false).is_err());

    let mut invalid = params("q");
    invalid.query_vec = Some(vec![f32::INFINITY]);
    assert!(build_recall_cache_key(&invalid, 5, false, false).is_err());

    let mut invalid = params("q");
    invalid.weights = Some(crate::tool_params::HybridWeightsParam {
        semantic: 0.4,
        fts: 0.3,
        symbolic: f64::NEG_INFINITY,
        decay: 0.1,
        use_rrf: false,
    });
    assert!(build_recall_cache_key(&invalid, 5, false, false).is_err());
}

#[test]
fn initialized_store_exposes_a_cache_safe_authoritative_generation() {
    let server = make_server();
    let mut search = params("cache generation probe");
    search.project = None;
    let generation = recall_cache_generation_fingerprint(&server, &search, false)
        .expect("freshly initialized store must be cache-safe");
    let generation: serde_json::Value =
        serde_json::from_str(&generation).expect("fingerprint json");
    assert_eq!(generation["databases"].as_array().map(Vec::len), Some(1));
    assert!(generation["databases"][0]["generation"]
        .as_i64()
        .is_some_and(|value| value >= 0));
}

#[test]
fn cache_generation_fingerprint_includes_global_and_bound_project_stores() {
    let temp = tempfile::tempdir().expect("temporary database directory");
    let server = crate::MemoryServer::new(
        temp.path().join("global.sqlite"),
        Some(temp.path().join("project.sqlite")),
    )
    .expect("server with global and bound project stores");
    let mut search = params("cache generation probe");
    search.project = None;

    let generation = recall_cache_generation_fingerprint(&server, &search, false)
        .expect("both selected stores must expose a cache-safe generation");

    let generation: serde_json::Value =
        serde_json::from_str(&generation).expect("fingerprint json");
    assert_eq!(generation["databases"].as_array().map(Vec::len), Some(2));
    assert!(generation["databases"]
        .as_array()
        .expect("databases")
        .iter()
        .all(|db| db["generation"].as_i64().is_some_and(|value| value >= 0)));
}

#[cfg(unix)]
#[test]
fn cache_generation_through_plan_c_alias_tracks_canonical_bound_project_writes() {
    let _guard = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().expect("temporary database directory");
    let _tachi_home = EnvRestore::set_path("TACHI_HOME", &temp.path().join("home"));
    let _sigil_home = EnvRestore::remove("SIGIL_HOME");
    let _app_home = EnvRestore::remove("TACHI_APP_HOME");

    let global = temp.path().join("global.sqlite");
    let repo = temp.path().join("project");
    let project_db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(repo.join(".git")).expect("repository marker");
    let server = crate::MemoryServer::new(global, Some(project_db.clone()))
        .expect("server with canonical bound project database");
    let project_name =
        crate::path_utils::plan_c_dir_name_from_root(&repo).expect("Plan C project identity");
    let alias = crate::path_utils::plan_c_global_db_path(&project_name);
    std::fs::create_dir_all(alias.parent().expect("Plan C alias parent"))
        .expect("create Plan C alias parent");
    std::os::unix::fs::symlink(&project_db, &alias).expect("managed Plan C alias");

    let mut search = params("cache generation probe");
    search.project = Some(project_name);

    let generation_before = recall_cache_generation_fingerprint(&server, &search, false)
        .expect("managed Plan C alias must be cache-safe");
    let generation_before: serde_json::Value =
        serde_json::from_str(&generation_before).expect("fingerprint json");
    assert_eq!(
        generation_before["databases"].as_array().map(Vec::len),
        Some(2),
        "the named Plan C alias and unrelated global store are both selected"
    );
    assert_eq!(
        std::fs::canonicalize(&alias).expect("resolve Plan C alias"),
        std::fs::canonicalize(&project_db).expect("resolve canonical project DB"),
        "only the managed alias may resolve to the canonical project DB"
    );

    server
        .with_project_store(|store| {
            store
                .upsert(&entry(None, "/scratch/plan-c-alias"))
                .map_err(|error| error.to_string())
        })
        .expect("canonical project write");

    let generation_after = recall_cache_generation_fingerprint(&server, &search, false)
        .expect("Plan C alias must observe canonical project generation changes");

    assert_ne!(
        serde_json::to_string(&generation_before).expect("serialize before fingerprint"),
        generation_after,
        "a write through the canonical project DB must invalidate the Plan C alias generation"
    );
}

#[cfg(unix)]
#[test]
fn cache_generation_refuses_direct_project_leaf_symlink_loudly() {
    let temp = tempfile::tempdir().expect("temporary database directory");
    let global = temp.path().join("global.sqlite");
    let _seed = crate::MemoryServer::new(global.clone(), None).expect("seed global database");
    let project_leaf = temp
        .path()
        .join("project")
        .join(".tachi")
        .join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(project_leaf.parent().expect("project DB parent"))
        .expect("create project DB parent");
    std::os::unix::fs::symlink(&global, &project_leaf).expect("direct project leaf symlink");

    let error = match crate::MemoryServer::new(global.clone(), Some(project_leaf.clone())) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("direct project DB leaf symlinks must refuse before cache generation"),
    };

    assert!(
        error.contains("project DB path") && error.contains("must not be a symlink"),
        "expected loud direct-project refusal, got: {error}"
    );
    assert!(
        std::fs::symlink_metadata(&project_leaf)
            .expect("direct project leaf preserved")
            .file_type()
            .is_symlink(),
        "refusal must not replace the direct project leaf"
    );
    assert_eq!(
        std::fs::read_link(&project_leaf).expect("direct project leaf target"),
        global,
        "refusal must not follow or retarget the direct project leaf"
    );
}

#[cfg(unix)]
#[test]
fn cache_generation_fingerprint_refuses_hard_link_aliases() {
    let temp = tempfile::tempdir().expect("temporary database directory");
    let global = temp.path().join("global.sqlite");
    let _seed = crate::MemoryServer::new(global.clone(), None).expect("seed database");
    let alias = temp.path().join("project-hard-link.sqlite");
    std::fs::hard_link(&global, &alias).expect("database hard link");

    let error = unique_database_targets(vec![
        SearchDatabaseTarget::Global(global),
        SearchDatabaseTarget::BoundProject(alias),
    ])
    .expect_err("hard-link aliases must bypass recall cache validation");

    assert!(
        error.contains("hard-link alias") && error.contains("recall cache is bypassed"),
        "unexpected hard-link safety error: {error}"
    );
}

#[test]
fn sigil_project_scope_defaults_do_not_special_case_domain_pack_rows() {
    let params = params("Tachi 召回 向量 有没有问题");

    assert!(project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("domain_pack"), "/domain-pack/v4"),
        &RoutingConfig::default(),
    ));
    assert!(project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("scratch"), "/scratch/sigil/recall"),
        &RoutingConfig::default(),
    ));
}

#[tokio::test]
async fn context_symbols_cannot_opt_into_foreign_project_domains() {
    let (server, _db) = crate::tests::make_server_with_project_fixture("sigil");
    std::fs::write(
        server.tachi_home_dir().join("routing.json"),
        serde_json::to_vec(&domain_pack_routing_config()).unwrap(),
    )
    .unwrap();
    let mut foreign = entry(None, "/domain-pack/v4");
    foreign.text = "V8 release blocker".into();
    foreign.entities = vec!["V8".into()];
    server
        .with_project_store(|store| store.upsert(&foreign).map_err(|e| e.to_string()))
        .unwrap();

    for (query, hinted, visible) in [
        ("release blocker", false, false),
        ("V8 release blocker", true, true),
        ("release blocker", true, false),
    ] {
        let mut request = params(query);
        request.format = Some("json".into());
        if hinted {
            request.context_symbols = vec!["V8".into()];
        }
        let body = handle_search_memory(&server, request, true).await.unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(
            rows.iter().any(|row| row["id"] == foreign.id),
            visible,
            "query={query} hinted={hinted} rows={body}"
        );
    }
}

#[test]
fn sigil_project_scope_filters_configured_foreign_domains_for_default_recall() {
    let params = params("Tachi recall vector issue");
    let config = domain_pack_routing_config();

    assert!(!project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("domain_pack"), "/"),
        &config
    ));
    assert!(!project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("scratch"), "/domain-pack/v4"),
        &config
    ));
    assert!(project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("scratch"), "/scratch/sigil/recall"),
        &config
    ));
}

#[test]
fn sigil_project_scope_allows_configured_foreign_domains_when_query_requests_them() {
    let params = params("DomainPack V8 领域包 recall");
    let config = domain_pack_routing_config();

    assert!(project_scope_allows_memory_with_config(
        "sigil",
        &params,
        &entry(Some("domain_pack"), "/"),
        &config
    ));
}

#[test]
fn sigil_project_scope_keeps_filtering_when_query_only_substring_matches_terms() {
    // "change"/"channel"/"quantity" must NOT trip "chan"/"quant"; the
    // foreign-domain filter has to stay active for ordinary coding queries.
    for query in [
        "refactor the channel change handler",
        "compute the quantity of pending jobs",
        "address inequity in scheduling",
    ] {
        let params = params(query);
        assert!(
            !project_scope_allows_memory_with_config(
                "sigil",
                &params,
                &entry(Some("domain_pack"), "/"),
                &domain_pack_routing_config()
            ),
            "query {query:?} should not unlock configured foreign-domain memories"
        );
    }
}

#[test]
fn sigil_project_scope_allows_configured_foreign_domains_on_whole_word_match() {
    // Whole-word foreign terms (even without CJK) must still open the gate.
    for query in ["domainpack recall", "v8 engine notes"] {
        let params = params(query);
        assert!(
            project_scope_allows_memory_with_config(
                "sigil",
                &params,
                &entry(Some("domain_pack"), "/"),
                &domain_pack_routing_config()
            ),
            "query {query:?} explicitly names a foreign domain term"
        );
    }
}

// ── T8: epoch guard against the miss-compute/save race (tachi#1435 slice 4
// / #2059 codex round 2, "tooth 2" — BUG, race) ─────────────────────────────
//
// Full end-to-end interleaving (miss-search snapshots epoch → concurrent
// save commits + invalidates → miss-search's write-through lands) is not
// unit-testable without refactoring `handle_search_memory_with_access` to
// take an injectable pause point mid-function — that function has no such
// seam today and adding one purely for a test would be its own scope
// creep. Per the frozen spec's fallback, this downgrades to a direct test
// of the extracted epoch-guard primitive `handlers.rs` actually calls
// (`recall_cache_write_through_is_safe`), driven through the real
// `invalidate_recall_cache_after_write` choke point (not a hand-rolled
// epoch bump) so it exercises the identical bump-on-success path a real
// save/enrichment/contradiction takes.
//
// Pre-fix RED: comment out (or `if false &&`-gate) the
// `RECALL_CACHE_EPOCH.fetch_add` line inside `invalidate_recall_cache_after_write`
// and rerun `write_through_is_rejected_after_a_concurrent_invalidation` alone
// — it goes red because a snapshot taken before the invalidation would still
// read as "safe" after it.

#[test]
fn write_through_is_safe_when_no_invalidation_landed_since_snapshot() {
    let _lock = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let epoch_at_read = recall_cache_epoch();
    assert!(
        recall_cache_write_through_is_safe(epoch_at_read),
        "no concurrent invalidation happened since the snapshot; write-through must proceed"
    );
}

#[test]
fn write_through_is_rejected_after_a_concurrent_invalidation_bumped_the_epoch() {
    let _lock = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _flag = EnvRestore::set("TACHI_ENABLE_RECALL_CACHE", "true");
    let server = make_server();

    // Snapshot BEFORE any store work — exactly what
    // `handle_search_memory_with_access` does before its miss-path compute.
    let epoch_at_read = recall_cache_epoch();

    // Simulate a concurrent save/enrichment/contradiction committing and
    // invalidating mid-flight, through the real choke point (not a hand-rolled
    // counter bump).
    let fence = invalidate_recall_cache_after_write(&server, "t8-simulated-concurrent-writer");
    assert_eq!(
        fence, "cleared",
        "invalidation must have actually run and bumped the epoch"
    );

    assert!(
        !recall_cache_write_through_is_safe(epoch_at_read),
        "a write-through snapshotted BEFORE a concurrent invalidation must be rejected — \
         committing it now would resurrect exactly the stale content the invalidation cleared"
    );

    // Sanity: a snapshot taken AFTER the invalidation is still safe (the
    // guard isn't just permanently false).
    let epoch_after_invalidation = recall_cache_epoch();
    assert!(
        recall_cache_write_through_is_safe(epoch_after_invalidation),
        "a fresh snapshot taken after the invalidation must still be able to write through"
    );
}

/// tachi#1435 slice 6 / #2059 codex round 3, "tooth B" (TOCTOU fix,
/// deterministic unit test): drives the ACTUAL production write-through
/// function (`recall_cache_write_through` — the same one
/// `handle_search_memory_with_access` calls) instead of the raw
/// check-then-write split `write_through_is_rejected_after_a_concurrent_invalidation_bumped_the_epoch`
/// above exercises. Proves the in-lock recheck rejects a write snapshotted
/// before an invalidation that has ALREADY completed by the time the write
/// attempt runs — no row lands, and the recall_cache table stays empty.
///
/// The TOCTOU itself (a window between an out-of-lock check and an in-lock
/// write) is closed structurally by folding both operations into the same
/// `with_global_store` critical section (see `search_memory::cache`'s
/// module doc for the two-ordering proof) — that structural guarantee isn't
/// something a single-threaded test can exercise by racing two real
/// threads without reintroducing timing flakiness; this test instead pins
/// down the deterministic behavior of the in-lock recheck function itself,
/// which is the piece the structural fix depends on behaving correctly.
#[test]
fn locked_write_through_rejects_a_write_snapshotted_before_invalidation_completed() {
    let _lock = crate::utils::global_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _flag = EnvRestore::set("TACHI_ENABLE_RECALL_CACHE", "true");
    let server = make_server();

    // Snapshot BEFORE any store work, exactly as
    // `handle_search_memory_with_access` does before its miss-path compute.
    let epoch_at_read = recall_cache_epoch();

    // Invalidation completes in full (DELETE + bump, one atomic unit) before
    // the write-through attempt below ever runs — the straightforward,
    // already-completed-by-the-time-we-write case the mutual exclusion must
    // get right.
    let fence = invalidate_recall_cache_after_write(&server, "t8-locked-write-through-red-proof");
    assert_eq!(
        fence, "cleared",
        "invalidation must have actually run and bumped the epoch"
    );

    let wrote = recall_cache_write_through(
        &server,
        epoch_at_read,
        "rc:t8-locked-probe",
        "test-generation",
        "t8 locked probe query",
        "[{\"id\":\"stale-should-not-land\"}]",
        1,
        false,
    )
    .expect("write_through call must not itself error");
    assert!(
        !wrote,
        "a write-through snapshotted before an already-completed invalidation \
         must be rejected by the in-lock recheck, not silently write stale rows"
    );

    let entries = server
        .with_global_store_read(|store| store.recall_cache_stats().map_err(|e| e.to_string()))
        .expect("stats after rejected write-through")
        .entries;
    assert_eq!(
        entries, 0,
        "the rejected write-through must not have landed any row in recall_cache"
    );
}

#[tokio::test]
async fn short_number_reference_reaches_raw_and_facade_recall_without_widening_noise() {
    let server = make_server();
    server
        .with_global_store(|store| {
            for (id, text) in [
                ("marker", "Correction to project#2451 and #7"),
                ("digits", "Port 2451 is unrelated to #24510 and #71"),
            ] {
                let mut row = entry(None, "/notes/rollout");
                row.id = id.into();
                row.text = text.into();
                store.upsert(&row).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();

    let mut request = params(" #2451 ");
    request.project = None;
    request.format = Some("json".to_string());
    request.include_metadata = true;
    request.enable_rerank = true;
    let raw = handle_search_memory(&server, request.clone(), false)
        .await
        .unwrap();
    let rows: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(rows[0]["id"], "marker", "{raw}");
    assert_eq!(rows[0]["rerank_diagnostics"]["policy"], "disabled");
    assert_eq!(rows.as_array().unwrap().len(), 1);
    for query in ["#7", "#2451", "2451", "#0", "#01", "#2451x", "hi"] {
        let args = serde_json::from_value(json!({
            "action": "search", "query": query, "scope": "memory", "format": "json"
        }))
        .unwrap();
        let body = crate::facade_memory_ops::handle_tachi_memory(&server, args)
            .await
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&body).unwrap();
        let section = &response["sections"][0];
        if query == "#7" || query == "#2451" {
            assert_eq!(section["rows"][0]["id"], "marker", "{body}");
            assert_eq!(section["rows"].as_array().unwrap().len(), 1);
        } else {
            assert_eq!(section["skipped_reason"], "noise_query", "{body}");
            assert_eq!(section["rows"], json!([]));
        }
    }
}

#[tokio::test]
async fn short_number_reference_is_local_only_even_with_two_rerank_candidates() {
    let server = make_server();
    server
        .with_global_store(|store| {
            for (id, path, text) in [
                ("first", "/notes/build", "Build fix tracked in #7"),
                ("second", "/notes/docs", "Documentation for project#7"),
            ] {
                let mut row = entry(None, path);
                row.id = id.into();
                row.text = text.into();
                store.upsert(&row).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();

    let mut request = params("#7");
    request.project = None;
    request.format = Some("json".into());
    request.include_metadata = true;
    request.enable_rerank = true;
    let raw = handle_search_memory(&server, request.clone(), false)
        .await
        .unwrap();
    let raw: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let args = serde_json::from_value(json!({
        "action": "search", "query": "#7", "scope": "memory", "format": "full",
        "enable_rerank": true
    }))
    .unwrap();
    let body = crate::facade_memory_ops::handle_tachi_memory(&server, args)
        .await
        .unwrap();
    let facade: serde_json::Value = serde_json::from_str(&body).unwrap();
    for rows in [&raw, &facade["sections"][0]["rows"]] {
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        for row in rows {
            assert_eq!(row["rerank_diagnostics"]["policy"], "disabled");
        }
    }

    request.enable_rerank = false;
    assert!(
        super::rows::search_memory_rows(&server, request.clone(), false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(super::rows::search_memory_rows_with_recall_config(
        &server,
        request,
        false,
        false,
        Some(&memcore::RecallConfig::default()),
    )
    .await
    .unwrap()
    .is_empty());
}

#[tokio::test]
async fn post_search_seed_filtering_drops_orphaned_graph_neighbors() {
    let server = make_server();
    server
        .with_global_store(|store| {
            let mut snapshot_seed = entry(Some("agent"), "/agent/checkpoints/2026-12-01-handoff");
            snapshot_seed.id = "hidden-checkpoint-seed".into();
            snapshot_seed.category = "experience".into();
            snapshot_seed.text = "HiddenCheckpointSentinel99123 handoff record".into();
            store.upsert(&snapshot_seed).map_err(|e| e.to_string())?;

            let mut orphan_neighbor = entry(Some("notes"), "/notes/orphan-neighbor");
            orphan_neighbor.id = "orphan-neighbor".into();
            orphan_neighbor.text = "Ordinary architectural note without the sentinel".into();
            store.upsert(&orphan_neighbor).map_err(|e| e.to_string())?;

            let mut live_seed = entry(Some("notes"), "/notes/live-seed");
            live_seed.id = "live-seed".into();
            live_seed.text = "VisibleSeedSentinel88456 design decision".into();
            store.upsert(&live_seed).map_err(|e| e.to_string())?;

            let mut live_neighbor = entry(Some("notes"), "/notes/live-neighbor");
            live_neighbor.id = "live-neighbor".into();
            live_neighbor.text = "Companion follow-up note linked by graph edge".into();
            store.upsert(&live_neighbor).map_err(|e| e.to_string())?;

            let mut restricted_seed = entry(Some("secret"), "/restricted/secret-seed");
            restricted_seed.id = "restricted-seed".into();
            restricted_seed.text = "RestrictedSeedSentinel77321 confidential record".into();
            store.upsert(&restricted_seed).map_err(|e| e.to_string())?;

            let mut allowed_neighbor = entry(Some("notes"), "/notes/allowed-neighbor");
            allowed_neighbor.id = "allowed-neighbor".into();
            allowed_neighbor.text = "Public note linked from a restricted seed".into();
            store.upsert(&allowed_neighbor).map_err(|e| e.to_string())?;

            store
                .set_sandbox_rule("restricted-reader", "/restricted/*", "deny")
                .map_err(|e| e.to_string())?;

            let created_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
            for (source_id, target_id) in [
                ("hidden-checkpoint-seed", "orphan-neighbor"),
                ("live-seed", "live-neighbor"),
                ("restricted-seed", "allowed-neighbor"),
            ] {
                store
                    .add_edge(&memcore::MemoryEdge {
                        source_id: source_id.into(),
                        target_id: target_id.into(),
                        relation: "references".into(),
                        weight: 0.9,
                        metadata: serde_json::json!({}),
                        created_at: created_at.clone(),
                        valid_from: String::new(),
                        valid_to: None,
                    })
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();

    let mut hidden_req = params("HiddenCheckpointSentinel99123");
    hidden_req.project = None;
    hidden_req.graph_expand_hops = 1;
    let hidden_rows = super::rows::search_memory_rows(&server, hidden_req, false)
        .await
        .unwrap();
    assert!(
        hidden_rows.is_empty(),
        "filtered checkpoint seed must not leave orphaned graph neighbors behind: {hidden_rows:?}"
    );

    let mut live_req = params("VisibleSeedSentinel88456");
    live_req.project = None;
    live_req.graph_expand_hops = 1;
    let live_rows = super::rows::search_memory_rows(&server, live_req, false)
        .await
        .unwrap();
    let ids: Vec<&str> = live_rows
        .iter()
        .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(ids, vec!["live-seed", "live-neighbor"], "{live_rows:?}");

    let mut sandbox_req = params("RestrictedSeedSentinel77321");
    sandbox_req.project = None;
    sandbox_req.graph_expand_hops = 1;
    sandbox_req.agent_role = Some("restricted-reader".into());
    let sandbox_rows = super::rows::search_memory_rows(&server, sandbox_req, false)
        .await
        .unwrap();
    assert!(
        sandbox_rows.is_empty(),
        "sandbox-denied seed must not leak allowed graph neighbors: {sandbox_rows:?}"
    );

    let mut scoped_req = params("RestrictedSeedSentinel77321");
    scoped_req.project = None;
    scoped_req.graph_expand_hops = 1;
    scoped_req.conversation_scope = Some("/notes".into());
    let scoped_rows = super::rows::search_memory_rows(&server, scoped_req, false)
        .await
        .unwrap();
    assert!(
        scoped_rows.is_empty(),
        "out-of-scope seed must not leak in-scope graph neighbors: {scoped_rows:?}"
    );
}

#[tokio::test]
async fn colliding_seed_ids_across_two_project_stores_do_not_rescue_foreign_graph_neighbors() {
    let (server, _db) = crate::tests::make_server_with_project_fixture("workspace");
    let _wiki_path = crate::tests::create_named_project_db(&server.tachi_home_dir(), "wiki");
    let created_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());

    // Store B: named "wiki" store (tagged DbScope::Project) has an allowed seed "shared-id"
    // with NO graph neighbors.
    server
        .with_named_project_store("wiki", |store| {
            let mut wiki_seed = entry(Some("wiki"), "/wiki/public/shared-topic");
            wiki_seed.id = "shared-id".into();
            wiki_seed.category = "wiki".into();
            wiki_seed.metadata = serde_json::json!({ "wiki": true, "lifecycle": "active" });
            wiki_seed.timestamp = "2026-06-02T00:00:00Z".into();
            wiki_seed.text = "DualProjectSeedSentinel554433 public wiki article".into();
            store.upsert(&wiki_seed).map_err(|e| e.to_string())
        })
        .unwrap();

    // Store A: bound workspace project store (ALSO tagged DbScope::Project) has a restricted
    // seed with the SAME ID "shared-id" linked to an allowed neighbor "/wiki/public/leaked".
    server
        .with_project_store(|store| {
            let mut restricted_seed = entry(Some("wiki"), "/wiki/restricted/private-topic");
            restricted_seed.id = "shared-id".into();
            restricted_seed.category = "wiki".into();
            restricted_seed.metadata = serde_json::json!({ "wiki": true, "lifecycle": "active" });
            restricted_seed.timestamp = "2026-06-01T00:00:00Z".into();
            restricted_seed.text = "DualProjectSeedSentinel554433 restricted workspace copy".into();
            store.upsert(&restricted_seed).map_err(|e| e.to_string())?;

            let mut neighbor = entry(Some("wiki"), "/wiki/public/workspace-neighbor");
            neighbor.id = "workspace-only-neighbor".into();
            neighbor.category = "wiki".into();
            neighbor.metadata = serde_json::json!({ "wiki": true, "lifecycle": "active" });
            neighbor.text = "Workspace neighbor without the sentinel".into();
            store.upsert(&neighbor).map_err(|e| e.to_string())?;

            store
                .add_edge(&memcore::MemoryEdge {
                    source_id: "shared-id".into(),
                    target_id: "workspace-only-neighbor".into(),
                    relation: "references".into(),
                    weight: 0.9,
                    metadata: serde_json::json!({}),
                    created_at: created_at.clone(),
                    valid_from: String::new(),
                    valid_to: None,
                })
                .map_err(|e| e.to_string())
        })
        .unwrap();

    server
        .with_global_store(|store| {
            store
                .set_sandbox_rule("wiki-reader", "/wiki/restricted/*", "deny")
                .map_err(|e| e.to_string())
        })
        .unwrap();

    let mut req = params("DualProjectSeedSentinel554433");
    req.project = None;
    req.path_prefix = Some("/wiki".into());
    req.graph_expand_hops = 1;
    req.agent_role = Some("wiki-reader".into());
    let rows = super::rows::search_memory_rows(&server, req, false)
        .await
        .unwrap();
    let ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(
        ids,
        vec!["shared-id"],
        "surviving same-ID seed in named wiki store must not rescue workspace store's orphaned graph neighbor: {rows:?}"
    );
}

#[tokio::test]
async fn short_cjk_reference_uses_local_facade_without_reviving_acknowledgements() {
    let server = make_server();
    server
        .with_global_store(|store| {
            for (id, text) in [
                ("voice", "语音唤醒词已改为松鸦"),
                ("noise", "语法和声音是两个独立主题"),
            ] {
                let mut row = entry(None, "/decisions/voice");
                row.id = id.into();
                row.text = text.into();
                store.upsert(&row).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();
    for query in [
        "语音",
        "唤醒词",
        "松鸦",
        "好的",
        "继续",
        "你好",
        "谢谢",
        "做",
    ] {
        let args = serde_json::from_value(json!({
            "action":"search", "query":query, "scope":"memory", "format":"full", "enable_rerank":true
        })).unwrap();
        let body = crate::facade_memory_ops::handle_tachi_memory(&server, args)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_str(&body).unwrap();
        let section = &result["sections"][0];
        if matches!(query, "语音" | "唤醒词" | "松鸦") {
            assert_eq!(section["rows"][0]["id"], "voice", "{body}");
            assert_eq!(section["rows"].as_array().unwrap().len(), 1, "{body}");
            assert_eq!(
                section["rows"][0]["rerank_diagnostics"]["policy"],
                "disabled"
            );
        } else {
            assert_eq!(section["skipped_reason"], "noise_query", "{body}");
        }
    }
}
