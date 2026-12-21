use serde_json::{json, Value};
use tachi_model_api::{Embedder, InputKind, ModelError, RankedDocument, Reranker};
use tachi_model_http::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

fn client(listener: &TcpListener, timeout_ms: u64) -> VoyageClient {
    let key = SecretString::new("private-key".into());
    assert!(!format!("{key:?}").contains("private-key"));
    VoyageClient::new(
        VoyageConfig {
            base_url: format!("http://{}/", listener.local_addr().unwrap()),
            embedding_model: "voyage-3".into(),
            rerank_model: "rerank-3".into(),
            dimensions: 2,
            timeout_ms,
        },
        key,
    )
    .unwrap()
}

async fn mock(status: u16, body: &str) -> (VoyageClient, tokio::task::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client(&listener, 5000);
    let response=format!("HTTP/1.1 {status} Mock\r\nRetry-After: 7\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
    let task = tokio::spawn(async move {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let mut request = String::new();
        stream.read_line(&mut request).await.unwrap();
        let mut headers = std::collections::HashMap::new();
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (key, value) = line.split_once(':').unwrap();
            headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut data = vec![0; headers["content-length"].parse().unwrap()];
        stream.read_exact(&mut data).await.unwrap();
        stream.write_all(response.as_bytes()).await.unwrap();
        assert_eq!(headers["authorization"], "Bearer private-key");
        assert_eq!(headers["content-type"], "application/json");
        (request, serde_json::from_slice(&data).unwrap())
    });
    (client, task)
}

#[tokio::test]
async fn embedding_and_rerank_wire_contract() {
    for (kind, name) in [
        (InputKind::Document, "document"),
        (InputKind::Query, "query"),
    ] {
        let (api, request) = mock(200, r#"{"data":[{"embedding":[1,2]}]}"#).await;
        let embedder: &dyn Embedder = &api;
        assert_eq!(
            embedder.embed(&["text".into()], kind).await.unwrap(),
            vec![vec![1., 2.]]
        );
        assert_eq!(
            request.await.unwrap(),
            (
                "POST /v1/embeddings HTTP/1.1\r\n".into(),
                json!({"input":["text"],"model":"voyage-3","input_type":name})
            )
        );
    }
    let (api, request) = mock(200, r#"{"data":[{"index":1,"relevance_score":0.75}]}"#).await;
    let reranker: &dyn Reranker = &api;
    assert_eq!(
        reranker
            .rerank("q", &["one".into(), " ".into(), "two".into()], 10)
            .await
            .unwrap(),
        vec![RankedDocument {
            index: 2,
            score: 0.75
        }]
    );
    assert_eq!(
        request.await.unwrap(),
        (
            "POST /v1/rerank HTTP/1.1\r\n".into(),
            json!({"model":"rerank-3","query":"q","documents":["one","two"],"top_k":2})
        )
    );
}

#[tokio::test]
async fn failures_are_typed_and_redacted() {
    use ModelError::*;
    for (status, body, expected) in [
        (401, "private-body", Unauthorized),
        (403, "private-body", Unauthorized),
        (
            429,
            "private-body",
            RateLimited {
                retry_after_ms: Some(7000),
            },
        ),
        (413, "private-body", InputTooLarge),
        (500, "private-body", Transport),
        (200, "private-body", InvalidResponse),
        (
            200,
            r#"{"data":[{"embedding":[1]}]}"#,
            DimensionMismatch {
                expected: 2,
                actual: 1,
            },
        ),
    ] {
        let (api, request) = mock(status, body).await;
        let error = api
            .embed(&["x".into()], InputKind::Query)
            .await
            .unwrap_err();
        request.await.unwrap();
        assert_eq!(error, expected);
        assert!(!error.to_string().contains("private"));
    }
    for body in [
        "[]",
        r#"{"data":[[0,1]]}"#,
        r#"{"data":[{"index":1,"relevance_score":1}]}"#,
    ] {
        let (api, request) = mock(200, body).await;
        assert_eq!(
            api.rerank("q", &["x".into()], 1).await,
            Err(InvalidResponse)
        );
        request.await.unwrap();
    }
}

#[tokio::test]
async fn stalled_server_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = client(&listener, 100);
    assert_eq!(
        api.embed(&["x".into()], InputKind::Query).await,
        Err(ModelError::Timeout)
    );
    drop(listener);
    assert_eq!(
        api.embed(&["x".into()], InputKind::Query).await,
        Err(ModelError::Transport)
    );
}

#[test]
fn strict_batch_validation() {
    let body = json!({"data":[{"index":0,"embedding":vec![1;1024]}]}).to_string();
    assert_eq!(parse_batch(&body, 1, 1024).unwrap()[0].len(), 1024);
    for body in [
        json!([[{"embedding":[1]}]]),
        json!({"data":[[0,[1]]]}),
        json!({"data":[{"index":null,"embedding":[1]}]}),
        json!({"data":[{"index":1,"embedding":[1]}]}),
        json!({"data":[{"embedding":[1e100]}]}),
        json!({"data":[]}),
    ] {
        assert_eq!(
            ModelError::from(parse_batch(&body.to_string(), 1, 1).unwrap_err()),
            ModelError::InvalidResponse
        );
    }
}

#[test]
fn refuses_plaintext_voyage_and_url_credentials() {
    for base_url in [
        "http://API.VoyageAI.com.:80",
        "https://user:pass@example.com",
    ] {
        let result = VoyageClient::new(
            VoyageConfig {
                base_url: base_url.into(),
                embedding_model: "embed".into(),
                rerank_model: "rank".into(),
                dimensions: 1024,
                timeout_ms: 5000,
            },
            SecretString::new("private".into()),
        );
        assert!(matches!(result, Err(ModelError::NotConfigured)));
    }
}

#[tokio::test]
async fn oversized_body_is_rejected_before_parsing() {
    let mut response = String::from(r#"{"data":[{"embedding":[1,2]}]}"#);
    response.push_str(&" ".repeat(MAX_UPSTREAM_RESPONSE_BYTES));
    let (api, request) = mock(200, &response).await;
    assert_eq!(
        api.embed(&["x".into()], InputKind::Document).await,
        Err(ModelError::InvalidResponse)
    );
    request.await.unwrap();
    assert_eq!(
        redact_provider_response("private"),
        "provider response redacted (7 bytes)"
    );
}
