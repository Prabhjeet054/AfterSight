//! The egress ledger: one record per request, allowed or refused.
//!
//! A [`LedgerRecord`] says what left, when, where, how big and which data
//! classes. It never holds the payload: only its SHA-256. The daemon writes
//! records to `egress_ledger` through the DB writer, which HMAC-chains each
//! row to the previous one under the audit key.

use std::fmt;
use std::sync::{Mutex, PoisonError};

use crate::resolve::BoxFuture;

/// How a request ended. Stored as `egress_ledger.outcome`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A 2xx response, read to the end.
    Ok,
    /// A response with another status, read to the end.
    Http(u16),
    /// A redirect the broker followed; the next hop has its own record.
    Redirect,
    /// Offline mode is on.
    RefusedOffline,
    /// "Stop all network activity" is in force.
    RefusedStopped,
    /// The host is not on the purpose's allowlist, or the URL breaks a rule.
    RefusedHost,
    /// The host resolved to a private, loopback or link-local address, or did
    /// not resolve.
    RefusedAddress,
    /// The approval token is missing, reused, of the wrong kind, or bound to
    /// another payload.
    RefusedApproval,
    /// A header or the body breaks a rule.
    RefusedRequest,
    /// Over the purpose's request rate.
    RefusedRate,
    /// Over the global bytes-per-hour ceiling.
    RefusedCeiling,
    /// A redirect to a host the purpose may not reach.
    RefusedRedirect,
    /// The response was larger than the purpose allows.
    TooLarge,
    /// The total or read timeout passed.
    Timeout,
    /// Cancelled by the kill switch, shutdown, or the caller.
    Cancelled,
    /// Connection, TLS or protocol failure.
    NetworkError,
    /// The monthly cloud budget would be passed.
    RefusedBudget,
    /// The user cancelled the preview, or it expired.
    RefusedPreview,
}

impl Outcome {
    /// The stored label.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Ok => "ok".to_owned(),
            Self::Http(status) => {
                let mut label = String::from("http_");
                label.push_str(&status.to_string());
                label
            }
            Self::Redirect => "redirect".to_owned(),
            Self::RefusedOffline => "refused_offline".to_owned(),
            Self::RefusedStopped => "refused_stopped".to_owned(),
            Self::RefusedHost => "refused_host".to_owned(),
            Self::RefusedAddress => "refused_address".to_owned(),
            Self::RefusedApproval => "refused_approval".to_owned(),
            Self::RefusedRequest => "refused_request".to_owned(),
            Self::RefusedRate => "refused_rate".to_owned(),
            Self::RefusedCeiling => "refused_ceiling".to_owned(),
            Self::RefusedRedirect => "refused_redirect".to_owned(),
            Self::TooLarge => "too_large".to_owned(),
            Self::Timeout => "timeout".to_owned(),
            Self::Cancelled => "cancelled".to_owned(),
            Self::NetworkError => "network_error".to_owned(),
            Self::RefusedBudget => "refused_budget".to_owned(),
            Self::RefusedPreview => "refused_preview".to_owned(),
        }
    }

    /// True for outcomes where nothing was sent.
    #[must_use]
    pub fn refused(self) -> bool {
        matches!(
            self,
            Self::RefusedOffline
                | Self::RefusedStopped
                | Self::RefusedHost
                | Self::RefusedAddress
                | Self::RefusedApproval
                | Self::RefusedRequest
                | Self::RefusedRate
                | Self::RefusedCeiling
                | Self::RefusedBudget
                | Self::RefusedPreview
        )
    }
}

/// One `egress_ledger` row, before the DB writer chains it.
#[derive(Clone, PartialEq, Eq)]
pub struct LedgerRecord {
    /// Unix milliseconds when the request was decided.
    pub ts: i64,
    /// [`crate::Purpose::label`].
    pub purpose: String,
    /// The host of this hop, lowercase. `-` when the URL had none.
    pub host: String,
    /// Body bytes sent (0 when refused).
    pub bytes_out: u64,
    /// Body bytes received.
    pub bytes_in: u64,
    /// [`crate::DataClasses::bits`].
    pub data_classes: u32,
    /// Redactions the outbound pipeline made.
    pub redaction_count: u32,
    /// Pseudonyms the outbound pipeline used.
    pub pseudonym_count: u32,
    /// Lowercase hex SHA-256 of the exact body bytes (sent, or that would
    /// have been sent).
    pub payload_sha256: String,
    /// [`crate::ApprovalKind::label`].
    pub approval: String,
    /// [`Outcome::label`].
    pub outcome: String,
    /// The host is a cloud provider the user marked as a private gateway.
    pub private_gateway: bool,
    /// `cloud_providers.id`, for a cloud purpose (P2-14).
    pub provider_id: Option<i64>,
    /// Milliseconds of audio sent, for cloud speech-to-text (P2-14).
    pub audio_ms: Option<u64>,
}

/// Field values are metadata, never content; shown in full.
impl fmt::Debug for LedgerRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LedgerRecord")
            .field("ts", &self.ts)
            .field("purpose", &self.purpose)
            .field("host", &self.host)
            .field("bytes_out", &self.bytes_out)
            .field("bytes_in", &self.bytes_in)
            .field("data_classes", &self.data_classes)
            .field("approval", &self.approval)
            .field("outcome", &self.outcome)
            .field("private_gateway", &self.private_gateway)
            .field("provider_id", &self.provider_id)
            .field("audio_ms", &self.audio_ms)
            .finish_non_exhaustive()
    }
}

/// The ledger could not be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedgerError;

impl fmt::Display for LedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the egress ledger could not be written")
    }
}

impl std::error::Error for LedgerError {}

/// Where ledger records go. The daemon's implementation appends through the
/// DB writer; tests use [`MemoryLedger`].
pub trait LedgerSink: Send + Sync {
    /// Appends one record.
    fn append(&self, record: LedgerRecord) -> BoxFuture<'_, Result<(), LedgerError>>;

    /// True when an append would be accepted now. Checked before a request
    /// that may carry user content is sent.
    fn ready(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
}

/// An in-memory ledger for tests and the test model host.
#[derive(Default)]
pub struct MemoryLedger {
    records: Mutex<Vec<LedgerRecord>>,
    failing: std::sync::atomic::AtomicBool,
}

impl MemoryLedger {
    /// An empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every record so far, in order.
    #[must_use]
    pub fn records(&self) -> Vec<LedgerRecord> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Makes every later append fail, to test the fail-closed path.
    pub fn fail(&self) {
        self.failing.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_failing(&self) -> bool {
        self.failing.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl LedgerSink for MemoryLedger {
    fn append(&self, record: LedgerRecord) -> BoxFuture<'_, Result<(), LedgerError>> {
        Box::pin(async move {
            if self.is_failing() {
                return Err(LedgerError);
            }
            self.records.lock().unwrap_or_else(PoisonError::into_inner).push(record);
            Ok(())
        })
    }

    fn ready(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { !self.is_failing() })
    }
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_labels_are_stable() {
        assert_eq!(Outcome::Ok.label(), "ok");
        assert_eq!(Outcome::Http(429).label(), "http_429");
        assert_eq!(Outcome::RefusedOffline.label(), "refused_offline");
        assert_eq!(Outcome::Cancelled.label(), "cancelled");
        assert!(Outcome::RefusedAddress.refused());
        assert!(!Outcome::Timeout.refused());
    }

    #[test]
    fn hex_is_lowercase() {
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }
}
