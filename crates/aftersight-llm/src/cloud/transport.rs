//! The way a cloud request leaves: the egress broker (Prompt 11), behind a
//! trait so tests can answer without a network.

use aftersight_egress::{Bytes, CloudRequest, EgressBroker, EgressError, HeaderMap, Url};

use crate::provider::BoxFuture;

/// A response body, read in chunks.
pub trait CloudBody: Send {
    /// The next chunk, or `None` at the end.
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, EgressError>>;
}

/// A provider's answer: its status and body.
pub struct CloudReply {
    /// HTTP status.
    pub status: u16,
    /// The body.
    pub body: Box<dyn CloudBody>,
}

impl std::fmt::Debug for CloudReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CloudReply").field("status", &self.status).finish_non_exhaustive()
    }
}

/// Sends cloud requests. [`EgressBroker`] in the daemon.
pub trait CloudTransport: Send + Sync {
    /// An approved payload: preview or grant, budget, ledger (the broker's
    /// `send_payload`).
    fn send(&self, request: CloudRequest) -> BoxFuture<'_, Result<CloudReply, EgressError>>;
    /// A `GET` with no user content (key check, model list).
    fn account_get(
        &self,
        provider_id: i64,
        url: Url,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<CloudReply, EgressError>>;
}

struct BrokerBody(aftersight_egress::Response);

impl CloudBody for BrokerBody {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, EgressError>> {
        Box::pin(self.0.chunk())
    }
}

impl CloudTransport for EgressBroker {
    fn send(&self, request: CloudRequest) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        Box::pin(async move {
            let response = self.send_payload(request).await?;
            Ok(CloudReply {
                status: response.status().as_u16(),
                body: Box::new(BrokerBody(response)),
            })
        })
    }

    fn account_get(
        &self,
        provider_id: i64,
        url: Url,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        Box::pin(async move {
            let response = self.cloud_account_get(provider_id, url, headers).await?;
            Ok(CloudReply {
                status: response.status().as_u16(),
                body: Box::new(BrokerBody(response)),
            })
        })
    }
}

/// Reads a whole body up to `cap` bytes.
///
/// # Errors
///
/// The broker's error, or [`EgressError::TooLarge`] past `cap`.
pub async fn read_all(body: &mut dyn CloudBody, cap: usize) -> Result<Vec<u8>, EgressError> {
    let mut out = Vec::new();
    while let Some(chunk) = body.chunk().await? {
        if out.len() + chunk.len() > cap {
            return Err(EgressError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}
