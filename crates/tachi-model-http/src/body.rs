/// Upper bound on one upstream response body. Providers answer these requests
/// with JSON documents of at most a few MiB, so a larger body is treated as
/// one that never finished arriving.
pub const MAX_UPSTREAM_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Why an upstream response body could not be used.
#[derive(Debug)]
pub enum ResponseBodyError {
    /// The transport failed before the body was complete.
    Transport(reqwest::Error),
    /// The body grew past [`MAX_UPSTREAM_RESPONSE_BYTES`].
    TooLarge,
}

impl From<reqwest::Error> for ResponseBodyError {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(error)
    }
}

impl std::fmt::Display for ResponseBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "{error}"),
            Self::TooLarge => {
                write!(
                    f,
                    "response body exceeded {MAX_UPSTREAM_RESPONSE_BYTES} bytes"
                )
            }
        }
    }
}

impl ResponseBodyError {
    /// Whether the request's own time budget ran out. A body cut off at the
    /// byte cap is not that: the connection was delivering.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Transport(error) if error.is_timeout())
    }
}

/// First boundary for an untrusted provider response body. Callers may inspect
/// the body in memory to classify a retry, but errors, health state, outage
/// aggregation, and tracing receive only this bounded marker.
pub fn redact_provider_response(resp_text: &str) -> String {
    format!("provider response redacted ({} bytes)", resp_text.len())
}

/// `Response::text` with an upper bound: at most
/// [`MAX_UPSTREAM_RESPONSE_BYTES`] are read, then the body is decoded as
/// UTF-8. A body that declares another charset is not re-encoded; every
/// supported provider answers UTF-8 JSON.
pub async fn read_upstream_body(
    mut response: reqwest::Response,
) -> Result<String, ResponseBodyError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_UPSTREAM_RESPONSE_BYTES {
            return Err(ResponseBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&body);
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}
