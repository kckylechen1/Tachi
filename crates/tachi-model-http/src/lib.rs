//! Stateless Voyage transport. Callers own credential selection and retries.
mod body;
mod embedding;
mod rerank;

pub use body::*;
pub use embedding::*;
pub use rerank::*;

use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::Duration;
use tachi_model_api::{
    Embedder, EmbeddingSpec, InputKind, ModelError, ModelFuture, RankedDocument, Reranker,
};
use zeroize::Zeroizing;

pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

pub struct VoyageConfig {
    /// API root, excluding the /v1 path.
    pub base_url: String,
    pub embedding_model: String,
    pub rerank_model: String,
    pub dimensions: usize,
    pub timeout_ms: u64,
}

pub struct VoyageClient {
    client: Client,
    config: VoyageConfig,
    credential: SecretString,
}

/// Keep header receipt separate from body completion for connection health accounting.
pub async fn send(
    client: &Client,
    endpoint: &str,
    token: &str,
    timeout: Duration,
    body: &Value,
) -> reqwest::Result<reqwest::Response> {
    client
        .post(endpoint)
        .timeout(timeout)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
}

pub struct VoyageResponse {
    pub status: StatusCode,
    pub retry_after_header: Option<String>,
    pub text: String,
}

impl VoyageResponse {
    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_header.as_deref()?.parse().ok()
    }
    pub fn error(&self) -> Option<ModelError> {
        match self.status.as_u16() {
            200..=299 => None,
            401 | 403 => Some(ModelError::Unauthorized),
            429 => Some(ModelError::RateLimited {
                retry_after_ms: self.retry_after_seconds().map(|s| s.saturating_mul(1000)),
            }),
            408 | 504 => Some(ModelError::Timeout),
            413 => Some(ModelError::InputTooLarge),
            _ => Some(ModelError::Transport),
        }
    }
}

pub async fn read_response(
    response: reqwest::Response,
) -> Result<VoyageResponse, ResponseBodyError> {
    let status = response.status();
    let retry_after_header = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = read_upstream_body(response).await?;
    Ok(VoyageResponse {
        status,
        retry_after_header,
        text,
    })
}

fn transport(error: reqwest::Error) -> ModelError {
    if error.is_timeout() {
        ModelError::Timeout
    } else {
        ModelError::Transport
    }
}

impl VoyageClient {
    pub fn new(mut config: VoyageConfig, credential: SecretString) -> Result<Self, ModelError> {
        config.base_url = config.base_url.trim().trim_end_matches('/').to_owned();
        let url = reqwest::Url::parse(&config.base_url).map_err(|_| ModelError::NotConfigured)?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.scheme() == "http"
                && url.host_str().is_some_and(|host| {
                    host.trim_end_matches('.')
                        .eq_ignore_ascii_case("api.voyageai.com")
                }))
            || credential.0.trim().is_empty()
            || config.timeout_ms == 0
        {
            return Err(ModelError::NotConfigured);
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(transport)?;
        Ok(Self {
            client,
            config,
            credential,
        })
    }

    async fn call(&self, path: &str, body: &Value) -> Result<String, ModelError> {
        let endpoint = format!("{}{path}", self.config.base_url);
        let response = send(
            &self.client,
            &endpoint,
            &self.credential.0,
            Duration::from_millis(self.config.timeout_ms),
            body,
        )
        .await
        .map_err(transport)?;
        let response = read_response(response).await.map_err(|e| match e {
            ResponseBodyError::Transport(err) => transport(err),
            ResponseBodyError::TooLarge => ModelError::InvalidResponse,
        })?;
        match response.error() {
            Some(error) => Err(error),
            None => Ok(response.text),
        }
    }
}

impl Embedder for VoyageClient {
    fn spec(&self) -> EmbeddingSpec {
        EmbeddingSpec {
            provider: "voyage".into(),
            model: self.config.embedding_model.clone(),
            dimensions: self.config.dimensions,
            input_version: 1,
        }
    }
    fn embed<'a>(&'a self, texts: &'a [String], kind: InputKind) -> ModelFuture<'a, Vec<Vec<f32>>> {
        Box::pin(async move {
            if self.config.embedding_model.trim().is_empty() || self.config.dimensions == 0 {
                return Err(ModelError::NotConfigured);
            }
            let input_type = match kind {
                InputKind::Query => "query",
                InputKind::Document => "document",
            };
            let mut result = Vec::with_capacity(texts.len());
            for chunk in texts.chunks(MAX_BATCH) {
                let body = embedding_body(&self.config.embedding_model, chunk, input_type);
                let text = self.call("/v1/embeddings", &body).await?;
                result.extend(parse_batch(&text, chunk.len(), self.config.dimensions)?);
            }
            Ok(result)
        })
    }
}

impl Reranker for VoyageClient {
    fn rerank<'a>(
        &'a self,
        query: &'a str,
        documents: &'a [String],
        top_n: usize,
    ) -> ModelFuture<'a, Vec<RankedDocument>> {
        Box::pin(async move {
            if self.config.rerank_model.trim().is_empty() {
                return Err(ModelError::NotConfigured);
            }
            let (docs, map) = non_empty_rerank_documents(documents);
            if docs.is_empty() {
                return Ok(Vec::new());
            }
            let body = rerank_body(
                &self.config.rerank_model,
                query,
                &docs,
                top_n.clamp(1, docs.len()),
            );
            let text = self.call("/v1/rerank", &body).await?;
            let pairs = decode_rerank(&text)
                .and_then(|v| parse_rerank(&v, &map))
                .map_err(|_| ModelError::InvalidResponse)?;
            Ok(pairs
                .into_iter()
                .map(|(index, score)| RankedDocument { index, score })
                .collect())
        })
    }
}
