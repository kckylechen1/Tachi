//! One Responses POST, with a shared cap on all bytes consumed from the provider.
use super::{frame, wire::charge};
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
        .read_timeout(Duration::from_secs(15))
        .build()
}

pub(super) struct Outcome {
    pub state: &'static str,
    pub detail: Option<&'static str>,
    pub served_model: Option<String>,
    pub usage: Option<Value>,
    pub retry_after_secs: Option<u64>,
}

impl Outcome {
    pub fn new(state: &'static str) -> Self {
        Self {
            state,
            detail: None,
            served_model: None,
            usage: None,
            retry_after_secs: None,
        }
    }
    pub fn unknown(detail: &'static str) -> Self {
        Self {
            detail: Some(detail),
            ..Self::new("outcome_unknown")
        }
    }
}

fn terminal(response: &Value, model: &str, rates: (u64, u64)) -> Outcome {
    let Some(served) = response["model"].as_str() else {
        return Outcome::unknown("missing_model");
    };
    if served != model {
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
    let usage=usage["input_tokens"].as_u64().zip(usage["output_tokens"].as_u64())
        .map(|(input,output)|json!({"input_tokens":input,"output_tokens":output,"cost_micros":charge(input,output,rates.0,rates.1)}));
    Outcome {
        served_model: Some(served.to_owned()),
        usage,
        ..Outcome::new(state)
    }
}

// Forward only output items consumed by the text/function client. Provider error
// bodies, echoed instructions, metadata and headers never enter the local stream.
async fn output<W: AsyncWrite + Unpin>(
    w: &mut W,
    r: &Value,
    model: &str,
    rates: (u64, u64),
) -> Outcome {
    let end = terminal(r, model, rates);
    if !matches!(end.state, "completed" | "truncated" | "incomplete") {
        return end;
    }
    let Some(items) = r["output"].as_array() else {
        return Outcome::unknown("invalid_output");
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
                    return Outcome::unknown("invalid_message");
                };
                for p in parts {
                    match p["type"].as_str() {
                        Some("output_text") if p["text"].is_string() => {
                            result.push(json!({"type":"output_text","text":p["text"]}))
                        }
                        Some("refusal") if p["refusal"].is_string() => {
                            result.push(json!({"type":"refusal","refusal":p["refusal"]}))
                        }
                        _ => return Outcome::unknown("unsupported_output"),
                    }
                }
            }
            // An opaque reasoning item requires a different history contract.
            _ => return Outcome::unknown("unsupported_output"),
        }
    }
    if frame(w, &json!({"output":result})).await.is_err() {
        return Outcome::unknown("consumer_lost");
    }
    end
}

async fn event<W: AsyncWrite + Unpin>(
    w: &mut W,
    data: &[u8],
    model: &str,
    rates: (u64, u64),
    identified: &mut bool,
) -> Option<Outcome> {
    let Ok(v) = serde_json::from_slice::<Value>(data) else {
        return Some(Outcome::unknown("invalid_event"));
    };
    let Some(kind) = v["type"].as_str() else {
        return Some(Outcome::unknown("invalid_event"));
    };
    if kind == "response.created" {
        if *identified || v["response"]["model"].as_str() != Some(model) {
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
            Some(output(w, &v["response"], model, rates).await)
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
    model: &str,
    rates: (u64, u64),
    w: &mut W,
) -> Outcome {
    let mut response = match request.send().await {
        Ok(r) => r,
        Err(_) => return Outcome::unknown("transport"),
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
        match response.chunk().await {
            Ok(Some(chunk)) => {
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
                        if let Some(end) = event(w, &data, model, rates, &mut identified).await {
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
            Ok(None) if !stream => {
                return match serde_json::from_slice(&buf) {
                    Ok(r) => output(w, &r, model, rates).await,
                    Err(_) => Outcome::unknown("invalid_response"),
                }
            }
            Ok(None) => return Outcome::unknown("missing_terminal"),
            Err(_) => return Outcome::unknown("transport"),
        }
    }
}
