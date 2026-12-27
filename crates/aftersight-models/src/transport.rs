//! Model file fetches, through the egress broker (P2-11, ADR 0046).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use aftersight_egress::{EgressBroker, EgressError, Initiator, StatusCode};
use bytes::Bytes;
use url::Url;

use crate::error::ModelError;
use crate::policy::manifest_url_allowed;

/// A boxed future, so [`Transport`] can be a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The start of an HTTP response body.
pub struct FetchResponse {
    /// `true` for `206 Partial Content` starting at the requested offset;
    /// `false` for `200 OK` with the whole file.
    pub partial: bool,
    /// Total size from `Content-Range` or `Content-Length`, when the server sent it.
    pub total_bytes: Option<u64>,
    /// The body.
    pub body: Box<dyn FetchBody>,
}

/// A streamed response body.
pub trait FetchBody: Send {
    /// The next chunk, or `None` at the end.
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, ModelError>>;
}

/// Fetches a manifest URL, from byte `offset` when it is above zero.
///
/// [`BrokerTransport`] is the only production implementation. Tests use an
/// in-memory one. Whatever the transport, every byte is checked against the
/// signed manifest's size and SHA-256 before a model is installed.
pub trait Transport: Send + Sync {
    /// Starts a GET.
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
        offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>>;
}

/// Downloads through [`EgressBroker::model_download`], purpose
/// `ModelDownload`: the publisher host allowlist and its CDN redirects, rustls
/// with the OS and Mozilla roots, no proxy unless the settings name one, no
/// decompression, no private addresses, the egress ledger, Offline mode and
/// the kill switch. Every fetch is a user action: the store never downloads
/// on its own.
pub struct BrokerTransport {
    broker: Arc<EgressBroker>,
}

impl BrokerTransport {
    /// Fetches through `broker`.
    #[must_use]
    pub fn new(broker: Arc<EgressBroker>) -> Self {
        Self { broker }
    }
}

/// The broker's refusal as a model network error, with the Phase 1 messages
/// where there was one. Static text, no URL.
fn network(err: EgressError) -> ModelError {
    match err {
        EgressError::Redirect => ModelError::Network("a redirect left the allowed model hosts"),
        EgressError::Timeout => ModelError::Network("the model host timed out"),
        EgressError::Network(_) => ModelError::Network("could not reach the model host"),
        EgressError::HostNotAllowed => ModelError::Network("the model url is not on the allowlist"),
        EgressError::Cancelled => ModelError::Network("the model download was stopped"),
        other => ModelError::Network(other.message()),
    }
}

impl Transport for BrokerTransport {
    fn fetch<'a>(
        &'a self,
        url: &'a Url,
        offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>> {
        Box::pin(async move {
            // The manifest was checked at load, the broker checks again; and here.
            if !manifest_url_allowed(url) {
                return Err(ModelError::Network("the model url is not on the allowlist"));
            }
            let response =
                self.broker.model_download(url, offset, Initiator::User).await.map_err(network)?;
            let status = response.status();
            let (partial, total_bytes) = if status == StatusCode::PARTIAL_CONTENT {
                let range = response
                    .headers()
                    .get(aftersight_egress::header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_range)
                    .ok_or(ModelError::Network("the model host sent a bad Content-Range"))?;
                if range.0 != offset {
                    return Err(ModelError::Network("the model host resumed at the wrong offset"));
                }
                (true, range.1)
            } else if status == StatusCode::OK {
                (false, response.content_length())
            } else {
                return Err(ModelError::Network("the model host refused the download"));
            };
            Ok(FetchResponse { partial, total_bytes, body: Box::new(BrokerBody(response)) })
        })
    }
}

/// Refuses every fetch ([`crate::ModelStore::without_network`]).
pub(crate) struct NoNetwork;

impl Transport for NoNetwork {
    fn fetch<'a>(
        &'a self,
        _url: &'a Url,
        _offset: u64,
    ) -> BoxFuture<'a, Result<FetchResponse, ModelError>> {
        Box::pin(async { Err(ModelError::Network("this model store does not download")) })
    }
}

struct BrokerBody(aftersight_egress::Response);

impl FetchBody for BrokerBody {
    fn next_chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, ModelError>> {
        Box::pin(async move {
            self.0.chunk().await.map_err(|err| match err {
                EgressError::Timeout => ModelError::Network("the model download stalled"),
                EgressError::Network(_) => {
                    ModelError::Network("the model download was interrupted")
                }
                other => network(other),
            })
        })
    }
}

/// Parses `bytes <start>-<end>/<total>` into the start and, when known, the total.
pub(crate) fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end: u64 = end.parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total == "*" {
        None
    } else {
        let total: u64 = total.parse().ok()?;
        if end >= total {
            return None;
        }
        Some(total)
    };
    Some((start, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_is_parsed_strictly() {
        assert_eq!(parse_content_range("bytes 100-199/200"), Some((100, Some(200))));
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, None)));
        for bad in
            ["bytes 100-99/200", "bytes 0-200/200", "100-199/200", "bytes a-b/c", "bytes 1-2"]
        {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
    }
}
