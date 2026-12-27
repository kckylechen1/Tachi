// helpers.rs — pure utility methods on LlmClient (no field access)
//
// Retry/backoff math and LLM response parsing. These read no `self` state, so
// they are grouped here independent of the rest of the client, together
// with the boundary every upstream response body passes through. They stay
// associated functions on `LlmClient` so call-sites (`Self::retry_delay`,
// `LlmClient::strip_code_fence`) are unchanged across the split.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

impl super::LlmClient {
    pub(super) fn retry_delay(attempt: usize) -> Duration {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Self::retry_delay_with_jitter(attempt, seed)
    }

    pub(super) fn retry_delay_with_jitter(attempt: usize, seed: u64) -> Duration {
        let multiplier = 1u64 << attempt.saturating_sub(1).min(4);
        let base_ms = Self::BASE_RETRY_DELAY_MS * multiplier;
        let jitter_ms = ((base_ms * Self::RETRY_JITTER_PERCENT) / 100).max(1);
        let mixed =
            seed ^ (attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ base_ms.rotate_left(17);
        Duration::from_millis(base_ms + (mixed % (jitter_ms + 1)))
    }

    /// Remove ```json markdown code fences from a response
    pub fn strip_code_fence(text: &str) -> &str {
        memcore::noise::strip_code_fence(text)
    }

    /// Extract the first complete JSON object/array from an LLM response,
    /// after its reasoning and any prose markers.
    pub fn extract_json_payload(text: &str) -> Result<&str, String> {
        memcore::noise::extract_json_payload(text)
    }
}

pub(super) use tachi_model_http::{read_upstream_body, redact_provider_response};
