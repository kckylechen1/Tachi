use super::*;
use crate::{build_server, config::Config, run_backfill};
use axum::{routing::post, Json, Router};
use serde_json::Value;

async fn voyage_fixture() -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let embed = move |Json(body): Json<Value>| async move {
        log.lock().unwrap().push(body.clone());
        let data: Vec<_> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, _)| json!({"index":index,"embedding":vec![1.;1024]}))
            .collect();
        Json(json!({"data":data}))
    };
    let log = calls.clone();
    let rerank = move |Json(body): Json<Value>| async move {
        log.lock().unwrap().push(body.clone());
        let data: Vec<_> = (0..body["documents"].as_array().unwrap().len())
            .rev()
            .map(|index| json!({"index":index,"relevance_score":index as f64}))
            .collect();
        Json(json!({"data":data}))
    };
    let app = Router::new()
        .route("/v1/embeddings", post(embed))
        .route("/v1/rerank", post(rerank));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, calls, task)
}

#[tokio::test]
async fn update_ordinary_memory_reembeds_document_and_keeps_committed_failures_pending() {
    use portable_kernel::model_api::{Embedder, EmbeddingSpec, InputKind, ModelError, ModelFuture};

    struct Documents(Mutex<Vec<String>>);
    impl Embedder for Documents {
        fn spec(&self) -> EmbeddingSpec {
            EmbeddingSpec {
                provider: "fixture".into(),
                model: "test".into(),
                dimensions: 1024,
                input_version: 1,
            }
        }
        fn embed<'a>(
            &'a self,
            texts: &'a [String],
            kind: InputKind,
        ) -> ModelFuture<'a, Vec<Vec<f32>>> {
            Box::pin(async move {
                assert_eq!(kind, InputKind::Document);
                self.0.lock().unwrap().extend_from_slice(texts);
                if texts[0] == "provider down" {
                    return Err(ModelError::Timeout);
                }
                Ok(vec![vec![1.; 1024]; texts.len()])
            })
        }
    }
    let calls = Arc::new(Documents(Mutex::default()));
    let mut server = boot(None, "default");
    server.retrieval.providers.embedder = Some(calls.clone());
    server.retrieval.input.summary_first = true;
    let mut note = save_params("original body", "/notes");
    note.id = Some("cas".into());
    server.save(Parameters(note.clone())).await.unwrap();
    for request in [
        json!({"action":"update","id":"cas","expected_revision":1,"text":"changed body"}),
        json!({"action":"update","id":"cas","expected_revision":2,"summary":"new summary"}),
        json!({"action":"update","id":"cas","expected_revision":3,"keywords":["fruit"]}),
    ] {
        server
            .hapi_memory(Parameters(serde_json::from_value(request).unwrap()))
            .await
            .unwrap();
    }
    assert_eq!(
        *calls.0.lock().unwrap(),
        ["original body", "changed body", "new summary"]
    );
    let status = |server: &PortableServer| {
        server
            .retrieval
            .status(&server.stores.global.store, false)
            .unwrap()
    };
    assert_eq!(status(&server).pending, 0);
    server.retrieval.policy.embed_on_save = false;
    note.text = Some("changed body".into());
    note.summary = Some("unembedded summary".into());
    server.save(Parameters(note)).await.unwrap();
    assert_eq!(status(&server).pending, 1);
    server.retrieval.policy.embed_on_save = true;
    let receipt = server
        .hapi_memory(Parameters(
            serde_json::from_value(json!({
                "action":"update", "id":"cas", "summary":"provider down", "expected_revision":5
            }))
            .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap()["revision"],
        6
    );
    assert_eq!(calls.0.lock().unwrap()[3], "provider down");
    assert_eq!(status(&server).pending, 1);
}

#[tokio::test]
async fn voyage_secret_inputs_never_reach_http() {
    let (url, calls, task) = voyage_fixture().await;
    let config = Config::parse(Vec::new(), |key| match key {
        "VOYAGE_BASE_URL" => Some(url.clone()),
        "VOYAGE_API_KEY" => Some("local-test".into()),
        _ => None,
    })
    .unwrap();
    let server = build_server(config).unwrap();
    let search = |query: String| {
        server.search(Parameters(SearchParams {
            query,
            ..Default::default()
        }))
    };
    for (i, secret) in [
        "sk-abcdefghijklmnopqrstuvwxyz123456",
        "voy-abcdefghijklmnopqrstuvwxyz123456",
        "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
        "AKIAIOSFODNN7EXAMPLE",
        "Authorization: Bearer synthetic-token",
    ]
    .into_iter()
    .enumerate()
    {
        let text = format!("orchard {secret}");
        let mut note = save_params(&text, "/notes");
        let id = format!("orchard-{i}");
        note.id = Some(id.clone());
        let receipt = server.save(Parameters(note)).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&receipt).unwrap()["persisted"],
            true
        );
        let hits: Value = serde_json::from_str(&search(text).await.unwrap()).unwrap();
        assert!(hits
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["entry"]["id"] == id));
    }
    assert!(calls.lock().unwrap().is_empty());
    // Only the clean query may be embedded. Its secret candidates block the whole rerank.
    let hits: Value = serde_json::from_str(&search("orchard".into()).await.unwrap()).unwrap();
    assert!(!hits.as_array().unwrap().is_empty());
    let report = server
        .retrieval
        .backfill(&server.stores.global.store, Default::default())
        .await
        .unwrap();
    assert_eq!((report.attempted, report.skipped_policy), (0, 5));
    let log = calls.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["input_type"], "query");
    assert_eq!(log[0]["input"], json!(["orchard"]));
    task.abort();
}

