use super::*;
use tachi_params::{TagMatchMode, MAX_FACADE_TOP_K};

fn seed_filtered_entry(
    store: &mut memcore::MemoryStore,
    id: &str,
    path: &str,
    category: &str,
    keywords: &[&str],
    timestamp: &str,
    text: &str,
) {
    let mut entry = make_entry(id);
    entry.path = path.to_string();
    entry.category = category.to_string();
    entry.keywords = keywords.iter().map(|s| s.to_string()).collect();
    entry.timestamp = timestamp.to_string();
    entry.text = text.to_string();
    entry.summary = format!("Summary for {id}");
    store.upsert(&entry).expect("seed entry");
}

#[tokio::test]
async fn tachi_memory_list_paginates_clamps_limit_and_does_not_increment_access() {
    let (server, _) = crate::tests::make_server_with_project_fixture("list-pagination");
    server
        .with_global_store(|store| {
            seed_filtered_entry(
                store,
                "g-1",
                "/notes/page/g1",
                "fact",
                &["rust"],
                "2026-05-01T10:00:00.000Z",
                "global note one",
            );
            seed_filtered_entry(
                store,
                "g-2",
                "/notes/page/g2",
                "fact",
                &["rust"],
                "2026-05-03T10:00:00.000Z",
                "global note two",
            );
            Ok::<(), String>(())
        })
        .unwrap();
    server
        .with_project_store(|store| {
            seed_filtered_entry(
                store,
                "p-1",
                "/notes/page/p1",
                "fact",
                &["rust"],
                "2026-05-02T10:00:00.000Z",
                "project note one",
            );
            seed_filtered_entry(
                store,
                "p-2",
                "/notes/page/p2",
                "fact",
                &["rust"],
                "2026-05-04T10:00:00.000Z",
                "project note two",
            );
            Ok::<(), String>(())
        })
        .unwrap();

    // First page: limit=2, offset=0 -> newest two across project + global
    let mut page1_params = tachi_memory_params("list");
    page1_params.path_prefix = Some("/notes/page".to_string());
    page1_params.limit = Some(2);
    page1_params.offset = 0;
    let page1: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, page1_params)
            .await
            .expect("list page 1"),
    )
    .expect("page 1 JSON");
    assert_eq!(page1["total"], json!(4));
    assert_eq!(page1["limit"], json!(2));
    assert_eq!(page1["offset"], json!(0));
    assert_eq!(page1["has_more"], json!(true));
    let ids1: Vec<&str> = page1["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids1, vec!["p-2", "g-2"]);

    // Second page: limit=2, offset=2 -> remaining two, has_more=false
    let mut page2_params = tachi_memory_params("list");
    page2_params.path_prefix = Some("/notes/page".to_string());
    page2_params.limit = Some(2);
    page2_params.offset = 2;
    let page2: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, page2_params)
            .await
            .expect("list page 2"),
    )
    .expect("page 2 JSON");
    assert_eq!(page2["total"], json!(4));
    assert_eq!(page2["limit"], json!(2));
    assert_eq!(page2["offset"], json!(2));
    assert_eq!(page2["has_more"], json!(false));
    let ids2: Vec<&str> = page2["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids2, vec!["p-1", "g-1"]);

    // Limit clamping to MAX_FACADE_TOP_K
    let mut clamp_params = tachi_memory_params("list");
    clamp_params.path_prefix = Some("/notes/page".to_string());
    clamp_params.limit = Some(MAX_FACADE_TOP_K + 500);
    let clamped: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, clamp_params)
            .await
            .expect("clamped list"),
    )
    .expect("clamped JSON");
    assert_eq!(clamped["limit"], json!(MAX_FACADE_TOP_K));

    // Verify action="list" never increments access_count or last_access
    server
        .with_global_store_read(|store| {
            let g2 = store.get("g-2").unwrap().unwrap();
            assert_eq!(g2.access_count, 0, "list must not increment access_count");
            assert!(g2.last_access.is_none(), "list must not set last_access");
            Ok::<(), String>(())
        })
        .unwrap();
    server
        .with_project_store_read(|store| {
            let p2 = store.get("p-2").unwrap().unwrap();
            assert_eq!(p2.access_count, 0, "list must not increment access_count");
            assert!(p2.last_access.is_none(), "list must not set last_access");
            Ok::<(), String>(())
        })
        .unwrap();
}

