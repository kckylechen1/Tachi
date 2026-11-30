// embedding.rs — Voyage embedding API calls on LlmClient
//
// Rerank lives in `rerank.rs` (provider-selectable seam).

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Deserializer};
use serde_json::json;

use super::catalog_import::{DeploymentAttribution, ENV_EMBEDDING_LANE};
use super::embedding_config::EmbeddingConfig;
use super::helpers::{read_upstream_body, redact_provider_response};

/// Voyage API base URL. Defaults to the public endpoint; `VOYAGE_BASE_URL`
/// overrides it (same `*_BASE_URL` idiom as the chat lanes). This is the seam
/// the recall fail-safe test (#926) uses to point embed/rerank at a local
/// blackhole listener.
/// The embeddings URL a request will actually go to.
///
/// Exposed (rather than leaving callers to rebuild `base + path`) so the
/// catalog import and the status projection describe the *same* endpoint the
/// request uses. A second copy of the default URL in a status blob is exactly
/// the hand-maintained mirror #1681 D3 kills.
pub fn voyage_embeddings_endpoint() -> String {
    voyage_endpoint("/v1/embeddings")
}

pub(in crate::llm) fn voyage_endpoint(path: &str) -> String {
    let base = std::env::var("VOYAGE_BASE_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://api.voyageai.com".to_string());
    format!("{base}{path}")
}

// Serde's derived structs also accept positional arrays. The Voyage envelope
// and each item are JSON objects; an array must not stand in for either.
struct JsonObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }
        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct VoyageBatch {
    data: Vec<JsonObject<VoyageEmbedding>>,
}

#[derive(Deserialize)]
struct VoyageEmbedding {
    // Omission means response order. Explicit null is an invalid index.
    #[serde(default, deserialize_with = "present_index")]
    index: Option<u64>,
    embedding: Vec<f64>,
}

fn present_index<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(deserializer).map(Some)
}

/// Parse a Voyage batch response.
///
/// `expected_dimension` is the width the *configured* model declares
/// ([`super::embedding_config::EmbeddingConfig`]), not a constant: a response
/// of the wrong width is the observable symptom of an embedding model whose
/// declaration is wrong, and it has to be caught here — before the vectors
/// reach a store that would happily write them at the wrong width.
pub(super) fn parse_voyage_batch_embeddings(
    body: &str,
    expected_count: usize,
    expected_dimension: usize,
) -> Result<Vec<Vec<f32>>, String> {
    let JsonObject(VoyageBatch { data }) = serde_json::from_str(body).map_err(|e| {
        // Typed serde errors may quote the offending provider value. Emit
        // its location without copying provider-controlled text into logs.
        format!(
            "Invalid Voyage batch response at line {}, column {}: expected a data array of numeric embeddings with optional unsigned indexes",
            e.line(), e.column()
        )
    })?;
    if data.len() != expected_count {
        return Err(format!(
            "Voyage batch returned {} embeddings for {} inputs",
            data.len(),
            expected_count
        ));
    }

    let mut embeddings = Vec::with_capacity(expected_count);
    for (expected_index, JsonObject(item)) in data.into_iter().enumerate() {
        if let Some(actual_index) = item.index {
            if actual_index != expected_index as u64 {
                return Err(format!(
                    "Voyage batch response index mismatch: expected {expected_index}, got {actual_index}"
                ));
            }
        }

        if item.embedding.len() != expected_dimension {
            return Err(format!(
                "Expected {expected_dimension}-dim embedding, got {}",
                item.embedding.len()
            ));
        }
        let vec: Vec<f32> = item.embedding.into_iter().map(|v| v as f32).collect();
        if let Some(coordinate) = vec.iter().position(|v| !v.is_finite()) {
            return Err(format!(
                "Invalid Voyage batch response: embedding {expected_index} coordinate {coordinate} exceeds finite f32 range"
            ));
        }
        embeddings.push(vec);
    }

    Ok(embeddings)
}

