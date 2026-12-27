//! Runtime-independent model interfaces.
mod chat;
mod embedding;
mod error;
mod rerank;

pub use chat::*;
pub use embedding::*;
pub use error::ModelError;
pub use rerank::*;

use std::future::Future;
use std::pin::Pin;

pub type ModelFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ModelError>> + Send + 'a>>;
