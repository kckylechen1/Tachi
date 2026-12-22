/// Safe for diagnostics. Never retain provider messages, URLs or request data.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("model not configured")]
    NotConfigured,
    #[error("model authorization failed")]
    Unauthorized,
    #[error("model rate limited")]
    RateLimited { retry_after_ms: Option<u64> },
    #[error("model request timed out")]
    Timeout,
    #[error("model transport failed")]
    Transport,
    #[error("invalid model response")]
    InvalidResponse,
    #[error("Expected {expected}-dim embedding, got {actual}")]
    DimensionMismatch { expected: usize, actual: usize },
    #[error("model input too large")]
    InputTooLarge,
    #[error("unsupported model capability")]
    UnsupportedCapability,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_preserve_dimensions_and_keep_retry_metadata_structured() {
        assert_eq!(
            ModelError::DimensionMismatch {
                expected: 1024,
                actual: 512
            }
            .to_string(),
            "Expected 1024-dim embedding, got 512"
        );
        assert_eq!(
            ModelError::RateLimited {
                retry_after_ms: Some(3000)
            }
            .to_string(),
            ModelError::RateLimited {
                retry_after_ms: None
            }
            .to_string()
        );
    }
}