#[tokio::test]
async fn tachi_memory_list_and_search_filter_by_tags_category_and_date_range() {
    let server = make_server();
    server
        .with_global_store(|store| {
            seed_filtered_entry(
                store,
                "m-rust-mcp-decision",
                "/notes/filter/a",
                "decision",
                &["rust", "mcp"],
                "2026-06-10T12:00:00.000Z",
                "Architecture decision about rust mcp server routing.",
            );
            seed_filtered_entry(
                store,
                "m-rust-only-fact",
                "/notes/filter/b",
                "fact",
                &["rust"],
                "2026-06-15T12:00:00.000Z",
                "Fact about rust borrow checker and memory routing.",
            );
            seed_filtered_entry(
                store,
                "m-python-decision",
                "/notes/filter/c",
                "decision",
                &["python"],
                "2026-06-20T12:00:00.000Z",
                "Architecture decision about python tooling routing.",
            );
            Ok::<(), String>(())
        })
        .unwrap();

    // 1. list with tag_match=any (default) via JSON `tags` alias
    let list_any: TachiMemoryParams = serde_json::from_value(json!({
        "action": "list",
        "path_prefix": "/notes/filter",
        "tags": ["rust", "python"],
        "tag_match": "any"
    }))
    .expect("deserialize list with tags alias");
    let res_any: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, list_any)
            .await
            .expect("list any"),
    )
    .unwrap();
    assert_eq!(res_any["total"], json!(3));

    // 2. list with tag_match=all
    let list_all: TachiMemoryParams = serde_json::from_value(json!({
        "action": "list",
        "path_prefix": "/notes/filter",
        "tags": ["rust", "mcp"],
        "tag_match": "all"
    }))
    .expect("deserialize list all");
    let res_all: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, list_all)
            .await
            .expect("list all"),
    )
    .unwrap();
    assert_eq!(res_all["total"], json!(1));
    assert_eq!(res_all["rows"][0]["id"], json!("m-rust-mcp-decision"));

    // 3. list with category + date window (inclusive YYYY-MM-DD bounds)
    let mut list_cat_date = tachi_memory_params("list");
    list_cat_date.path_prefix = Some("/notes/filter".to_string());
    list_cat_date.category = Some("decision".to_string());
    list_cat_date.after = Some("2026-06-12".to_string());
    list_cat_date.before = Some("2026-06-20".to_string());
    let res_cat_date: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, list_cat_date)
            .await
            .expect("list category+date"),
    )
    .unwrap();
    assert_eq!(res_cat_date["total"], json!(1));
    assert_eq!(res_cat_date["rows"][0]["id"], json!("m-python-decision"));

    // 4. Filter-only search (query omitted) with category + tag_match=all
    let search_filter_only: TachiMemoryParams = serde_json::from_value(json!({
        "action": "search",
        "content_scope": "memory",
        "path_prefix": "/notes/filter",
        "tags": ["rust", "mcp"],
        "tag_match": "all",
        "category": "decision",
        "after": "2026-06-01",
        "before": "2026-06-12"
    }))
    .expect("deserialize filter-only search");
    let search_res: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, search_filter_only)
            .await
            .expect("filter-only search"),
    )
    .unwrap();
    let search_ids: Vec<&str> = search_res["sections"][0]["rows"]
        .as_array()
        .expect("search section rows")
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        search_ids,
        vec!["m-rust-mcp-decision"],
        "filter-only search response: {search_res:#}"
    );

    // 5. Query + structured filters narrow lexical search results
    let mut search_with_query = tachi_memory_params("search");
    search_with_query.format = Some("json".to_string());
    search_with_query.query = Some("rust routing".to_string());
    search_with_query.content_scope = Some("memory".to_string());
    search_with_query.path_prefix = Some("/notes/filter".to_string());
    search_with_query.category = Some("fact".to_string());
    search_with_query.keywords = vec!["rust".to_string()];
    search_with_query.tag_match = Some(TagMatchMode::All);
    let query_res: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, search_with_query)
            .await
            .expect("query+filter search"),
    )
    .unwrap();
    let query_ids: Vec<&str> = query_res["sections"][0]["rows"]
        .as_array()
        .expect("query search section rows")
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        query_ids,
        vec!["m-rust-only-fact"],
        "query+filter search response: {query_res:#}"
    );
}