impl super::LlmClient {
    /// Best-effort startup warmup of the same pool used by real embeddings.
    ///
    /// Call from a daemon background task after provider materialization and
    /// successful bind. A usable Voyage key and valid embedding configuration
    /// are required, but the HEAD request carries neither credentials nor text.
    /// Any HTTP status can warm the transport; it is not a provider-health or
    /// credential probe. It adds no application retries or embedding requests,
    /// and records no provider outcomes or persistent health state.
    /// A first query racing this task, or arriving after the pool idles out,
    /// can still pay connection setup. Clones share the one-shot claim.
    pub async fn prewarm_voyage_connection(&self) {
        if self
            .voyage_prewarm_started
            .swap(true, std::sync::atomic::Ordering::Relaxed)
            || !self.has_usable_secret_readonly(&["VOYAGE_API_KEY"])
            || EmbeddingConfig::from_env().is_err()
        {
            return;
        }
        let Ok(endpoint) = reqwest::Url::parse(&voyage_embeddings_endpoint()) else {
            return;
        };
        // Validate the parsed URL: reqwest turns URL userinfo into Basic auth,
        // including noncanonical spellings normalized by the URL parser.
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || memcore::catalog::endpoint::endpoint_credential_leak(endpoint.as_str()).is_some()
        {
            return;
        }
        // HEAD needs no response body or billable embedding input. Keep the
        // existing pool's proxy, TLS and redirect policies; a separate client
        // would warm a connection that the first real query cannot reuse.
        let _ = self
            .http_client()
            .head(endpoint)
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await;
    }

    /// Call the configured Voyage embedding model and return one f32 vector at
    /// the configured width.
    /// Convenience wrapper around embed_voyage_batch for single-item use.
    pub async fn embed_voyage(&self, text: &str, input_type: &str) -> Result<Vec<f32>, String> {
        let results = self
            .embed_voyage_batch(&[text.to_string()], input_type)
            .await?;
        results
            .into_iter()
            .next()
            .ok_or_else(|| "Empty batch result".to_string())
    }

