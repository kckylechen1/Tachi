//! One Responses POST, with a shared cap on all bytes consumed from the provider.
use super::{frame, wire::charge_with_cached};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWrite;

const MAX_RESPONSE: usize = 1024 * 1024;
const MAX_EVENT: usize = 64 * 1024;

pub(super) fn client() -> Result<reqwest::Client, reqwest::Error> {
    crate::ensure_tls_provider();
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only()
        .connect_timeout(Duration::from_secs(5))
        .build()
}

pub(super) struct Outcome {
    pub state: &'static str,
    pub detail: Option<&'static str>,
    pub served_model: Option<String>,
    pub usage: Option<Value>,
    pub retry_after_secs: Option<u64>,
    pub provider_state: Option<&'static str>,
    pub delivery: Option<&'static str>,
    pub output_frame: Option<Value>,
}

impl Outcome {
    pub fn new(state: &'static str) -> Self {
        Self {
            state,
            detail: None,
            served_model: None,
            usage: None,
            retry_after_secs: None,
            provider_state: None,
            delivery: None,
            output_frame: None,
        }
    }
    pub fn unknown(detail: &'static str) -> Self {
        Self {
            detail: Some(detail),
            ..Self::new("outcome_unknown")
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ResponsePolicy<'a> {
    pub model: &'a str,
    pub rates: (u64, u64),
    pub cached_prompt_rate: Option<u64>,
    pub allow_reasoning: bool,
}

fn terminal(response: &Value, policy: ResponsePolicy<'_>) -> Outcome {
    let Some(served) = response["model"].as_str() else {
        return Outcome::unknown("missing_model");
    };
    if served != policy.model {
        return Outcome::unknown("served_model_mismatch");
    }
    let state = match response["status"].as_str() {
        Some("completed") => "completed",
        Some("incomplete") if response["incomplete_details"]["reason"] == "max_output_tokens" => {
            "truncated"
        }
        Some("incomplete") => "incomplete",
        Some("failed") => "provider_failure",
        _ => return Outcome::unknown("invalid_terminal"),
    };
    let usage = &response["usage"];
    let usage = usage["input_tokens"]
        .as_u64()
        .zip(usage["output_tokens"].as_u64())
        .map(|(input, output)| {
            let cached = usage["input_tokens_details"]["cached_tokens"].as_u64();
            let reasoning = usage["output_tokens_details"]["reasoning_tokens"].as_u64();
            let cost = charge_with_cached(
                input,
                cached.unwrap_or(0),
                output,
                policy.rates.0,
                policy.cached_prompt_rate,
                policy.rates.1,
            );
            let mut usage = json!({"input_tokens":input,"output_tokens":output,"cost_micros":cost});
            if let Some(count) = cached {
                usage["cached_input_tokens"] = json!(count);
            }
            if let Some(count) = reasoning {
                usage["reasoning_tokens"] = json!(count);
            }
            usage
        });
    Outcome {
        provider_state: Some(state),
        served_model: Some(served.to_owned()),
        usage,
        ..Outcome::new(state)
    }
}

// Forward only output items consumed by the text/function client. Provider error
// bodies, echoed instructions, metadata and headers never enter the local stream.
#[cfg(test)]
fn output(r: &Value, model: &str, rates: (u64, u64)) -> Outcome {
    decode_output(
        r,
        ResponsePolicy {
            model,
            rates,
            cached_prompt_rate: None,
            allow_reasoning: false,
        },
    )
}

fn decode_output(r: &Value, policy: ResponsePolicy<'_>) -> Outcome {
    let mut end = terminal(r, policy);
    if matches!(end.state, "completed" | "truncated" | "incomplete") {
        match output_items(r, policy.allow_reasoning) {
            Ok(items) => end.output_frame = Some(json!({"output":items})),
            Err(detail) => {
                end.state = "protocol_error";
                end.detail = Some(detail);
            }
        }
    }
    end
}

fn output_items(r: &Value, allow_reasoning: bool) -> Result<Vec<Value>, &'static str> {
    let Some(items) = r["output"].as_array() else {
        return Err("invalid_output");
    };
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        match item["type"].as_str() {
            Some("function_call")
                if ["call_id", "name", "arguments"]
                    .iter()
                    .all(|k| item[k].is_string()) =>
            {
                result.push(json!({"type":"function_call","call_id":item["call_id"],"name":item["name"],"arguments":item["arguments"]}));
            }
            Some("message") => {
                let Some(parts) = item["content"].as_array() else {
                    return Err("invalid_message");
                };
                for p in parts {
                    match p["type"].as_str() {
                        Some("output_text") if p["text"].is_string() => {
                            result.push(json!({"type":"output_text","text":p["text"]}))
                        }
                        Some("refusal") if p["refusal"].is_string() => {
                            result.push(json!({"type":"refusal","refusal":p["refusal"]}))
                        }
                        _ => return Err("unsupported_output"),
                    }
                }
            }
            Some("reasoning") if allow_reasoning => continue,
            _ => return Err("unsupported_output"),
        }
    }
    Ok(result)
}