#[tokio::test]
async fn voyage_save_search_and_maintenance_share_native_vectors() {
    let (url, calls, task) = voyage_fixture().await;
    let directory = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("notes.db");
    let config = |mode: &str, key: bool, flags: &[&str]| {
        Config::parse(flags.iter().map(|s| s.to_string()), |name| match name {
            "PORTABLE_MEMORY_DB" => Some(path.to_str().unwrap().to_owned()),
            "VOYAGE_BASE_URL" => Some(url.clone()),
            "VOYAGE_API_KEY" if key => Some("local-test".into()),
            "VOYAGE_EMBEDDING_MODEL" => Some("mock-embed".into()),
            "VOYAGE_RERANK_MODEL" => Some("mock-rank".into()),
            "PORTABLE_RETRIEVAL_MODE" => Some(mode.into()),
            _ => None,
        })
        .unwrap()
    };
    for (mode, key) in [("offline", true), ("auto", false), ("auto", true)] {
        let server = build_server(config(mode, key, &[])).unwrap();
        let remote = key && mode == "auto";
        let mut note = save_params("distant orchard", "/notes");
        note.id = Some(format!("{mode}-{key}"));
        let receipt = server.save(Parameters(note)).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&receipt).unwrap()["persisted"],
            true
        );
        let hits = server
            .search(Parameters(SearchParams {
                query: "orchard".into(),
                top_k: Some(1),
                ..Default::default()
            }))
            .await
            .unwrap();
        let hits: Value = serde_json::from_str(&hits).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        if remote {
            let log = calls.lock().unwrap();
            assert_eq!(log.len(), 3);
            assert_eq!(
                log[0],
                json!({"input":["distant orchard"],"input_type":"document","model":"mock-embed"})
            );
            assert_eq!(log[1]["input_type"], "query");
            assert_eq!(log[2]["model"], "mock-rank");
            assert_eq!(log[2]["top_k"], 3);
        } else {
            assert!(calls.lock().unwrap().is_empty())
        }
    }
    let dry = config("auto", true, &["--backfill-dry-run"]);
    let report = run_backfill(&dry, dry.backfill.clone().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (report.eligible, report.pending, report.attempted),
        (3, 2, 0)
    );
    assert_eq!(calls.lock().unwrap().len(), 3);
    let fill = config(
        "auto",
        true,
        &[
            "--backfill-embeddings",
            "--backfill-limit",
            "2",
            "--backfill-batch-size",
            "1",
        ],
    );
    assert_eq!(
        run_backfill(&fill, fill.backfill.clone().unwrap())
            .await
            .unwrap()
            .written,
        2
    );
    assert_eq!(
        run_backfill(&dry, dry.backfill.clone().unwrap())
            .await
            .unwrap()
            .pending,
        0
    );
    assert_eq!(calls.lock().unwrap().len(), 5);
    task.abort();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn voyage_timeout_leaves_the_save_pending_for_backfill() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Keep the socket open without responding until the client's deadline.
    let config = Config::parse(Vec::new(), |key| match key {
        "VOYAGE_BASE_URL" => Some(url.clone()),
        "VOYAGE_API_KEY" => Some("local-test".into()),
        "PORTABLE_REMOTE_TIMEOUT_MS" => Some("50".into()),
        _ => None,
    })
    .unwrap();
    let server = build_server(config).unwrap();
    let save = server.save(Parameters(save_params("pending document", "/notes")));
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(3), save)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&receipt).unwrap()["persisted"],
        true
    );
    assert_eq!(
        server
            .retrieval
            .status(&server.stores.global.store, false)
            .unwrap()
            .pending,
        1
    );
}

#[tokio::test]
async fn pooled_search_preserves_the_callers_access_policy() {
    let dir = crate::typed_startup_tests::TestDir::new();
    let path = dir.path().join("pooled.db");
    let config = Config::parse(
        vec!["--global-db".into(), path.display().to_string()],
        |_| None,
    )
    .unwrap();
    let server = build_server(config).unwrap();
    let mut note = save_params("cedar orchard", "/notes");
    note.id = Some("cedar".into());
    server.save(Parameters(note)).await.unwrap();
    let handle = &server.stores.global;
    let readers = handle.readers.as_ref().expect("file store has a read pool");
    for record_access in [false, true] {
        let hits = server
            .retrieval
            .search_with_read_pool(
                readers,
                &handle.store,
                "orchard",
                SearchOptions {
                    record_access,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        let row = handle.read(|db| db.get("cedar")).unwrap().unwrap();
        let expected = i64::from(record_access);
        assert_eq!((row.access_count, row.scored_count), (expected, expected));
    }
}
