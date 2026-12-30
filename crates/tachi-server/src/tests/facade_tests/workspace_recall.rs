use super::*;
use crate::MemoryServer;

fn entry(id: &str, query: &str, path: &str) -> memcore::MemoryEntry {
    let mut entry = make_entry(id);
    entry.path = path.to_string();
    entry.summary = format!("{query} stored evidence");
    entry.text = format!("{query} applies to this library");
    entry.keywords = vec![query.to_string()];
    entry
}

fn named_library(server: &MemoryServer, name: &str, entries: &[memcore::MemoryEntry]) {
    let path = server
        .tachi_home_dir()
        .join("projects")
        .join(name)
        .join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut store = memcore::MemoryStore::open_with_label(path.to_str().unwrap(), name).unwrap();
    for entry in entries {
        store.upsert(entry).unwrap();
    }
}

fn fallback_config(server: &MemoryServer, projects: &[&str]) {
    std::fs::write(
        server.tachi_home_dir().join("routing.json"),
        serde_json::to_vec(&json!({"fallback_projects": projects})).unwrap(),
    )
    .unwrap();
}

async fn recall(server: &MemoryServer, query: &str, scope: &str, project: Option<&str>) -> Value {
    let params = serde_json::from_value(json!({
        "action": "search", "query": query, "content_scope": scope,
        "project": project, "format": "json", "top_k": 10,
    }))
    .unwrap();
    let response = crate::facade_memory_ops::handle_tachi_memory(server, params)
        .await
        .unwrap();
    serde_json::from_str(&response).unwrap()
}