    /// Batch call the configured Voyage embedding model. Returns one f32
    /// vector per input text, at the configured width.
    /// Voyage supports up to 128 inputs per request; this method handles chunking internally.
    ///
    /// When `input_type == "query"` and the query-embedding cache is enabled
    /// (#2109), cache hits skip the network; misses are fetched (batching the
    /// miss subset) under per-key singleflight. Non-query input types bypass
    /// the cache entirely.
    pub async fn embed_voyage_batch(
        &self,
        texts: &[String],
        input_type: &str,
    ) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(vec![]);
        }

        if input_type == "query" && self.query_embedding_cache.enabled() {
            return self.embed_voyage_batch_cached_query(texts).await;
        }

        self.embed_voyage_batch_uncached(texts, input_type).await
    }

    /// Query-only cache wrapper (#2109). Document embeds never enter here.
    async fn embed_voyage_batch_cached_query(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, String> {
        let embedding = EmbeddingConfig::from_env()?;
        let model = embedding.model();
        let cache = &self.query_embedding_cache;
        let input_type = "query";

        let mut results: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
        let mut miss_indices: Vec<usize> = Vec::new();

        for (i, text) in texts.iter().enumerate() {
            if let Some(hit) = cache.get(model, input_type, text) {
                results[i] = Some(hit);
            } else {
                miss_indices.push(i);
            }
        }

        if miss_indices.is_empty() {
            return Ok(results.into_iter().map(|v| v.expect("all hits")).collect());
        }

        // Register flights for every miss before any await (deadlock-safe).
        // Deduplicate leader texts so one HTTP covers unique misses.
        let mut leader_indices: Vec<usize> = Vec::new();
        let mut leader_texts: Vec<String> = Vec::new();
        let mut leader_flights = Vec::new();
        // text -> index into leader_texts (first leader occurrence)
        let mut leader_text_pos: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut waiters = Vec::new();
        // Same-batch duplicates of a leader text: fill from leader result later.
        let mut same_batch_dupes: Vec<(usize, usize)> = Vec::new(); // (result_idx, leader_texts_pos)

        for &i in &miss_indices {
            let text = &texts[i];
            if let Some(&pos) = leader_text_pos.get(text) {
                same_batch_dupes.push((i, pos));
                continue;
            }
            match cache.begin_flight(model, input_type, text) {
                super::query_embedding_cache::FlightRole::Leader(flight) => {
                    // Another flight may have finished between our miss and
                    // this registration; re-check before scheduling HTTP.
                    if let Some(hit) = cache.get(model, input_type, text) {
                        flight.complete(Ok(hit.clone()));
                        results[i] = Some(hit);
                    } else {
                        let pos = leader_texts.len();
                        leader_text_pos.insert(text.clone(), pos);
                        leader_texts.push(text.clone());
                        leader_indices.push(i);
                        leader_flights.push(flight);
                    }
                }
                super::query_embedding_cache::FlightRole::Waiter(waiter) => {
                    waiters.push((i, waiter));
                }
            }
        }

        if !leader_texts.is_empty() {
            match self
                .embed_voyage_batch_uncached(&leader_texts, input_type)
                .await
            {
                Ok(embeddings) => {
                    for (idx_in_leaders, (flight, emb)) in
                        leader_flights.into_iter().zip(embeddings).enumerate()
                    {
                        let result_idx = leader_indices[idx_in_leaders];
                        flight.complete(Ok(emb.clone()));
                        results[result_idx] = Some(emb);
                    }
                }
                Err(err) => {
                    for flight in leader_flights {
                        flight.complete(Err(err.clone()));
                    }
                    return Err(err);
                }
            }
        }

        for (result_idx, leader_pos) in same_batch_dupes {
            results[result_idx] = results[leader_indices[leader_pos]].clone();
        }

        for (i, waiter) in waiters {
            match waiter.wait().await {
                Ok(embedding) => results[i] = Some(embedding),
                Err(_) => {
                    // Errors are not cached. Preserve one retry after a failed
                    // or cancelled leader, with ownership for this new flight.
                    let text = &texts[i];
                    match cache.begin_flight(model, input_type, text) {
                        super::query_embedding_cache::FlightRole::Leader(flight) => {
                            let result = if let Some(hit) = cache.get(model, input_type, text) {
                                Ok(hit)
                            } else {
                                self.embed_voyage_batch_uncached(
                                    std::slice::from_ref(text),
                                    input_type,
                                )
                                .await
                                .and_then(|mut embeddings| {
                                    embeddings.pop().ok_or_else(|| {
                                        "Empty batch result after waiter retry".to_string()
                                    })
                                })
                            };
                            flight.complete(result.clone());
                            results[i] = Some(result?);
                        }
                        super::query_embedding_cache::FlightRole::Waiter(waiter) => {
                            results[i] = Some(waiter.wait().await?);
                        }
                    }
                }
            }
        }

        results
            .into_iter()
            .map(|v| v.ok_or_else(|| "query embedding cache left a hole".to_string()))
            .collect()
    }

    /// Network path for Voyage embeddings (no query-cache). Used directly for
    /// non-query input types and as the miss fetcher for the query cache.
    async fn embed_voyage_batch_uncached(
        &self,
        texts: &[String],
        input_type: &str,
    ) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(vec![]);
        }

        // Resolved per call rather than cached on the client, for the same
        // reason `voyage_endpoint()` above reads `VOYAGE_BASE_URL` per call:
        // two env reads next to an HTTPS request cost nothing, and a cached
        // resolution would make the config a function of when the process
        // happened to build its client. Fails closed — a mis-declared
        // embedding model never reaches the wire (#1681 D3).
        let embedding = EmbeddingConfig::from_env()?;

        const VOYAGE_MAX_BATCH: usize = 128;
        let mut all_embeddings: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(VOYAGE_MAX_BATCH) {
            let body = json!({
                "model": embedding.model(),
                "input": chunk,
                "input_type": input_type
            });
            let mut chunk_embeddings: Option<Vec<Vec<f32>>> = None;
            let mut last_err = String::new();
            // Recall-path bounds (#926): fewer attempts + a per-request deadline
            // so a blackholed provider cannot freeze recall for minutes.
            let max_attempts = Self::recall_max_attempts();
            for attempt in 1..=max_attempts {
                let Some(selected) = self
                    .required_selected_secret_or_wait(&["VOYAGE_API_KEY"], attempt, "Voyage batch")
                    .await?
                else {
                    continue;
                };
                // Resolve at the existing per-attempt seam, after secret
                // selection, then refuse before building a request. This
                // preserves missing-key error precedence while covering the
                // exact `VOYAGE_BASE_URL` value that would reach the wire.
                let endpoint = voyage_endpoint("/v1/embeddings");
                if let Some(leak) = memcore::catalog::endpoint::endpoint_credential_leak(&endpoint)
                {
                    return Err(format!("Voyage embedding endpoint refused: {leak}"));
                }
                super::provider_health::refuse_plain_http_known_host(
                    &endpoint,
                    "api.voyageai.com",
                    "voyage",
                    "embedding",
                )?;
                // The embedding lane has a catalog row of its own
                // (`env:embedding`, #1681 D7 PR-B), so its outcomes are
                // attributable the same way a chat lane's are.
                let attribution = DeploymentAttribution::EnvLane {
                    lane: ENV_EMBEDDING_LANE,
                    endpoint: &endpoint,
                    model: embedding.model(),
                };
                let response = self
                    .http_client()
                    .post(&endpoint)
                    .timeout(Self::recall_request_timeout())
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, format!("Bearer {}", selected.value))
                    .json(&body)
                    .send()
                    .await;
                let response = match response {
                    // Connect/send outcome only proves headers *might* arrive —
                    // it does not prove the connection is healthy end to end.
                    // Pool-hygiene accounting (#926 review) waits for the body
                    // read below so a provider that sends headers then stalls
                    // the body forever isn't recorded as a success.
                    Ok(response) => response,
                    Err(err) => {
                        // No status line: deployment-only evidence (#1681 D4),
                        // exactly as on the chat lanes.
                        self.note_deployment_transport_failure(attribution);
                        self.note_recall_provider_outcome(err.is_timeout());
                        last_err = format!("Voyage batch API request failed: {err}");
                        if attempt < max_attempts {
                            tokio::time::sleep(Self::retry_delay(attempt)).await;
                            continue;
                        }
                        return Err(last_err);
                    }
                };

                let status = response.status();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                // The raw header for the deployment authority, parsed through
                // `RetryAfter::parse` so all three RFC 9110 date forms land —
                // see the same read in `lane_calls.rs` on why it is a second
                // read rather than a widening of `retry_after`.
                let retry_after_header = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let text = read_upstream_body(response).await.map_err(|e| {
                    // The body stalled: whatever the status line said, nothing
                    // usable came back.
                    self.note_deployment_unusable_body(attribution);
                    // Headers-then-stall (#926 review): the body read carries
                    // its own share of the request's `.timeout()` budget and
                    // can time out even though `send()` already returned Ok.
                    // Record it as timeout-class so the pool-rebuild streak
                    // isn't reset by a connection that only *looked* healthy
                    // at the header stage.
                    self.note_recall_provider_outcome(e.is_timeout());
                    format!("Voyage batch response body read failed: {e}")
                })?;
                // Full response body received without stalling: the pooled
                // connection is proven healthy regardless of HTTP status
                // (#926 review). Not gated on JSON deserialize below — parse
                // correctness is orthogonal to connection/pool health, and
                // gating on it would silently skip accounting on the common
                // 429 rate-limit path (which returns before reaching parse).
                self.note_recall_provider_outcome(false);
                if status.as_u16() == 429 {
                    self.mark_secret_rate_limited(&selected, retry_after, attribution);
                    last_err = format!(
                        "Voyage batch API error: {} - {}",
                        status,
                        redact_provider_response(&text)
                    );
                    if attempt < max_attempts {
                        continue;
                    }
                    return Err(last_err);
                }
                if status.as_u16() == 401 || status.as_u16() == 403 {
                    self.mark_secret_auth_failed(
                        &selected,
                        Some(&format!("Voyage batch auth failure {status}")),
                        attribution,
                    );
                    return Err(format!(
                        "Voyage batch API error: {} - {}",
                        status,
                        redact_provider_response(&text)
                    ));
                }
                if !status.is_success() {
                    // 402, 5xx and the plain refusals — the same gap the chat
                    // lanes had (#1681 D4, codex CP6).
                    self.note_deployment_http_status(
                        attribution,
                        status.as_u16(),
                        retry_after_header.as_deref(),
                    );
                    return Err(format!(
                        "Voyage batch API error: {} - {}",
                        status,
                        redact_provider_response(&text)
                    ));
                }
                // Only a validated batch is evidence of a served request.
                let embeddings = match parse_voyage_batch_embeddings(
                    &text,
                    chunk.len(),
                    embedding.dimension() as usize,
                ) {
                    Ok(embeddings) => embeddings,
                    Err(err) => {
                        self.note_deployment_unusable_body(attribution);
                        return Err(err);
                    }
                };
                self.mark_secret_success(&selected, attribution);
                chunk_embeddings = Some(embeddings);
                break;
            }

            all_embeddings.extend(chunk_embeddings.ok_or_else(|| {
                if last_err.is_empty() {
                    "Voyage batch API failed without a response".to_string()
                } else {
                    last_err
                }
            })?);
        }

        Ok(all_embeddings)
    }
}
