use serde::{Deserialize, Deserializer};
use tachi_model_api::ModelError;

pub const MAX_BATCH: usize = 128;

pub fn embedding_body(model: &str, input: &[String], input_type: &str) -> serde_json::Value {
    serde_json::json!({"model":model,"input":input,"input_type":input_type})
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

#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Dimension(ModelError),
}

impl From<BatchError> for ModelError {
    fn from(error: BatchError) -> Self {
        match error {
            BatchError::Invalid(_) => Self::InvalidResponse,
            BatchError::Dimension(error) => error,
        }
    }
}

pub fn parse_batch(
    body: &str,
    expected_count: usize,
    expected_dimension: usize,
) -> Result<Vec<Vec<f32>>, BatchError> {
    let JsonObject(VoyageBatch { data }) = serde_json::from_str(body).map_err(|e| {
        // Typed serde errors may quote the offending provider value. Emit
        // its location without copying provider-controlled text into logs.
        BatchError::Invalid(format!(
            "Invalid Voyage batch response at line {}, column {}: expected a data array of numeric embeddings with optional unsigned indexes",
            e.line(), e.column()
        ))
    })?;
    if data.len() != expected_count {
        return Err(BatchError::Invalid(format!(
            "Voyage batch returned {} embeddings for {} inputs",
            data.len(),
            expected_count
        )));
    }

    let mut embeddings = Vec::with_capacity(expected_count);
    for (expected_index, JsonObject(item)) in data.into_iter().enumerate() {
        if let Some(actual_index) = item.index {
            if actual_index != expected_index as u64 {
                return Err(BatchError::Invalid(format!(
                    "Voyage batch response index mismatch: expected {expected_index}, got {actual_index}"
                )));
            }
        }

        if item.embedding.len() != expected_dimension {
            return Err(BatchError::Dimension(ModelError::DimensionMismatch {
                expected: expected_dimension,
                actual: item.embedding.len(),
            }));
        }
        let vec: Vec<f32> = item.embedding.into_iter().map(|v| v as f32).collect();
        if let Some(coordinate) = vec.iter().position(|v| !v.is_finite()) {
            return Err(BatchError::Invalid(format!(
                "Invalid Voyage batch response: embedding {expected_index} coordinate {coordinate} exceeds finite f32 range"
            )));
        }
        embeddings.push(vec);
    }

    Ok(embeddings)
}
