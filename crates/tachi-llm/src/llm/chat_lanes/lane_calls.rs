use memcore::store::llm_usage::LlmUsageEvent;
use reqwest::{
    header::{AUTHORIZATION, CONTENT_TYPE},
    Url,
};
use serde_json::{self, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::auth_probe_descriptor_for_host;
use super::super::catalog_import::DeploymentAttribution;
use super::super::helpers::{read_upstream_body, redact_provider_response};
use super::super::provider_health::{
    bind_lane_config_to_selected_key, ChatLane, ChatLaneConfig, CompletionStatusV1, Generated,
    LaneAuthority, ModelInvocationLaneV1, ProviderAuthProbeFamily, ProviderInvocationFailure,
    ProviderInvocationFailureClass, ProviderInvocationOutcome, ProviderInvocationReceipt,
    SelectedProviderSecret,
};
use super::super::DEEPSEEK_AUTH_PROBE;

/// Exact-host family for thinking-suppression fields. Lookalikes and custom
/// OpenAI-compatible hosts are `None` — never inherit SiliconFlow or DeepSeek
/// request keys from a substring match on the full URL.
fn thinking_suppression_family(base_url: &str) -> Option<ProviderAuthProbeFamily> {
    let url = Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    auth_probe_descriptor_for_host(host).map(|descriptor| descriptor.family)
}

/// The official DeepSeek Flash serving names, anchored to the canonical
/// auth-probe registry: the first entry IS the registry's configured lane
/// default (`DEEPSEEK_AUTH_PROBE.chat.summary_model`), so a registry default
/// change tracks here instead of drifting into a parallel model table. The
/// second entry is the endpoint's short serving alias for the same Flash
/// tier.
///
/// Matching against this list is by exact (case-folded) name, never by
/// substring: `deepseek-v4-pro`, `deepseek-flash-pro-experimental`, and
/// other lookalike ids must not inherit Flash suppression. Non-canonical
/// names (dated snapshots, internal forks) opt in through
/// `TACHI_DISABLE_THINKING_MODELS`.
const OFFICIAL_DEEPSEEK_FLASH_NAMES: &[&str] =
    &[DEEPSEEK_AUTH_PROBE.chat.summary_model, "deepseek-flash"];

/// Maximum retained characters from a caller-supplied model override.
const MAX_REFERENCE_CHARS: usize = 64;
const LLM_USAGE_PERSIST_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound and scrub a caller-supplied model override before it reaches a
/// durable usage row or retry log. Routing still uses the original string.
fn bounded_reference(raw: &str) -> String {
    let mut bounded: String = raw
        .chars()
        .take(MAX_REFERENCE_CHARS)
        .map(|character| {
            if character.is_control() {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect();
    if raw.chars().nth(MAX_REFERENCE_CHARS).is_some() {
        bounded.push('…');
    }
    bounded
}

#[derive(Clone, Copy)]
struct ChatUsageTokens {
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

struct ProviderTierFailure {
    class: ProviderInvocationFailureClass,
    provider_attempts: usize,
    latency_ms: u128,
    safe_detail: String,
}

impl ProviderTierFailure {
    fn public_receipt(&self) -> ProviderInvocationFailure {
        ProviderInvocationFailure {
            class: self.class,
            provider_attempts: self.provider_attempts,
            latency_ms: self.latency_ms,
        }
    }
}

impl super::super::LlmClient {
    fn chat_request_body(
        endpoint: &str,
        model: &str,
        system: &str,
        user: &str,
        temperature: f32,
        max_tokens: u32,
    ) -> Value {
        let mut body = serde_json::json!({
            "model": model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ]
        });
        // Match only the verified deployment. Compatible gateways keep
        // their own dialect even when they expose the same model name.
        if model == "gpt-6-luna" && endpoint == "https://api.openai.com/v1/chat/completions" {
            body["max_completion_tokens"] = max_tokens.into();
            body["reasoning_effort"] = "none".into();
        } else {
            body["temperature"] = serde_json::json!(temperature);
            body["max_tokens"] = max_tokens.into();
            Self::apply_thinking_suppression(&mut body, endpoint, model);
        }
        body
    }

    pub(super) fn should_disable_thinking(base_url: &str, model: &str) -> bool {
        // Check environment variable for explicit override.
        //
        // Explicit-override semantics: a set value REPLACES the default alias
        // recognition below. `none`/`false`/`0` disable suppression outright,
        // and a comma-separated list is matched by substring against the
        // request model — it is NOT quietly merged with the official Flash
        // names. An operator who pinned a list before `deepseek-flash` was a
        // recognized official alias (e.g. a value of just `deepseek-v4-flash`)
        // must add the short alias to their explicit list themselves; live
        // config alignment is an owner action, not a silent code-side fix.
        if let Ok(env_val) = std::env::var("TACHI_DISABLE_THINKING_MODELS") {
            let env_lower = env_val.to_ascii_lowercase();
            if env_lower == "all" || env_lower == "1" || env_lower == "true" {
                return true;
            }
            if env_lower == "none" || env_lower == "0" || env_lower == "false" {
                return false;
            }
            // Treat as comma-separated model name patterns
            let model_lower = model.to_ascii_lowercase();
            for pattern in env_lower.split(',') {
                if model_lower.contains(pattern.trim()) {
                    return true;
                }
            }
            return false;
        }

        // Flash is the extract/summary/distill default: official DeepSeek V4
        // thinking is on by default and a tiny probe budget then returns empty
        // content (finish_reason=length, all tokens in reasoning). Pro keeps
        // thinking unless the env override above names it. Unknown hosts stay
        // false — suppression fields are host-specific and must not be guessed.
        //
        // The official endpoint serves the same Flash tier under two exact
        // names: the canonical configured default from the auth-probe registry
        // (`deepseek-v4-flash`) and the short serving alias `deepseek-flash`,
        // which the endpoint also reports back in its response `model` field.
        // Real pilot (2026-09-24): a lane configured with the short alias
        // served 10/10 empty completions while only the long form was
        // recognized, because unsuppressed V4 thinking consumed the whole
        // 100-token budget as reasoning.
        let model = model.to_ascii_lowercase();
        match thinking_suppression_family(base_url) {
            Some(ProviderAuthProbeFamily::DeepSeek) => OFFICIAL_DEEPSEEK_FLASH_NAMES
                .iter()
                .any(|flash_name| *flash_name == model),
            Some(ProviderAuthProbeFamily::SiliconFlow) => {
                model.contains("qwen") || model.contains("deepseek")
            }
            _ => false,
        }
    }

    /// Attach the provider-shaped "no thinking" fields for a chat body.
    /// SiliconFlow reads `enable_thinking`. Official DeepSeek V4 documents
    /// `thinking: {type: disabled}` and does not document `enable_thinking`.
    /// Emit a family only after the exact probe-table host matches. Custom
    /// OpenAI-compatible hosts get neither field, even when the env override
    /// asked to disable thinking — unknown hosts reject unknown keys.
    pub(super) fn apply_thinking_suppression(body: &mut Value, base_url: &str, model: &str) {
        if !Self::should_disable_thinking(base_url, model) {
            return;
        }
        match thinking_suppression_family(base_url) {
            Some(ProviderAuthProbeFamily::DeepSeek) => {
                body["thinking"] = serde_json::json!({ "type": "disabled" });
            }
            Some(ProviderAuthProbeFamily::SiliconFlow) => {
                body["enable_thinking"] = Value::Bool(false);
            }
            _ => {}
        }
    }

    pub async fn call_extract_llm(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String, String> {
        self.call_extract_llm_with_receipt(system, user, model, temperature, max_tokens)
            .await
            .map(|generated| generated.value)
    }

    /// Extract-lane completion paired with its explicit, persisted-safe model
    /// invocation receipt. The text-only sibling above remains a compatibility
    /// adapter for callers that do not own durable provenance.
    pub async fn call_extract_llm_with_receipt(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<Generated<String>, String> {
        self.call_lane_llm(
            ChatLane::Extract,
            system,
            user,
            model,
            temperature,
            max_tokens,
        )
        .await
        .map(|outcome| outcome.into_generated(ModelInvocationLaneV1::Extract))
    }

    /// Foundry batch distill and single-group fallback when
    /// `FOUNDRY_DISTILL_BACKEND=raw_api`.
    pub async fn call_distill_llm(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String, String> {
        self.call_distill_llm_with_receipt(system, user, model, temperature, max_tokens)
            .await
            .map(|generated| generated.value)
    }

    /// Distill-lane completion paired with its persisted-safe invocation
    /// receipt. This does not change lane/model selection.
    pub async fn call_distill_llm_with_receipt(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<Generated<String>, String> {
        self.call_lane_llm(
            ChatLane::Distill,
            system,
            user,
            model,
            temperature,
            max_tokens,
        )
        .await
        .map(|outcome| outcome.into_generated(ModelInvocationLaneV1::Distill))
    }

    /// Reasoning-lane HTTP call with **no** Claude-CLI-first behavior — a
    /// pure provider round-trip. `call_reasoning_llm`/
    /// `call_reasoning_llm_with_receipt` try a raw `claude` CLI subprocess
    /// before falling back to this same lane (see `chat_lanes/claude_cli.rs`);
    /// that is exactly the implicit Claude-CLI dependency #1087 retires, so
    /// a provider-rollout call site (e.g. the hub security scan's strong-tier
    /// two-vote check) must go through this method instead of
    /// `call_reasoning_llm`, or it would silently reintroduce a CLI
    /// subprocess dependency into a path meant to be CLI-free.
    pub async fn call_reasoning_llm_provider_only(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String, String> {
        self.call_lane_llm(
            ChatLane::Reasoning,
            system,
            user,
            model,
            temperature,
            max_tokens,
        )
        .await
        .map(|outcome| outcome.text)
    }

    /// Provider-only reasoning call that keeps this lane's full serving
    /// policy — [`Self::call_lane_llm`]'s per-tier key rotation/retry and any
    /// configured cross-provider fallback — while returning the actual
    /// serving engine's persisted-safe receipt.
    ///
    /// It is the receipt-bearing sibling of
    /// [`Self::call_reasoning_llm_provider_only`]. It deliberately does **not**
    /// use [`Self::call_reasoning_llm_provider_only_with_receipt`], which
    /// collapses the call to a single primary-tier request and would silently
    /// replace the pre-existing retry/key-rotation/provider-fallback policy.
    /// Durable producers that must not change routing behavior use this
    /// method.
    pub async fn call_reasoning_llm_provider_only_with_serving_receipt(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<Generated<String>, String> {
        self.call_lane_llm(
            ChatLane::Reasoning,
            system,
            user,
            model,
            temperature,
            max_tokens,
        )
        .await
        .map(|outcome| outcome.into_generated(ModelInvocationLaneV1::Reasoning))
    }

    /// Spend-aware provider-only reasoning call with a public-safe receipt.
    /// It makes at most one HTTP request against the primary reasoning tier:
    /// no key-pool retry, same-case retry, fallback provider, or Claude CLI.
    /// Failures retain only a typed class, request count, and latency.
    pub async fn call_reasoning_llm_provider_only_with_receipt(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ProviderInvocationOutcome, ProviderInvocationFailure> {
        let lane = ChatLane::Reasoning;
        let (cfg, authority) = self.lane_and_authority(lane);

        let breaker_key = format!("chat:{}", lane.as_str());
        let Some(_admission) = self.circuit_breakers.admit(&breaker_key) else {
            return Err(ProviderInvocationFailure {
                class: ProviderInvocationFailureClass::LaneOutage,
                provider_attempts: 0,
                latency_ms: 0,
            });
        };
        match self
            .call_provider_tier(
                lane,
                &cfg,
                authority,
                true,
                &breaker_key,
                1,
                system,
                user,
                model,
                temperature,
                max_tokens,
            )
            .await
        {
            Ok(result) => {
                self.lane_outage.record_chain_success(lane.as_str());
                Ok(result)
            }
            Err(failure) => {
                let now_utc = memcore::db::now_utc_iso();
                self.lane_outage.record_chain_exhausted(
                    lane.as_str(),
                    now_utc,
                    format!("class={}", failure.class.as_str()),
                );
                Err(failure.public_receipt())
            }
        }
    }

    pub async fn call_summary_llm(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<String, String> {
        self.call_summary_llm_with_receipt(system, user, model, temperature, max_tokens)
            .await
            .map(|generated| generated.value)
    }

    /// Summary-lane completion paired with its persisted-safe invocation
    /// receipt. Text/error compatibility remains in `call_summary_llm`.
    pub async fn call_summary_llm_with_receipt(
        &self,
        system: &str,
        user: &str,
        model: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<Generated<String>, String> {
        self.call_lane_llm(
            ChatLane::Summary,
            system,
            user,
            model,
            temperature,
            max_tokens,
        )
        .await
        .map(|outcome| outcome.into_generated(ModelInvocationLaneV1::Summary))
    }

    /// Returns `(text, truncated)` — `truncated` is `true` when the
    /// provider's `finish_reason` is `"length"` on an otherwise-successful,
    /// non-empty response (#1071 fix-round checkpoint 6: truncated synthesis
    /// must never be silently reported as a clean `completed` answer).
    ///
    /// #1197: walks a per-lane provider chain (primary, then a configured
    /// cross-provider fallback if any) instead of stopping at the primary's
    /// exhaustion. Each tier gets its own circuit breaker key, so a lane
    /// whose primary provider is degraded (breaker open, or its key pool
    /// exhausted/auth-failed within the shared `MAX_ATTEMPTS` retry budget —
    /// retries up to `MAX_ATTEMPTS` distinct keys, then fails over; this
    /// does not exhaust an arbitrarily large pool before failover)
    /// fast-escalates to the fallback instead of silently stalling every
    /// background caller. Only when *every* configured tier fails do we
    /// return the loud, typed "lane outage" error and bump the lane-outage
    /// counter (`provider_health_status().lane_outages`) — this must never
    /// be a silent hang.
    pub(in crate::llm::chat_lanes) async fn call_lane_llm(
        &self,
        lane: ChatLane,
        system: &str,
        user: &str,
        model_override: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ProviderInvocationOutcome, String> {
        let (primary_cfg, primary_authority) = self.lane_and_authority(lane);
        let primary_breaker_key = format!("chat:{}", lane.as_str());

        let mut tiers: Vec<(ChatLaneConfig, LaneAuthority, bool, String)> = vec![(
            primary_cfg.clone(),
            primary_authority,
            true,
            primary_breaker_key,
        )];
        if let Some((fallback_cfg, fallback_authority)) = self.fallback_lane_with_authority(lane) {
            // Keep every configured fallback in the request chain. The live
            // primary is re-resolved at selection time, so deduplicating here
            // against an earlier primary snapshot could suppress a now-distinct
            // fallback when a Vault refresh lands between those two reads.
            let fallback_breaker_key = format!("chat:{}:fallback", lane.as_str());
            tiers.push((
                fallback_cfg,
                fallback_authority,
                false,
                fallback_breaker_key,
            ));
        }
        let tier_count = tiers.len();

        let mut last_err = String::new();
        for (tier_index, (cfg, authority, live_primary, breaker_key)) in
            tiers.into_iter().enumerate()
        {
            let Some(_admission) = self.circuit_breakers.admit(&breaker_key) else {
                last_err = format!(
                    "Circuit breaker open for {} (lane {}, tier {tier_index}/{tier_count}) — provider is failing, fast-rejecting. Retry in ~30s.",
                    breaker_key,
                    lane.as_str()
                );
                continue;
            };

            match self
                .call_provider_tier(
                    lane,
                    &cfg,
                    authority,
                    live_primary,
                    &breaker_key,
                    Self::MAX_ATTEMPTS,
                    system,
                    user,
                    model_override,
                    temperature,
                    max_tokens,
                )
                .await
            {
                Ok(mut result) => {
                    self.lane_outage.record_chain_success(lane.as_str());
                    if tier_index > 0 {
                        result.receipt.degraded = true;
                        result.receipt.fallback_chain.push(format!(
                            "{} lane used provider fallback tier {tier_index}",
                            lane.as_str()
                        ));
                    }
                    return Ok(result);
                }
                Err(e) => last_err = e.safe_detail,
            }
        }

        // Every configured tier (primary + fallback, if any) failed. This is
        // a full lane outage, not an ordinary within-tier retry — fail loud
        // (拒必有声) and record it on the queryable outage surface instead of
        // letting background callers see nothing but a swallowed Err.
        let now_utc = memcore::db::now_utc_iso();
        self.lane_outage
            .record_chain_exhausted(lane.as_str(), now_utc, last_err.clone());
        let outage_msg = format!(
            "LANE OUTAGE [{}]: all {tier_count} configured provider tier(s) exhausted — {last_err}",
            lane.as_str()
        );
        tracing::error!("[llm] {outage_msg}");
        Err(outage_msg)
    }

    /// One provider tier's full attempt loop (retries within `Self::MAX_ATTEMPTS`,
    /// key-pool rotation, breaker bookkeeping). Factored out of `call_lane_llm`
    /// so the same logic runs against either the primary or a fallback
    /// `ChatLaneConfig` (#1197) — behavior is byte-for-byte identical to the
    /// pre-#1197 single-tier loop when there is no fallback tier.
    #[allow(clippy::too_many_arguments)]
    async fn call_provider_tier(
        &self,
        lane: ChatLane,
        cfg: &ChatLaneConfig,
        authority: LaneAuthority,
        live_primary: bool,
        breaker_key: &str,
        max_attempts: usize,
        system: &str,
        user: &str,
        model_override: Option<&str>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ProviderInvocationOutcome, ProviderTierFailure> {
        debug_assert!(max_attempts > 0);
        let tier_started = Instant::now();
        let mut last_err = String::new();
        let mut last_class = ProviderInvocationFailureClass::LaneOutage;
        let mut provider_attempts = 0;

        for attempt in 1..=max_attempts {
            let (attempt_cfg, attempt_authority, selected) = if live_primary {
                let Some((attempt_cfg, attempt_authority, selected)) = self
                    .required_lane_secret_or_wait(lane, attempt, "chat lane")
                    .await
                    .map_err(|safe_detail| ProviderTierFailure {
                        class: ProviderInvocationFailureClass::LaneOutage,
                        provider_attempts,
                        latency_ms: tier_started.elapsed().as_millis(),
                        safe_detail,
                    })?
                else {
                    continue;
                };
                (attempt_cfg, attempt_authority, selected)
            } else {
                let Some(selected) = self
                    .required_selected_secret_or_wait(&cfg.api_key_envs, attempt, "chat lane")
                    .await
                    .map_err(|safe_detail| ProviderTierFailure {
                        class: ProviderInvocationFailureClass::LaneOutage,
                        provider_attempts,
                        latency_ms: tier_started.elapsed().as_millis(),
                        safe_detail,
                    })?
                else {
                    continue;
                };
                (cfg.clone(), authority, selected)
            };
            let bound = bind_lane_config_to_selected_key(
                lane,
                &attempt_cfg,
                attempt_authority,
                &selected.logical_name,
                self.rebind_selected_provider,
            )
            .map_err(|safe_detail| ProviderTierFailure {
                class: ProviderInvocationFailureClass::LaneOutage,
                provider_attempts,
                latency_ms: tier_started.elapsed().as_millis(),
                safe_detail,
            })?;
            if attempt_authority.pins_luna()
                && model_override.is_some_and(|name| name != bound.model)
            {
                return Err(ProviderTierFailure {
                    class: ProviderInvocationFailureClass::LaneOutage,
                    provider_attempts,
                    latency_ms: tier_started.elapsed().as_millis(),
                    safe_detail: "model override conflicts with pinned chat profile".into(),
                });
            }
            let model = model_override.unwrap_or(bound.model.as_str());
            // Which catalog deployment this tier's requests are attributable to
            // (#1681 D4, PR-C). Identity only — the store checks the endpoint and
            // model against the stored row, so a #1197 fallback tier or a
            // `model_override` lands as a counted skip rather than as health for a
            // deployment that never served this request.
            let attribution = DeploymentAttribution::EnvLane {
                lane: lane.as_str(),
                endpoint: &bound.base_url,
                model,
            };

            let body = Self::chat_request_body(
                &bound.base_url,
                model,
                system,
                user,
                temperature,
                max_tokens,
            );

            let attempt_started = Instant::now();
            provider_attempts += 1;
            let resp = self
                .http_client()
                .post(&bound.base_url)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, format!("Bearer {}", selected.value))
                .json(&body)
                .send()
                .await;

            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    // Deployment-only evidence (#1681 D4): no status line ever
                    // arrived, so there is no credential fact here at all. One
                    // record per attempt, because each attempt is its own
                    // observation of the deployment.
                    self.note_deployment_transport_failure(attribution);
                    last_err = format!("HTTP request failed: {e}");
                    last_class = ProviderInvocationFailureClass::Transient;
                    if attempt < max_attempts
                        && (e.is_timeout() || e.is_connect() || e.is_request())
                    {
                        eprintln!(
                            "[llm] transient error (attempt {}/{}): {e}; retrying",
                            attempt, max_attempts
                        );
                        tokio::time::sleep(Self::retry_delay(attempt)).await;
                        continue;
                    }
                    self.circuit_breakers.record_failure(breaker_key);
                    return Err(ProviderTierFailure {
                        class: last_class,
                        provider_attempts,
                        latency_ms: tier_started.elapsed().as_millis(),
                        safe_detail: last_err,
                    });
                }
            };

            let status = resp.status();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            // The same header, unparsed, for the deployment authority alone
            // (#1681 D4). Read beside `retry_after` rather than replacing it:
            // that one is a delta-seconds count feeding the retry sleep, and
            // widening it to HTTP-dates would change how long a retry waits.
            // This copy goes through `RetryAfter::parse`, so all three RFC 9110
            // date formats reach a health row without touching lane timing.
            let retry_after_header = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let resp_text = match read_upstream_body(resp).await {
                Ok(text) => text,
                Err(e) => {
                    let is_auth_status = status.as_u16() == 401 || status.as_u16() == 403;
                    if status.as_u16() == 429 {
                        self.mark_secret_rate_limited(&selected, retry_after, attribution);
                    } else if is_auth_status {
                        self.mark_secret_auth_failed(
                            &selected,
                            Some(&format!("Chat auth failure {status}")),
                            attribution,
                        );
                    } else if status.is_success() {
                        // Headers said 2xx and then the body never finished
                        // arriving: nothing was served, whatever the status
                        // line promised.
                        self.note_deployment_unusable_body(attribution);
                    } else {
                        // 5xx, 402 and the rest still carry their status: the
                        // deployment answered, it just answered badly. (429 and
                        // the auth statuses are handled above — 429 through the
                        // dual record, auth never at all.)
                        self.note_deployment_http_status(
                            attribution,
                            status.as_u16(),
                            retry_after_header.as_deref(),
                        );
                    }
                    last_err = format!("Chat response body read failed after HTTP {status}: {e}");
                    last_class = failure_class_for_status(status.as_u16(), "");
                    // #1197 BUG-1 (codex review): a single bad key must not
                    // fail the whole tier while the primary pool still has
                    // another usable key — same fix as the main 401/403
                    // branch below, applied here for the (rarer) case where
                    // the body read itself also failed.
                    let pool_has_another_key = is_auth_status
                        && self.has_usable_secret_readonly(&attempt_cfg.api_key_envs);
                    if attempt < max_attempts && (status.is_server_error() || pool_has_another_key)
                    {
                        tokio::time::sleep(Self::retry_delay(attempt)).await;
                        continue;
                    }
                    if status.as_u16() == 429 || status.is_server_error() || is_auth_status {
                        self.circuit_breakers.record_failure(breaker_key);
                    }
                    return Err(ProviderTierFailure {
                        class: last_class,
                        provider_attempts,
                        latency_ms: tier_started.elapsed().as_millis(),
                        safe_detail: last_err,
                    });
                }
            };

            // Retry on 429 rate-limit or 5xx server errors
            if status.as_u16() == 429 {
                last_class = ProviderInvocationFailureClass::ProviderExhausted;
                self.mark_secret_rate_limited(&selected, retry_after, attribution);
                last_err = format!(
                    "API error {status}: {}",
                    redact_provider_response(&resp_text)
                );
                if attempt < max_attempts {
                    continue;
                }
                self.circuit_breakers.record_failure(breaker_key);
                return Err(ProviderTierFailure {
                    class: last_class,
                    provider_attempts,
                    latency_ms: tier_started.elapsed().as_millis(),
                    safe_detail: last_err,
                });
            }
            if status.as_u16() == 401 || status.as_u16() == 403 {
                let failure_class = chat_auth_failure_class(&resp_text);
                last_class = failure_class_for_status(status.as_u16(), &resp_text);
                if status.as_u16() == 403 && failure_class == "billing_or_quota" {
                    self.mark_secret_exhausted(
                        &selected,
                        Some(&chat_auth_failure_reason(status.as_u16(), &resp_text)),
                        attribution,
                    );
                } else {
                    self.mark_secret_auth_failed(
                        &selected,
                        Some(&chat_auth_failure_reason(status.as_u16(), &resp_text)),
                        attribution,
                    );
                }
                last_err = format!(
                    "API error {status}: class={failure_class}; {}",
                    redact_provider_response(&resp_text)
                );
                // #1197 BUG-1 fix (codex review): marking *this* key
                // auth-failed/exhausted must not, by itself, fail the whole
                // tier — the contract is "fallback fires when the PRIMARY
                // POOL is exhausted", not on one bad key. Re-check the pool
                // (post-mark, so the just-failed key is now excluded) for
                // another usable key before giving up on this tier.
                //
                // This retries up to `MAX_ATTEMPTS` (3) distinct keys, then
                // fails over — it does not (and is not required to)
                // exhaust an arbitrarily large pool before failover;
                // leader-ruled acceptable (codex round-2): retry budget is
                // a fixed, small cap shared with the 429/5xx retry paths
                // above, not "try every key in the pool no matter how
                // many". A larger retry budget, if ever wanted, is a
                // config knob for a future PR, not this one.
                if attempt < max_attempts
                    && self.has_usable_secret_readonly(&attempt_cfg.api_key_envs)
                {
                    eprintln!(
                        "[llm] auth/exhausted error {status} (attempt {}/{}); pool has another key, retrying",
                        attempt,
                        max_attempts
                    );
                    continue;
                }
                self.circuit_breakers.record_failure(breaker_key);
                return Err(ProviderTierFailure {
                    class: last_class,
                    provider_attempts,
                    latency_ms: tier_started.elapsed().as_millis(),
                    safe_detail: last_err,
                });
            }
            if status.is_server_error() {
                // #1681 D4: a 5xx is the deployment's own failure and nobody
                // else's — deployment-only, and it cools the row down only if
                // the provider named a `Retry-After`.
                self.note_deployment_http_status(
                    attribution,
                    status.as_u16(),
                    retry_after_header.as_deref(),
                );
                last_class = ProviderInvocationFailureClass::Transient;
                last_err = format!(
                    "API error {status}: {}",
                    redact_provider_response(&resp_text)
                );
                if attempt < max_attempts {
                    let delay = if let Some(secs) = retry_after {
                        Duration::from_secs(secs)
                    } else {
                        Self::retry_delay(attempt)
                    };
                    eprintln!(
                        "[llm] API error {status} (attempt {}/{}); retrying after {}ms",
                        attempt,
                        max_attempts,
                        delay.as_millis()
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                self.circuit_breakers.record_failure(breaker_key);
                return Err(ProviderTierFailure {
                    class: last_class,
                    provider_attempts,
                    latency_ms: tier_started.elapsed().as_millis(),
                    safe_detail: last_err,
                });
            }

            if !status.is_success() {
                // Everything left over: a `402` (quota spent behind this
                // deployment — throttling, per #1681 D4's 429/quota rule) and
                // the plain refusals, `400`/`404`/`422`. The lane still fails
                // exactly as it did; what changed is that the observation is
                // no longer thrown away.
                self.note_deployment_http_status(
                    attribution,
                    status.as_u16(),
                    retry_after_header.as_deref(),
                );
                return Err(ProviderTierFailure {
                    class: ProviderInvocationFailureClass::LaneOutage,
                    provider_attempts,
                    latency_ms: tier_started.elapsed().as_millis(),
                    safe_detail: format!(
                        "Chat API error {status}: {}",
                        redact_provider_response(&resp_text)
                    ),
                });
            }

            // Parse JSON response
            let json: Value = match serde_json::from_str(&resp_text) {
                Ok(json) => json,
                Err(e) => {
                    // A protocol failure: 2xx, and the body is not the
                    // protocol it claimed. Deployment-only (#1681 D4).
                    self.note_deployment_unusable_body(attribution);
                    return Err(ProviderTierFailure {
                        class: ProviderInvocationFailureClass::LaneOutage,
                        provider_attempts,
                        latency_ms: tier_started.elapsed().as_millis(),
                        safe_detail: format!(
                            "Failed to parse chat response JSON: {e} — {}",
                            redact_provider_response(&resp_text)
                        ),
                    });
                }
            };

            // #1071 fix-round checkpoint 6: read `finish_reason` regardless
            // of whether content came back, so a non-empty-but-cut-off
            // response (`finish_reason == "length"`) is distinguishable from
            // a clean stop, not just used as empty-content diagnostics.
            let finish_reason = json["choices"][0]["finish_reason"].as_str();
            let completion_status = completion_status_from_finish_reason(finish_reason);
            let finish_reason_label = finish_reason.unwrap_or("null");

            // Extract content from first choice
            let content = json["choices"].as_array().and_then(|choices| {
                choices.iter().find_map(|choice| {
                    choice["message"]["content"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                })
            });

            if let Some(text) = content {
                self.mark_secret_success(&selected, attribution);
                self.circuit_breakers.record_success(breaker_key);
                let usage = parse_usage_tokens(json.get("usage"));
                // `model` may be a caller-controlled override. Bound it before
                // the durable `llm_usage.model` write; routing already happened
                // above with the raw value, so this is a write-sink bound only.
                self.record_successful_llm_usage(
                    lane,
                    &bounded_reference(model),
                    &bound.base_url,
                    &selected,
                    usage,
                    max_tokens,
                    user.chars().count(),
                    text.chars().count(),
                    attempt_started.elapsed(),
                );
                return Ok(ProviderInvocationOutcome {
                    text,
                    truncated: completion_status == CompletionStatusV1::Truncated,
                    completion_status,
                    receipt: ProviderInvocationReceipt {
                        effective_provider: provider_host(&bound.base_url),
                        effective_model: json
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string),
                        effective_version: json
                            .get("system_fingerprint")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string),
                        fallback_chain: Vec::new(),
                        degraded: false,
                        prompt_tokens: usage.prompt_tokens,
                        completion_tokens: usage.completion_tokens,
                        total_tokens: usage.total_tokens,
                        latency_ms: attempt_started.elapsed().as_millis(),
                    },
                });
            }

            // An empty completion is one of the three shapes
            // `DeploymentOutcome::UnusableResponse` names: the deployment
            // answered, and the answer was of no use. Deployment-only — the
            // credential worked fine.
            self.note_deployment_unusable_body(attribution);

            // Content was empty — build diagnostic info
            let usage = json
                .get("usage")
                .map(|u| u.to_string())
                .unwrap_or_else(|| "unknown".to_string());

            // Same bound as the successful-write sink above: `model` is
            // caller-controlled and this string reaches `eprintln!` below via
            // `last_err`, so it must not be able to forge a second log line.
            let bounded_model = bounded_reference(model);
            last_err = format!(
                "Empty assistant content (finish_reason={finish_reason_label}, usage={usage}, model={bounded_model})"
            );
            last_class = ProviderInvocationFailureClass::LaneOutage;

            if attempt < max_attempts {
                eprintln!(
                    "[llm] empty content (attempt {}/{}): {last_err}; retrying",
                    attempt, max_attempts
                );
                tokio::time::sleep(Self::retry_delay(attempt)).await;
                continue;
            }
        }

        self.circuit_breakers.record_failure(breaker_key);
        Err(ProviderTierFailure {
            class: last_class,
            provider_attempts,
            latency_ms: tier_started.elapsed().as_millis(),
            safe_detail: last_err,
        })
    }

    // TODO(#1197 issue-ask #3, deferred — needs a `memcore` schema change,
    // out of this packet's tachi-llm-only edit boundary): `LlmUsageEvent`
    // only gets recorded on the success path below. Failed attempts (429,
    // 401/403 exhaustion, 5xx, timeouts, and the full-chain "LANE OUTAGE"
    // case) never persist a row, so outage history isn't queryable from the
    // usage table the way successes are — only from the in-memory
    // `lane_outage` streak (`provider_health_status().lane_outages`), which
    // resets on process restart. Adding a failure-class `LlmUsageEvent`
    // variant (lane/model/provider_host/error_class) is the follow-up.
    #[allow(clippy::too_many_arguments)]
    fn record_successful_llm_usage(
        &self,
        lane: ChatLane,
        model: &str,
        base_url: &str,
        selected: &SelectedProviderSecret,
        usage: ChatUsageTokens,
        max_tokens: u32,
        request_chars: usize,
        response_chars: usize,
        duration: Duration,
    ) {
        let Some(db_path) = self.vault_db_path.clone() else {
            return;
        };
        let record = LlmUsageEvent {
            timestamp: memcore::db::now_utc_iso(),
            lane: lane.as_str().to_string(),
            model: model.to_string(),
            provider_host: provider_host(base_url),
            provider_logical_name: selected.logical_name.clone(),
            provider_key_id: selected.key_id.clone(),
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            max_tokens: i64::from(max_tokens),
            request_chars: request_chars.min(i64::MAX as usize) as i64,
            response_chars: response_chars.min(i64::MAX as usize) as i64,
            duration_ms: duration.as_millis().min(i64::MAX as u128) as i64,
        };
        let migration = self.vault_db_migration.clone();
        let tracker = self
            .llm_usage_persist
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tracker();
        let background_persist_lock = Arc::clone(&self.background_persist_lock);
        let writer = Arc::clone(&self.provider_persist_writer);
        let completion = tracker.track();

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _completion = completion;
                let result = {
                    let _persist_guard = background_persist_lock.lock().await;
                    tokio::task::spawn_blocking(move || {
                        persist_llm_usage_blocking(&writer, db_path, migration, record)
                    })
                    .await
                    .map_err(|err| format!("persist llm usage join failed: {err}"))
                    .and_then(|inner| inner)
                };
                if let Err(err) = result {
                    tracker.record_error(err.clone());
                    tracing::warn!("[llm] {err}");
                }
            });
        } else {
            if let Err(err) = persist_llm_usage_blocking(&writer, db_path, migration, record) {
                tracker.record_error(err.clone());
                tracing::warn!("[llm] {err}");
            }
        }
    }
}

fn parse_usage_tokens(usage: Option<&Value>) -> ChatUsageTokens {
    let token = |key: &str| {
        usage
            .and_then(|value| value.get(key))
            .and_then(Value::as_i64)
    };
    ChatUsageTokens {
        prompt_tokens: token("prompt_tokens"),
        completion_tokens: token("completion_tokens"),
        total_tokens: token("total_tokens"),
    }
}

fn completion_status_from_finish_reason(finish_reason: Option<&str>) -> CompletionStatusV1 {
    match finish_reason {
        Some("stop") => CompletionStatusV1::Complete,
        Some("length") => CompletionStatusV1::Truncated,
        _ => CompletionStatusV1::Unknown,
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[test]
    fn only_explicit_stop_is_complete_and_only_length_is_truncated() {
        assert_eq!(
            completion_status_from_finish_reason(Some("stop")),
            CompletionStatusV1::Complete
        );
        assert_eq!(
            completion_status_from_finish_reason(Some("length")),
            CompletionStatusV1::Truncated
        );
        for unknown in [None, Some(""), Some("null"), Some("content_filter")] {
            assert_eq!(
                completion_status_from_finish_reason(unknown),
                CompletionStatusV1::Unknown,
                "non-authoritative finish reason {unknown:?} must stay unknown"
            );
        }
    }
}

fn provider_host(base_url: &str) -> String {
    Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

fn is_retriable_billing_failure(resp_text: &str) -> bool {
    let lower = resp_text.to_ascii_lowercase();
    (lower.contains("balance") && lower.contains("insufficient"))
        || lower.contains("insufficient balance")
        || lower.contains("billing")
        || lower.contains("quota exceeded")
        || lower.contains("余额不足")
}

fn chat_auth_failure_reason(status: u16, resp_text: &str) -> String {
    let class = chat_auth_failure_class(resp_text);
    format!(
        "Chat auth failure {status}: class={class}; {}",
        redact_provider_response(resp_text)
    )
}

fn chat_auth_failure_class(resp_text: &str) -> &'static str {
    if is_retriable_billing_failure(resp_text) {
        "billing_or_quota"
    } else {
        "authentication_or_authorization"
    }
}

fn failure_class_for_status(status: u16, resp_text: &str) -> ProviderInvocationFailureClass {
    match status {
        401 => ProviderInvocationFailureClass::AuthFailed,
        403 if is_retriable_billing_failure(resp_text) => {
            ProviderInvocationFailureClass::ProviderExhausted
        }
        403 => ProviderInvocationFailureClass::AuthFailed,
        429 => ProviderInvocationFailureClass::ProviderExhausted,
        500..=599 => ProviderInvocationFailureClass::Transient,
        _ => ProviderInvocationFailureClass::LaneOutage,
    }
}

/// One usage row per call, never coalesced. The insert reuses the client's
/// retained vault handle when it is still valid (audit H1).
// `pub(in crate::llm)` so the writer tests can drive the exact production
// usage-persist boundary (the retained-handle window it runs through).
pub(in crate::llm) fn persist_llm_usage_blocking(
    writer: &crate::llm::ProviderPersistWriter,
    db_path: std::path::PathBuf,
    migration: memcore::MigrationAuthority,
    record: LlmUsageEvent,
) -> Result<(), String> {
    let db_path_str = db_path
        .to_str()
        .ok_or_else(|| "persist llm usage: invalid db path".to_string())?;
    let open_context = memcore::DbOpenContext {
        migration,
        required_profile: memcore::ProfileRequirement::AtLeast(memcore::StoreProfile::TachiFull),
        ..memcore::DbOpenContext::open_existing_deny()
    };
    let insert = |store: &memcore::MemoryStore| {
        store
            .record_llm_usage(&record)
            .map_err(|err| format!("persist llm usage insert: {err}"))
    };
    writer.write(&db_path, insert, || {
        let store = crate::llm::provider_health::StartupOwnedStore::new(
            memcore::MemoryStore::open_with_context_and_busy_timeout(
                db_path_str,
                &open_context,
                LLM_USAGE_PERSIST_SQLITE_BUSY_TIMEOUT,
            )
            .map_err(|err| format!("persist llm usage open db: {err}"))?,
        );
        // A failed insert — or a panic in it — closes the freshly opened
        // handle under startup ownership on the way out.
        insert(store.store())?;
        Ok((store.into_store(), ()))
    })
}

#[cfg(test)]
mod failure_class_tests {
    use super::*;

    #[test]
    fn spend_aware_failure_classes_are_stable_and_body_free() {
        assert_eq!(
            failure_class_for_status(401, "echoed secret and prompt"),
            ProviderInvocationFailureClass::AuthFailed
        );
        assert_eq!(
            failure_class_for_status(403, "account balance is insufficient"),
            ProviderInvocationFailureClass::ProviderExhausted
        );
        assert_eq!(
            failure_class_for_status(429, "quota body"),
            ProviderInvocationFailureClass::ProviderExhausted
        );
        assert_eq!(
            failure_class_for_status(503, "provider outage body"),
            ProviderInvocationFailureClass::Transient
        );
        assert_eq!(
            failure_class_for_status(400, "unexpected body"),
            ProviderInvocationFailureClass::LaneOutage
        );
        for class in [
            ProviderInvocationFailureClass::AuthFailed,
            ProviderInvocationFailureClass::ProviderExhausted,
            ProviderInvocationFailureClass::Transient,
            ProviderInvocationFailureClass::LaneOutage,
        ] {
            assert!(!class.as_str().contains("body"));
            assert!(!class.as_str().contains("secret"));
            assert!(!class.as_str().contains("prompt"));
        }
    }

    #[test]
    fn official_flash_suppresses_thinking_pro_does_not() {
        // Reads the default (env-unset) path of `should_disable_thinking`;
        // hold the global test lock and force the var unset so the env-matrix
        // tests in `thinking_suppression_alias_tests` cannot race this.
        let _guard = crate::test_support::global_test_lock().lock();
        let _env = crate::llm::tests::EnvRestore::unset("TACHI_DISABLE_THINKING_MODELS");
        assert!(
            super::super::super::LlmClient::should_disable_thinking(
                "https://api.deepseek.com/chat/completions",
                "deepseek-v4-flash",
            ),
            "Flash extract/distill probes empty-content when thinking is left on"
        );
        assert!(
            !super::super::super::LlmClient::should_disable_thinking(
                "https://api.deepseek.com/chat/completions",
                "deepseek-v4-pro",
            ),
            "Pro reasoning keeps official thinking unless env-overridden"
        );

        let mut flash = serde_json::json!({"model": "deepseek-v4-flash"});
        super::super::super::LlmClient::apply_thinking_suppression(
            &mut flash,
            "https://api.deepseek.com/chat/completions",
            "deepseek-v4-flash",
        );
        assert!(
            flash.get("enable_thinking").is_none(),
            "official DeepSeek does not document enable_thinking: {flash}"
        );
        assert_eq!(flash["thinking"]["type"], "disabled");

        let mut pro = serde_json::json!({"model": "deepseek-v4-pro"});
        super::super::super::LlmClient::apply_thinking_suppression(
            &mut pro,
            "https://api.deepseek.com/chat/completions",
            "deepseek-v4-pro",
        );
        assert!(pro.get("enable_thinking").is_none());
        assert!(pro.get("thinking").is_none());

        let mut siliconflow = serde_json::json!({"model": "Qwen/Qwen3.5-27B"});
        super::super::super::LlmClient::apply_thinking_suppression(
            &mut siliconflow,
            "https://api.siliconflow.cn/v1/chat/completions",
            "Qwen/Qwen3.5-27B",
        );
        assert_eq!(siliconflow["enable_thinking"], false);
        assert!(
            siliconflow.get("thinking").is_none(),
            "SiliconFlow does not document official DeepSeek thinking: {siliconflow}"
        );

        let mut custom = serde_json::json!({"model": "deepseek-v4-flash"});
        super::super::super::LlmClient::apply_thinking_suppression(
            &mut custom,
            "https://llm.example.test/v1/chat/completions",
            "deepseek-v4-flash",
        );
        assert!(
            custom.get("enable_thinking").is_none() && custom.get("thinking").is_none(),
            "unknown OpenAI-compatible hosts must not inherit either suppression field: {custom}"
        );

        let mut lookalike = serde_json::json!({"model": "deepseek-v4-flash"});
        super::super::super::LlmClient::apply_thinking_suppression(
            &mut lookalike,
            "https://api.deepseek.com.attacker.invalid/chat/completions",
            "deepseek-v4-flash",
        );
        assert!(
            lookalike.get("enable_thinking").is_none() && lookalike.get("thinking").is_none(),
            "probe-table lookalikes must not inherit DeepSeek suppression: {lookalike}"
        );
    }
}

/// #1967 alias repair: the official DeepSeek endpoint serves the Flash tier
/// under both the canonical long name and the short serving alias, and the
/// default classifier must recognize exactly those names — nothing broader.
#[cfg(test)]
mod thinking_suppression_alias_tests {
    use super::super::super::LlmClient;

    const OFFICIAL: &str = "https://api.deepseek.com/chat/completions";
    const LOOKALIKE_HOST: &str = "https://api.deepseek.com.attacker.invalid/chat/completions";
    const CUSTOM_HOST: &str = "https://llm.example.test/v1/chat/completions";
    const SILICONFLOW: &str = "https://api.siliconflow.cn/v1/chat/completions";

    #[test]
    fn official_flash_names_match_exactly_not_by_substring() {
        let _guard = crate::test_support::global_test_lock().lock();
        let _env = crate::llm::tests::EnvRestore::unset("TACHI_DISABLE_THINKING_MODELS");

        for flash_name in [
            "deepseek-v4-flash",
            "deepseek-flash",
            "DEEPSEEK-V4-FLASH",
            "DeepSeek-Flash",
        ] {
            assert!(
                LlmClient::should_disable_thinking(OFFICIAL, flash_name),
                "{flash_name} is an official Flash serving name and must suppress thinking"
            );
        }
        for lookalike_model in [
            "deepseek-v4-pro",
            "deepseek-pro",
            "deepseek-reasoner",
            "deepseek-flash-pro-experimental",
            "deepseek-v4-flashback",
            "not-deepseek-flash",
            "flash",
        ] {
            assert!(
                !LlmClient::should_disable_thinking(OFFICIAL, lookalike_model),
                "substring lookalike {lookalike_model} must not inherit Flash suppression"
            );
        }
    }

    #[test]
    fn flash_names_on_non_deepseek_hosts_stay_unsuppressed() {
        let _guard = crate::test_support::global_test_lock().lock();
        let _env = crate::llm::tests::EnvRestore::unset("TACHI_DISABLE_THINKING_MODELS");

        assert!(
            !LlmClient::should_disable_thinking(LOOKALIKE_HOST, "deepseek-flash"),
            "probe-table lookalike host must not inherit DeepSeek suppression"
        );
        assert!(
            !LlmClient::should_disable_thinking(CUSTOM_HOST, "deepseek-v4-flash"),
            "custom OpenAI-compatible host must not inherit DeepSeek suppression"
        );
        // Pre-existing SiliconFlow default rule is intentionally broader
        // (substring `deepseek`/`qwen`); this pin documents that it is
        // unchanged by the official-alias repair.
        assert!(LlmClient::should_disable_thinking(
            SILICONFLOW,
            "deepseek-flash"
        ));
        assert!(LlmClient::should_disable_thinking(
            SILICONFLOW,
            "Qwen/Qwen3.5-27B"
        ));
    }

    /// Pins `TACHI_DISABLE_THINKING_MODELS` semantics against the new alias:
    /// explicit values replace (not merge with) the default recognition, and
    /// an explicit list pinned before `deepseek-flash` was an official alias
    /// stays authoritative until the operator extends it — the code must not
    /// quietly ignore an explicit old config.
    #[test]
    fn explicit_env_override_replaces_default_alias_recognition() {
        let _guard = crate::test_support::global_test_lock().lock();

        for off in ["none", "false", "0"] {
            let _env = crate::llm::tests::EnvRestore::set("TACHI_DISABLE_THINKING_MODELS", off);
            for flash_name in ["deepseek-v4-flash", "deepseek-flash"] {
                assert!(
                    !LlmClient::should_disable_thinking(OFFICIAL, flash_name),
                    "explicit {off:?} must disable suppression even for official Flash"
                );
            }
        }
        for on in ["all", "1", "true"] {
            let _env = crate::llm::tests::EnvRestore::set("TACHI_DISABLE_THINKING_MODELS", on);
            assert!(LlmClient::should_disable_thinking(
                OFFICIAL,
                "deepseek-v4-pro"
            ));
            assert!(LlmClient::should_disable_thinking(
                OFFICIAL,
                "anything-else"
            ));
        }

        // The pre-alias explicit config shape: the short official alias is NOT
        // silently merged in. Operators must extend the list themselves
        // (owner-side config action documented in should_disable_thinking).
        {
            let _env = crate::llm::tests::EnvRestore::set(
                "TACHI_DISABLE_THINKING_MODELS",
                "deepseek-v4-flash",
            );
            assert!(LlmClient::should_disable_thinking(
                OFFICIAL,
                "deepseek-v4-flash"
            ));
            assert!(
                !LlmClient::should_disable_thinking(OFFICIAL, "deepseek-flash"),
                "explicit list replaces defaults; no silent alias merge"
            );
        }
        // The aligned explicit list from the pilot's config-side fix.
        {
            let _env = crate::llm::tests::EnvRestore::set(
                "TACHI_DISABLE_THINKING_MODELS",
                "deepseek-v4-flash,deepseek-flash",
            );
            assert!(LlmClient::should_disable_thinking(
                OFFICIAL,
                "deepseek-flash"
            ));
            assert!(LlmClient::should_disable_thinking(
                OFFICIAL,
                "deepseek-v4-flash"
            ));
        }
    }
}

#[cfg(test)]
mod luna_tests {
    use crate::LlmClient;

    #[test]
    fn only_official_luna_uses_the_completion_budget() {
        let endpoint = "https://api.openai.com/v1/chat/completions";
        let request =
            |url, model| LlmClient::chat_request_body(url, model, "policy", "input", 0.3, 512);
        let body = request(endpoint, "gpt-6-luna");
        assert_eq!(body["max_completion_tokens"], 512);
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body.get("temperature").is_none() && body.get("max_tokens").is_none());
        for other in [
            request(
                "https://api.openai.com.example/v1/chat/completions",
                "gpt-6-luna",
            ),
            request(endpoint, "gpt-6-luna-custom"),
        ] {
            assert_eq!(other["max_tokens"], 512);
            assert_eq!(other["temperature"], 0.3f32 as f64);
            assert!(other.get("max_completion_tokens").is_none());
            assert!(other.get("reasoning_effort").is_none());
        }
    }
}
