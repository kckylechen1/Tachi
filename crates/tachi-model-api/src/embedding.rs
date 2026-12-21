use crate::ModelFuture;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    Query,
    Document,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingSpec {
    pub provider: String,
    pub model: String,
    pub dimensions: usize,
    pub input_version: u32,
}

pub trait Embedder: Send + Sync {
    fn spec(&self) -> EmbeddingSpec;

    fn embed<'a>(&'a self, texts: &'a [String], kind: InputKind) -> ModelFuture<'a, Vec<Vec<f32>>>;
}
