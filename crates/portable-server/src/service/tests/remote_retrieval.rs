use super::*;
use crate::{build_server, config::Config, run_backfill};
use axum::{routing::post, Json, Router};
use serde_json::Value;

#[tokio::test]
async fn voyage_save_search_and_maintenance_share_native_vectors() {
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
