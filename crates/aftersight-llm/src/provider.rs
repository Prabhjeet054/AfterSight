//! The provider trait.

use std::future::Future;
use std::pin::Pin;

use futures_core::Stream;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::types::{GenerateRequest, ModelInfo, ModelSummary, Token};

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An answer as it is generated. It ends after [`Token::Done`], after an
/// error, or when the request is cancelled. Dropping it closes the
/// connection.
pub type TokenStream = Pin<Box<dyn Stream<Item = Result<Token, LlmError>> + Send>>;

/// A local chat model runtime.
///
/// There is no tool calling, function calling or any other way for the model
/// to act: it reads the request and writes text (ADR 0027).
pub trait LlmProvider: Send + Sync {
    /// The installed models.
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelSummary>, LlmError>>;

    /// Details of the installed model `id`.
    fn model_info<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<ModelInfo, LlmError>>;

    /// Starts an answer with the pinned model. The future resolves when the
    /// runtime has accepted the request; tokens then arrive on the stream.
    /// Cancelling `cancel` ends the stream and closes the connection.
    fn generate_stream(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<TokenStream, LlmError>>;
}

/// A shared provider is a provider (the daemon keeps one behind an `Arc`).
impl<P: LlmProvider + ?Sized> LlmProvider for std::sync::Arc<P> {
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelSummary>, LlmError>> {
        (**self).list_models()
    }

    fn model_info<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<ModelInfo, LlmError>> {
        (**self).model_info(id)
    }

    fn generate_stream(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<TokenStream, LlmError>> {
        (**self).generate_stream(request, cancel)
    }
}
