//! Chat under a governor permit (Prompt 19, ADR 0025).
//!
//! An answer holds a [`WorkClass::Llm`] permit from before the request is
//! sent until its stream ends or is dropped. While it is held, embedding and
//! backfill permits yield and new ones wait, so background ML does not
//! compete with the model the user is waiting on. Only one answer runs at a
//! time; a second waits for the first (or for its own cancellation).

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use aftersight_governor::{Cost, Governor, Permit, WorkClass};
use futures_core::Stream;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::provider::{BoxFuture, LlmProvider, TokenStream};
use crate::types::{GenerateRequest, ModelInfo, ModelSummary, Token};

/// `inner` with chat requests admitted by `governor`.
pub struct Governed<P> {
    inner: P,
    governor: Arc<Governor>,
}

impl<P> Governed<P> {
    /// Wraps `inner`.
    pub fn new(inner: P, governor: Arc<Governor>) -> Self {
        Self { inner, governor }
    }

    /// The wrapped provider.
    pub fn inner(&self) -> &P {
        &self.inner
    }
}

impl<P: LlmProvider> LlmProvider for Governed<P> {
    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelSummary>, LlmError>> {
        self.inner.list_models()
    }

    fn model_info<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<ModelInfo, LlmError>> {
        self.inner.model_info(id)
    }

    fn generate_stream(
        &self,
        request: GenerateRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<TokenStream, LlmError>> {
        Box::pin(async move {
            let permit = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                permit = self.governor.acquire(WorkClass::Llm, Cost::ONE) => permit,
            };
            let stream = self.inner.generate_stream(request, cancel).await?;
            Ok(Box::pin(Held { stream, permit: Some(permit) }) as TokenStream)
        })
    }
}

/// An answer stream that gives its permit back when it ends or is dropped.
struct Held {
    stream: TokenStream,
    permit: Option<Permit>,
}

impl Stream for Held {
    type Item = Result<Token, LlmError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.stream.as_mut().poll_next(context);
        if matches!(next, Poll::Ready(None | Some(Err(_) | Ok(Token::Done(_))))) {
            self.permit = None;
        }
        next
    }
}