fn rows(response: &Value) -> Vec<&Value> {
    response["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|section| section["rows"].as_array().unwrap())
        .collect()
}

fn ids(response: &Value) -> Vec<String> {
    rows(response)
        .into_iter()
        .filter_map(|row| row["id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn workspace_recall_all_stops_across_content_legs_before_global_and_shared() {
    let (server, _project) = make_server_with_project_fixture("recall-primary");
    let query = "WorkspaceFirstAllNeedle";
    server
        .with_project_store(|store| {
            store
                .upsert(&entry("workspace-memory", query, "/notes/local"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-memory", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let mut wiki = entry("shared-wiki", query, "/wiki/shared");
    wiki.metadata = json!({"lifecycle": "active"});
    named_library(&server, "wiki", &[wiki]);
    fallback_config(&server, &["must-not-be-resolved"]);

    let response = recall(&server, query, "all", None).await;
    assert_eq!(response["status"], "completed", "{response}");
    assert!(response.get("recall_status").is_none(), "{response}");
    assert_eq!(ids(&response), vec!["workspace-memory"], "{response}");
    assert_eq!(
        rows(&response)[0]["store"],
        json!({"kind": "bound_project"})
    );
}

#[tokio::test]
async fn workspace_recall_weak_full_page_preserves_local_links_and_global_read_only() {
    let name = "weak-workspace";
    let (server, _project) = make_server_with_project_fixture(name);
    let query = "harbor compass calibration magnetic deviation correction";
    for (id, note) in [
        (
            "stock",
            "Harbor compass supply inventory and wood plank replacement.",
        ),
        (
            "survey",
            "Harbor survey of compass locations along the pier.",
        ),
    ] {
        server
            .with_named_project_store(name, |store| {
                store
                    .upsert(&entry(id, note, &format!("/notes/{id}")))
                    .map_err(|e| e.to_string())
            })
            .unwrap();
    }
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("manual", query, "/notes/manual"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    fallback_config(&server, &["must-not-be-resolved"]);
    let mut params: crate::tool_params::TachiMemoryParams = serde_json::from_value(json!({
        "action":"search", "query":query, "project":name, "content_scope":"memory",
        "format":"json", "enable_rerank":false, "top_k":2
    }))
    .unwrap();
    let pinned = crate::facade_memory_ops::handle_tachi_memory(&server, params.clone())
        .await
        .unwrap();
    let pinned: Value = serde_json::from_str(&pinned).unwrap();
    let local = ids(&pinned);
    assert_eq!(local.len(), 2, "{pinned}");
    assert!(!local.iter().any(|id| id == "manual"));
    params.project_explicit = false;
    let (body, links) = crate::facade_memory_ops::handle_tachi_memory_with_resources(
        &server,
        params.clone(),
        Some(name),
    )
    .await
    .unwrap();
    let mixed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ids(&mixed), [local[0].as_str(), "manual"], "{mixed}");
    assert_eq!(rows(&mixed)[1]["store"]["kind"], "legacy_global");
    assert_eq!(rows(&mixed)[1]["pack_rank"], 1);
    assert!(mixed.get("library_coverage").is_none());
    assert_eq!(links.len(), 1);
    let project_link = crate::memory_resources::parse_resource_uri(&links[0].uri).unwrap();
    assert_eq!(project_link.id, local[0]);
    let manual = server
        .with_global_store_read(|store| store.get("manual").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    assert_eq!(manual.access_count, 0);

    params.top_k = 1;
    let single = crate::facade_memory_ops::handle_tachi_memory(&server, params.clone())
        .await
        .unwrap();
    let single: Value = serde_json::from_str(&single).unwrap();
    assert_eq!(ids(&single), local[..1]);
    assert_eq!(single["library_coverage"]["global_layer"], "not_searched");
    params.top_k = 2;
    params.path_prefix = Some("/notes".into());
    let scoped = crate::facade_memory_ops::handle_tachi_memory(&server, params)
        .await
        .unwrap();
    let scoped: Value = serde_json::from_str(&scoped).unwrap();
    assert_eq!(ids(&scoped), local);
    assert_eq!(scoped["library_coverage"]["global_layer"], "not_searched");
}

#[tokio::test]
async fn workspace_recall_ask_keeps_the_supplement_inside_the_evidence_limit() {
    let (server, _project) = make_server_with_project_fixture("weak-ask");
    let query = "harbor compass calibration magnetic deviation correction";
    server
        .with_project_store(|store| {
            for i in 0..7 {
                store
                    .upsert(&entry(
                        &format!("inventory-{i}"),
                        &format!("Harbor compass supply inventory on pier {i}."),
                        &format!("/notes/pier-{i}"),
                    ))
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("manual", query, "/notes/manual"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let mut wiki = entry("chart", "Harbor compass supply chart", "/wiki/inventory");
    wiki.metadata = json!({"lifecycle": "active"});
    server
        .with_project_store(|store| store.upsert(&wiki).map_err(|e| e.to_string()))
        .unwrap();

    let ask = |scope, top_k, format| {
        serde_json::from_value(json!({
            "action":"ask", "query":query, "content_scope":scope, "top_k":top_k,
            "format":format,"enable_rerank":false,"multi_evidence_pack":false,
        }))
        .unwrap()
    };
    for (scope, k) in [("memory", 1), ("memory", 2), ("all", 1), ("all", 2)] {
        let body = crate::facade_memory_ops::handle_tachi_memory(&server, ask(scope, k, "json"))
            .await
            .unwrap();
        let result: Value = serde_json::from_str(&body).unwrap();
        let evidence = result["evidence"].as_array().unwrap();
        assert_eq!(evidence.len(), k, "{result}");
        assert_eq!(evidence[0]["db"], "project");
        if k == 1 {
            assert_eq!(result["library_coverage"]["global_layer"], "not_searched");
        } else {
            assert_eq!(evidence[0]["section"], "Memory");
            assert_eq!(evidence[1]["id"], "manual");
            assert_eq!(result["cross_store"], true);
        }
    }
    let body = crate::facade_memory_ops::handle_tachi_memory(&server, ask("memory", 7, "markdown"))
        .await
        .unwrap();
    assert_eq!(body.matches("[store: bound project]").count(), 5, "{body}");
    assert!(
        body.lines()
            .any(|line| line.contains("/notes/manual") && line.contains("[store: global]")),
        "{body}"
    );
}

#[tokio::test]
async fn workspace_recall_weak_supplement_stops_before_wiki_and_preserves_project_on_error() {
    let (server, _project) = make_server_with_project_fixture("weak-supplement");
    let query = "harbor compass calibration magnetic deviation correction";
    let inventory = "Harbor compass supply inventory and wood plank replacement.";
    server
        .with_project_store(|store| {
            store
                .upsert(&entry("local", inventory, "/notes/stock"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("other", inventory, "/notes/other"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let mut wiki = entry("wiki-answer", query, "/wiki/manual");
    wiki.metadata = json!({"lifecycle":"active"});
    named_library(&server, "wiki", &[wiki]);
    fallback_config(&server, &["must-not-be-resolved"]);

    // A store-relative first place is insufficient. Neither a second weak
    // memory nor a matching shared Wiki should enter the workspace page.
    let weak = recall(&server, query, "all", None).await;
    assert_eq!(weak["status"], "completed", "{weak}");
    assert_eq!(ids(&weak), ["local"]);
    assert!(weak.get("library_coverage").is_none(), "{weak}");

    crate::test_support::with_unrestricted_fixture_connection(
        &server.global_db_path_buf(),
        |connection| connection.execute_batch("DROP TABLE memories"),
    )
    .unwrap();
    let strong = recall(&server, "harbor compass", "all", None).await;
    assert_eq!(strong["status"], "completed", "{strong}");
    assert_eq!(strong["library_coverage"]["global_layer"], "not_searched");
    let partial = recall(&server, query, "all", None).await;
    assert_eq!(partial["status"], "partial", "{partial}");
    assert_eq!(ids(&partial), ["local"]);
    assert!(partial["sections"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["error"]["kind"] == "search_failure"));
}

#[tokio::test]
async fn workspace_recall_explicit_global_selects_only_the_global_layer() {
    let (server, _project) = make_server_with_project_fixture("recall-explicit-global");
    let query = "SecondLookupNeedle";
    server
        .with_project_store(|store| {
            store
                .upsert(&entry("local-hit", query, "/notes/current"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-hit", query, "/notes/shared"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let mut shared = entry("shared-wiki-hit", query, "/wiki/shared");
    shared.metadata = json!({"lifecycle": "active"});
    named_library(&server, "wiki", &[shared]);
    fallback_config(&server, &["must-not-be-resolved"]);

    let search = |scope: &str, query: &str| {
        serde_json::from_value(json!({
            "action": "search", "query": query, "content_scope": scope, "read_library": "global",
            "project": "transport-workspace", "__tachi_project_explicit": false,
        }))
        .unwrap()
    };
    assert_eq!(
        ids(&recall(&server, query, "all", None).await),
        ["local-hit"]
    );
    for (scope, expected) in [
        ("memory", vec!["global-hit"]),
        ("wiki", vec!["shared-wiki-hit"]),
        ("all", vec!["global-hit", "shared-wiki-hit"]),
    ] {
        let body = crate::facade_memory_ops::handle_tachi_memory(&server, search(scope, query))
            .await
            .unwrap();
        let result: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(ids(&result), expected, "{result}");
    }
    let mut ask: crate::tool_params::TachiMemoryParams = search("all", query);
    ask.action = "ask".into();
    let body = crate::facade_memory_ops::handle_tachi_memory(&server, ask)
        .await
        .unwrap();
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["evidence"].as_array().unwrap().len(), 2);
    assert_eq!(
        answer["cross_store"], false,
        "shared Wiki belongs to the global layer: {answer}"
    );
    let miss = crate::facade_memory_ops::handle_tachi_memory(
        &server,
        search("memory", "AbsentOpaqueNeedle"),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&miss).unwrap();
    assert_eq!(result["status"], "completed", "{result}");
    assert!(ids(&result).is_empty());
    let stored = server
        .with_global_store_read(|store| store.get("global-hit").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    assert_eq!(stored.access_count, 0);
}

#[tokio::test]
async fn workspace_recall_all_combines_global_memory_and_shared_wiki_before_lower_fallbacks() {
    let (server, _project) = make_server_with_project_fixture("recall-global-layer");
    let query = "GlobalLayerCombinedNeedle";
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-memory", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    fallback_config(&server, &["must-not-be-resolved"]);
    let before_memory = server
        .with_global_store_read(|store| store.get("global-memory").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();

    let without_shared = recall(&server, query, "all", None).await;
    assert_eq!(without_shared["status"], "completed", "{without_shared}");
    assert_eq!(
        ids(&without_shared),
        vec!["global-memory"],
        "{without_shared}"
    );

    let mut wiki = entry("shared-wiki", query, "/wiki/shared");
    wiki.metadata = json!({"lifecycle": "active"});
    named_library(&server, "wiki", &[wiki]);
    let before_wiki = server
        .with_named_project_store_read("wiki", |store| {
            store.get("shared-wiki").map_err(|e| e.to_string())
        })
        .unwrap()
        .unwrap();

    let response = recall(&server, query, "all", None).await;
    assert_eq!(response["status"], "completed", "{response}");
    assert_eq!(
        ids(&response),
        vec!["global-memory", "shared-wiki"],
        "{response}"
    );
    let found = rows(&response);
    assert_eq!(found[0]["store"], json!({"kind": "legacy_global"}));
    assert_eq!(
        found[1]["store"],
        json!({"kind": "named_project", "project": "wiki"})
    );
    let after_memory = server
        .with_global_store_read(|store| store.get("global-memory").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    let after_wiki = server
        .with_named_project_store_read("wiki", |store| {
            store.get("shared-wiki").map_err(|e| e.to_string())
        })
        .unwrap()
        .unwrap();
    for (before, after) in [(before_memory, after_memory), (before_wiki, after_wiki)] {
        assert_eq!(
            (after.access_count, after.last_access),
            (before.access_count, before.last_access),
            "global-layer fallback must not reinforce either library"
        );
    }
}

#[tokio::test]
async fn workspace_recall_global_layer_does_not_hide_a_shared_wiki_admission_error() {
    let (server, _project) = make_server_with_project_fixture("recall-global-error");
    let query = "GlobalLayerFailureNeedle";
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-hit", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let before_memory = server
        .with_global_store_read(|store| store.get("global-hit").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    let wiki = server
        .tachi_home_dir()
        .join("projects/wiki")
        .join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(wiki.parent().unwrap()).unwrap();
    let corrupt_wiki = b"not a SQLite database";
    std::fs::write(&wiki, corrupt_wiki).unwrap();
    fallback_config(&server, &["must-not-be-resolved"]);
    let lower_library = server
        .tachi_home_dir()
        .join("projects/must-not-be-resolved");
    assert!(!lower_library.exists());

    let response = recall(&server, query, "all", None).await;
    assert_eq!(response["status"], "partial", "{response}");
    assert!(rows(&response).is_empty(), "{response}");
    let section_error = &response["sections"][0]["error"];
    assert_eq!(section_error["kind"], "search_failure", "{response}");
    let error = section_error["message"].as_str().unwrap_or_else(|| {
        panic!("shared Wiki admission error must include its message: {response}")
    });
    assert!(error.contains("wiki"), "{response}");
    assert!(!error.contains("must-not-be-resolved"), "{response}");

    let after_memory = server
        .with_global_store_read(|store| store.get("global-hit").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (after_memory.access_count, after_memory.last_access),
        (before_memory.access_count, before_memory.last_access),
        "failed global-layer admission must not record a successful global recall"
    );
    assert_eq!(std::fs::read(&wiki).unwrap().as_slice(), corrupt_wiki);
    assert!(
        !lower_library.exists(),
        "a same-layer failure must not create a lower fallback library"
    );
}

#[tokio::test]
async fn workspace_recall_filters_local_results_before_falling_back_without_global_access_writes() {
    let (server, _project) = make_server_with_project_fixture("recall-filtered");
    let query = "WorkspaceFilteredNeedle";
    // A matching Wiki row is not a result for content_scope=memory.
    let mut local_wiki = entry("local-wiki", query, "/wiki/local");
    local_wiki.metadata = json!({"lifecycle": "active"});
    server
        .with_project_store(|store| store.upsert(&local_wiki).map_err(|e| e.to_string()))
        .unwrap();
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-result", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    fallback_config(&server, &["must-not-be-resolved"]);
    let before = server
        .with_global_store_read(|store| store.get("global-result").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();

    let response = recall(&server, query, "memory", None).await;
    assert_eq!(ids(&response), vec!["global-result"], "{response}");
    assert_eq!(
        rows(&response)[0]["store"],
        json!({"kind": "legacy_global"})
    );
    let after = server
        .with_global_store_read(|store| store.get("global-result").map_err(|e| e.to_string()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (after.access_count, after.last_access),
        (before.access_count, before.last_access)
    );
}

#[tokio::test]
async fn workspace_recall_configured_projects_are_ordered_lazy_and_read_only() {
    let server = make_server();
    let query = "OrderedFallbackNeedle";
    named_library(&server, "empty-first", &[]);
    named_library(
        &server,
        "winner-second",
        &[entry("named-result", query, "/notes/winner")],
    );
    fallback_config(
        &server,
        &["empty-first", "winner-second", "must-not-be-resolved"],
    );

    let response = recall(&server, query, "memory", None).await;
    assert_eq!(response["status"], "completed", "{response}");
    assert_eq!(ids(&response), vec!["named-result"], "{response}");
    assert_eq!(
        rows(&response)[0]["store"],
        json!({"kind": "named_project", "project": "winner-second"})
    );
    let stored = server
        .with_named_project_store_read("winner-second", |store| {
            store.get("named-result").map_err(|e| e.to_string())
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.access_count, 0,
        "fallback must not reinforce another library"
    );
}

#[tokio::test]
async fn workspace_recall_explicit_project_does_not_expand_even_on_empty() {
    let server = make_server();
    let query = "ExplicitOnlyNeedle";
    named_library(&server, "explicit-empty", &[]);
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-decoy", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    fallback_config(&server, &["must-not-be-resolved"]);
    let response = recall(&server, query, "memory", Some("explicit-empty")).await;
    assert_eq!(response["status"], "completed", "{response}");
    assert!(rows(&response).is_empty(), "{response}");

    assert!(response.get("recall_status").is_none(), "{response}");
    let missing = recall(&server, query, "memory", Some("unknown-explicit")).await;
    assert_eq!(missing["status"], "partial", "{missing}");
    assert!(rows(&missing).is_empty());
    assert!(missing.to_string().contains("unknown-explicit"));
}

#[tokio::test]
async fn workspace_recall_corrupt_current_library_is_an_error_not_a_global_miss() {
    let server = make_server();
    let query = "BrokenWorkspaceNeedle";
    let path = server
        .tachi_home_dir()
        .join("projects/broken-current")
        .join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"not a SQLite database").unwrap();
    server.set_session_identity(None, Some("broken-current".to_string()), None);
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-decoy", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();

    let response = recall(&server, query, "memory", None).await;
    assert_eq!(response["status"], "partial", "{response}");
    assert!(rows(&response).is_empty(), "{response}");
    assert!(response["sections"][0].get("error").is_some(), "{response}");
}

#[tokio::test]
async fn workspace_recall_wiki_falls_back_only_after_local_lifecycle_filtering() {
    let (server, _project) = make_server_with_project_fixture("wiki-recall-primary");
    let query = "WikiLifecycleFallbackNeedle";
    let mut pending = entry("local-pending", query, "/wiki/pending");
    pending.metadata = json!({"lifecycle": "pending_review"});
    server
        .with_project_store(|store| store.upsert(&pending).map_err(|e| e.to_string()))
        .unwrap();
    let mut active = entry("shared-active", query, "/wiki/active");
    active.metadata = json!({"lifecycle": "active"});
    named_library(&server, "wiki", &[active]);
    fallback_config(&server, &["must-not-be-resolved"]);
    let response = recall(&server, query, "wiki", None).await;
    assert_eq!(ids(&response), vec!["shared-active"], "{response}");
    assert_eq!(
        rows(&response)[0]["store"],
        json!({"kind": "named_project", "project": "wiki"})
    );
    let standalone = crate::wiki_ops::collect_wiki_search_value(
        &server,
        serde_json::from_value(json!({"query": query})).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        standalone["results"][0]["id"], "shared-active",
        "{standalone}"
    );
    assert_eq!(standalone["stores"].as_array().unwrap().len(), 2,
        "standalone Wiki must check current then shared, and stop before the invalid configured target");
}

#[tokio::test]
async fn workspace_recall_explicit_directory_reads_an_existing_library_without_registration() {
    let server = make_server();
    let fixture = crate::test_support::non_skipped_fixture_tempdir("recall-workspace-");
    let root = fixture.path().join("library-folder");
    let db = root.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let name = crate::path_utils::plan_c_dir_name_from_root(&root).unwrap();
    let query = "DirectoryFallbackNeedle";
    {
        let mut store = memcore::MemoryStore::open_with_label(db.to_str().unwrap(), &name).unwrap();
        store
            .upsert(&entry("directory-result", query, "/notes/directory"))
            .unwrap();
    }
    crate::project_db_ops::register_repo_local_manifest_entry_in_home(
        &db,
        &name,
        &server.tachi_home_dir(),
    )
    .unwrap();
    std::fs::write(
        server.tachi_home_dir().join("routing.json"),
        serde_json::to_vec(&json!({
            "fallback_workspaces": [root, fixture.path().join("must-not-be-resolved")]
        }))
        .unwrap(),
    )
    .unwrap();
    let manifest_path = server.tachi_home_dir().join("manifest.json");
    let before = std::fs::read(&manifest_path).unwrap();

    let response = recall(&server, query, "memory", None).await;
    assert_eq!(ids(&response), vec!["directory-result"], "{response}");
    assert_eq!(rows(&response)[0]["store"]["project"], name);
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        before,
        "reading a configured directory must not register or rewrite it"
    );
}

#[tokio::test]
async fn workspace_recall_missing_directory_library_is_error_and_never_created() {
    let server = make_server();
    let fixture = crate::test_support::non_skipped_fixture_tempdir("missing-recall-workspace-");
    let root = fixture.path().join("empty-folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        server.tachi_home_dir().join("routing.json"),
        serde_json::to_vec(&json!({
            "fallback_workspaces": [root]
        }))
        .unwrap(),
    )
    .unwrap();

    let response = recall(&server, "MissingDirectoryLibraryNeedle", "memory", None).await;
    assert_eq!(response["status"], "partial", "{response}");
    assert!(rows(&response).is_empty());
    assert!(
        !root.join(".tachi").exists(),
        "fallback lookup must not create a project DB"
    );
}

#[test]
fn workspace_recall_rejects_incompatible_hardlinked_alias_before_deduplication() {
    use crate::memory_search_ops::routing_config::WorkspaceRecallPlan;
    use crate::tool_params::StoreRef;
    let server = make_server();
    named_library(&server, "original", &[]);
    let projects = server.tachi_home_dir().join("projects");
    std::fs::create_dir_all(projects.join("hardlink-alias")).unwrap();
    std::fs::hard_link(
        projects.join("original").join(memcore::MEMORY_DB_FILENAME),
        projects
            .join("hardlink-alias")
            .join(memcore::MEMORY_DB_FILENAME),
    )
    .unwrap();
    let admission_error = server
        .with_named_project_store_read("hardlink-alias", |_| Ok(()))
        .expect_err("sharing an inode does not authorize another persistent role");
    fallback_config(&server, &["original", "hardlink-alias"]);
    let mut plan = WorkspaceRecallPlan::new(&server, None, false, true, false);
    assert!(matches!(
        plan.next(&server).unwrap().unwrap().store,
        StoreRef::LegacyGlobal
    ));
    assert_eq!(
        plan.next(&server).unwrap().unwrap().store,
        StoreRef::named("original")
    );
    assert_eq!(
        plan.next(&server)
            .err()
            .expect("an incompatible alias must not become a silent duplicate miss"),
        admission_error
    );
}

#[test]
fn workspace_recall_deduplicates_admitted_repository_compatibility_aliases() {
    use crate::memory_search_ops::routing_config::WorkspaceRecallPlan;
    use crate::tool_params::StoreRef;
    let server = make_server();
    let fixture = crate::test_support::non_skipped_fixture_tempdir("recall-alias-");
    let root = fixture.path().join("Repo");
    let db = root.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let canonical = crate::path_utils::plan_c_dir_name_from_root(&root).unwrap();
    let compatibility = crate::path_utils::plan_c_previous_dir_name_from_root(&root).unwrap();
    assert_ne!(canonical, compatibility);
    drop(memcore::MemoryStore::open_with_label(db.to_str().unwrap(), &canonical).unwrap());
    crate::project_db_ops::register_repo_local_manifest_entry_in_home(
        &db,
        &canonical,
        &server.tachi_home_dir(),
    )
    .unwrap();
    for name in [&canonical, &compatibility] {
        server
            .with_named_project_store_read(name, |_| Ok(()))
            .expect("both repository-derived names must pass normal role admission");
    }
    let before_db = std::fs::read(&db).unwrap();
    let manifest_path = server.tachi_home_dir().join("manifest.json");
    let before_manifest = std::fs::read(&manifest_path).unwrap();
    fallback_config(&server, &[&canonical, &compatibility]);
    let mut plan = WorkspaceRecallPlan::new(&server, None, false, true, false);
    assert!(matches!(
        plan.next(&server).unwrap().unwrap().store,
        StoreRef::LegacyGlobal
    ));
    assert_eq!(
        plan.next(&server).unwrap().unwrap().store,
        StoreRef::named(canonical)
    );
    assert!(
        plan.next(&server).unwrap().is_none(),
        "an admitted compatibility alias must not repeat the same physical library"
    );
    assert_eq!(std::fs::read(&db).unwrap(), before_db);
    assert_eq!(std::fs::read(&manifest_path).unwrap(), before_manifest);
}

#[tokio::test]
async fn workspace_recall_does_not_discover_unconfigured_projects_from_query_text() {
    let server = make_server();
    let project = "unconfigured-library";
    let query = "NoImplicitLibraryScanNeedle";
    named_library(
        &server,
        project,
        &[entry("unconfigured-result", query, "/notes/unconfigured")],
    );
    let response = recall(&server, &format!("{query} {project}"), "memory", None).await;
    assert_eq!(response["status"], "completed", "{response}");
    assert_eq!(response["recall_status"], "partial", "{response}");
    assert!(
        rows(&response).is_empty(),
        "query text must not grant a project a fallback slot: {response}"
    );
}

#[tokio::test]
async fn workspace_recall_unbound_exposes_partial_coverage_even_with_global_and_wiki_hits() {
    use crate::facade_memory_ops::{handle_tachi_memory, handle_tachi_memory_with_resources};

    let server = make_server();
    let query = "UnboundCoverageNeedle";
    server
        .with_global_store(|store| {
            store
                .upsert(&entry("global-hit", query, "/notes/global"))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let mut wiki = entry("wiki-hit", query, "/wiki/shared");
    wiki.metadata = json!({"lifecycle": "active"});
    named_library(&server, "wiki", &[wiki]);

    for action in ["search", "ask", "briefing"] {
        let mut request = json!({"action": action, "query": query});
        let (body, _) = handle_tachi_memory_with_resources(
            &server,
            serde_json::from_value(request.clone()).unwrap(),
            None,
        )
        .await
        .unwrap();
        let result: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(result["status"], "completed", "{body}");
        assert_eq!(result["recall_status"], "partial", "{body}");
        let message = result["coverage_warning"].as_str().unwrap();
        assert!(
            message.contains("project memory was not searched")
                && message.contains("project=<registered name or absolute workspace directory>"),
            "{body}"
        );
        match action {
            "search" => assert_eq!(ids(&result), ["global-hit", "wiki-hit"]),
            "ask" => assert!(!result["evidence"].as_array().unwrap().is_empty(), "{body}"),
            _ => assert!(
                result["memories"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
                    || result["wiki"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty()),
                "{body}"
            ),
        }
        request["format"] = json!("markdown");
        let markdown =
            handle_tachi_memory(&server, serde_json::from_value(request.clone()).unwrap())
                .await
                .unwrap();
        let notice = markdown.lines().nth(1).unwrap();
        assert!(
            notice.contains("recall_status: partial") && notice.contains(message),
            "{markdown}"
        );

        if action != "briefing" {
            request["format"] = json!("json");
            request["read_library"] = json!("global");
            let body = handle_tachi_memory(&server, serde_json::from_value(request).unwrap())
                .await
                .unwrap();
            let global: Value = serde_json::from_str(&body).unwrap();
            assert!(
                global.get("recall_status").is_none() && global.get("coverage_warning").is_none(),
                "{body}"
            );
        }
    }
}