async fn event<W: AsyncWrite + Unpin>(
    w: &mut W,
    data: &[u8],
    policy: ResponsePolicy<'_>,
    identified: &mut bool,
) -> Option<Outcome> {
    let Ok(v) = serde_json::from_slice::<Value>(data) else {
        return Some(Outcome::unknown("invalid_event"));
    };
    let Some(kind) = v["type"].as_str() else {
        return Some(Outcome::unknown("invalid_event"));
    };
    if kind == "response.created" {
        if *identified || v["response"]["model"].as_str() != Some(policy.model) {
            return Some(Outcome::unknown("served_model_mismatch"));
        }
        *identified = true;
        return None;
    }
    if !*identified && kind != "error" {
        return Some(Outcome::unknown("missing_stream_identity"));
    }
    match kind {
        "response.completed" | "response.incomplete" | "response.failed" => {
            if kind.strip_prefix("response.") != v["response"]["status"].as_str() {
                return Some(Outcome::unknown("invalid_terminal"));
            }
            Some(decode_output(&v["response"], policy))
        }
        "error" => Some(Outcome::unknown("provider_stream_error")),
        "response.output_text.delta"
        | "response.function_call_arguments.delta"
        | "response.refusal.delta" => {
            if !v["delta"].is_string() || !v["output_index"].is_u64() {
                return Some(Outcome::unknown("invalid_delta"));
            }
            let e = json!({"event":kind,"output_index":v["output_index"],"content_index":v["content_index"].as_u64(),"delta":v["delta"]});
            frame(w, &e)
                .await
                .err()
                .map(|_| Outcome::unknown("consumer_lost"))
        }
        "response.output_item.added" if v["item"]["type"] == "function_call" => {
            let i = &v["item"];
            if !i["call_id"].is_string() || !i["name"].is_string() || !v["output_index"].is_u64() {
                return Some(Outcome::unknown("invalid_tool"));
            }
            frame(w,&json!({"event":kind,"output_index":v["output_index"],"call_id":i["call_id"],"name":i["name"]})).await.err().map(|_|Outcome::unknown("consumer_lost"))
        }
        _ => None,
    }
}

pub(super) async fn run<W: AsyncWrite + Unpin>(
    request: reqwest::RequestBuilder,
    stream: bool,
    policy: ResponsePolicy<'_>,
    w: &mut W,
) -> Outcome {
    let idle_timeout = Duration::from_secs(if policy.allow_reasoning { 120 } else { 15 });
    let Ok(Ok(mut response)) = tokio::time::timeout(idle_timeout, request.send()).await else {
        return Outcome::unknown("transport");
    };
    if !response.status().is_success() {
        let code = match response.status().as_u16() {
            401 | 403 => "upstream_auth",
            429 => "rate_limited",
            500..=599 => "upstream_unavailable",
            _ => "upstream_rejected",
        };
        let retry_after_secs = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        return Outcome {
            retry_after_secs,
            ..Outcome::unknown(code)
        };
    }
    let mut buf = Vec::new();
    let mut data = Vec::new();
    let mut total = 0;
    let mut identified = false;
    loop {
        match tokio::time::timeout(idle_timeout, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                total += chunk.len();
                if total > MAX_RESPONSE {
                    return Outcome::unknown("response_limit");
                }
                if !stream {
                    buf.extend_from_slice(&chunk);
                    continue;
                }
                for &b in chunk.iter() {
                    if b != b'\n' {
                        if buf.len() + data.len() >= MAX_EVENT {
                            return Outcome::unknown("event_limit");
                        }
                        buf.push(b);
                        continue;
                    }
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    if buf.is_empty() && !data.is_empty() {
                        if let Some(end) = event(w, &data, policy, &mut identified).await {
                            return end;
                        }
                        data.clear();
                    } else if let Some(rest) = buf.strip_prefix(b"data:") {
                        if !data.is_empty() {
                            data.push(b'\n');
                        }
                        data.extend_from_slice(rest.strip_prefix(b" ").unwrap_or(rest));
                    }
                    buf.clear();
                }
            }
            Ok(Ok(None)) if !stream => {
                return match serde_json::from_slice(&buf) {
                    Ok(r) => decode_output(&r, policy),
                    Err(_) => Outcome::unknown("invalid_response"),
                }
            }
            Ok(Ok(None)) => return Outcome::unknown("missing_terminal"),
            Ok(Err(_)) | Err(_) => return Outcome::unknown("transport"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unsupported_output_still_settles_the_known_attempt() {
        let body = serde_json::json!({"status":"completed","model":"fixture","usage":{"input_tokens":9,"output_tokens":2},"output":[{"type":"reasoning"}]});
        let end = super::output(&body, "fixture", (1_000_000, 1_000_000));
        assert_eq!(end.state, "protocol_error");
        assert_eq!(end.provider_state, Some("completed"));
        assert_eq!(end.served_model.as_deref(), Some("fixture"));
        assert_eq!(end.usage.unwrap()["cost_micros"], 11);
        assert!(end.output_frame.is_none());
    }
}