#[tokio::test]
async fn tachi_memory_list_and_search_reject_invalid_date_bounds() {
    let server = make_server();

    // Invalid timestamp format on list
    let mut bad_list = tachi_memory_params("list");
    bad_list.after = Some("not-a-date".to_string());
    let err = crate::facade_memory_ops::handle_tachi_memory(&server, bad_list)
        .await
        .expect_err("invalid after timestamp must fail");
    assert!(
        err.contains("timestamp") && err.contains("not-a-date"),
        "unexpected error: {err}"
    );

    // Inverted range (after > before) on list
    let mut inverted_list = tachi_memory_params("list");
    inverted_list.after = Some("2026-07-10".to_string());
    inverted_list.before = Some("2026-07-01".to_string());
    let err = crate::facade_memory_ops::handle_tachi_memory(&server, inverted_list)
        .await
        .expect_err("after > before must fail on list");
    assert!(
        err.contains("after") && err.contains("before"),
        "unexpected error: {err}"
    );

    // Inverted range (after > before) on search
    let mut inverted_search = tachi_memory_params("search");
    inverted_search.content_scope = Some("memory".to_string());
    inverted_search.after = Some("2026-07-10T00:00:00Z".to_string());
    inverted_search.before = Some("2026-07-01T00:00:00Z".to_string());
    let err = crate::facade_memory_ops::handle_tachi_memory(&server, inverted_search)
        .await
        .expect_err("after > before must fail on search");
    assert!(
        err.contains("after") && err.contains("before"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn tachi_memory_list_applies_agent_role_sandbox_before_total_and_pagination() {
    let server = make_server();
    server
        .with_global_store(|store| {
            seed_filtered_entry(
                store,
                "sb-public-1",
                "/notes/public/one",
                "fact",
                &["sandbox"],
                "2026-06-01T00:00:00.000Z",
                "public note one",
            );
            seed_filtered_entry(
                store,
                "sb-secret-1",
                "/notes/secret/one",
                "fact",
                &["sandbox"],
                "2026-06-02T00:00:00.000Z",
                "secret note one",
            );
            seed_filtered_entry(
                store,
                "sb-public-2",
                "/notes/public/two",
                "fact",
                &["sandbox"],
                "2026-06-03T00:00:00.000Z",
                "public note two",
            );
            store
                .set_sandbox_rule("restricted-role", "/notes/secret", "deny")
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        })
        .unwrap();

    let mut params = tachi_memory_params("list");
    params.path_prefix = Some("/notes".to_string());
    params.agent_role = Some("restricted-role".to_string());
    params.limit = Some(1);
    params.offset = 0;

    let res: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .expect("sandboxed list"),
    )
    .unwrap();
    // Total must reflect only the 2 allowed entries, NOT 3.
    assert_eq!(res["total"], json!(2));
    assert_eq!(res["has_more"], json!(true));
    assert_eq!(res["rows"][0]["id"], json!("sb-public-2"));

    // Offset 1 returns the second public entry and has_more=false.
    let mut page2 = tachi_memory_params("list");
    page2.path_prefix = Some("/notes".to_string());
    page2.agent_role = Some("restricted-role".to_string());
    page2.limit = Some(1);
    page2.offset = 1;
    let res2: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, page2)
            .await
            .expect("sandboxed list page 2"),
    )
    .unwrap();
    assert_eq!(res2["total"], json!(2));
    assert_eq!(res2["has_more"], json!(false));
    assert_eq!(res2["rows"][0]["id"], json!("sb-public-1"));
}

#[tokio::test]
async fn tachi_search_preserves_wiki_category_prefix_routing() {
    let (server, _) = crate::tests::make_server_with_project_fixture("wiki");
    server
        .with_project_store(|store| {
            let mut eng = make_entry("wiki-eng-1");
            eng.path = "/wiki/engineering/routing-guide".to_string();
            eng.category = "other".to_string();
            eng.text = "WikiCategoryPrefixNeedle engineering routing guide.".to_string();
            eng.summary = "Engineering routing guide".to_string();
            eng.metadata = json!({"lifecycle": "active"});
            store.upsert(&eng).map_err(|e| e.to_string())?;

            let mut ops = make_entry("wiki-ops-1");
            ops.path = "/wiki/ops/routing-guide".to_string();
            ops.category = "other".to_string();
            ops.text = "WikiCategoryPrefixNeedle ops routing guide.".to_string();
            ops.summary = "Ops routing guide".to_string();
            ops.metadata = json!({"lifecycle": "active"});
            store.upsert(&ops).map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        })
        .unwrap();

    let params: TachiMemoryParams = serde_json::from_value(json!({
        "action": "search",
        "query": "WikiCategoryPrefixNeedle",
        "content_scope": "wiki",
        "category": "engineering"
    }))
    .expect("deserialize wiki category search");
    let res: Value = serde_json::from_str(
        &crate::facade_memory_ops::handle_tachi_memory(&server, params)
            .await
            .expect("wiki category search"),
    )
    .unwrap();
    let ids: Vec<&str> = res["sections"][0]["rows"]
        .as_array()
        .expect("wiki search section rows")
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["wiki-eng-1"],
        "wiki category must still route via /wiki/<category> prefix without being dropped by memory category equality: {res:#}"
    );
}
