//! Broker errors. Messages are static and never contain a URL, host or byte.

use std::fmt;

/// Why a request was refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EgressError {
    /// Offline mode is on.
    Offline,
    /// "Stop all network activity" is in force; an admin must clear it.
    Stopped,
    /// The host is not on the purpose's allowlist, or the URL breaks a rule.
    HostNotAllowed,
    /// The host resolved to a private, loopback or link-local address, or did
    /// not resolve.
    AddressRefused,
    /// The approval is missing, reused, of the wrong kind or for another payload.
    Approval,
    /// A header or the body breaks a rule.
    RequestRefused(&'static str),
    /// Over the purpose's request rate.
    RateLimited,
    /// Over the global bytes-per-hour ceiling.
    Ceiling,
    /// A redirect to a host the purpose may not reach, or too many redirects.
    Redirect,
    /// The response is larger than the purpose allows.
    TooLarge,
    /// The total or read timeout passed.
    Timeout,
    /// Cancelled by the kill switch, shutdown or the caller.
    Cancelled,
    /// Connection, TLS or protocol failure.
    Network(&'static str),
    /// The ledger could not be written; nothing that carries user content is
    /// sent, and the broker stops until an admin clears it.
    Ledger,
    /// The broker could not be configured (TLS, proxy).
    Config(&'static str),
    /// The caller is not allowed to do this (turning Offline mode off or
    /// clearing the kill switch without admin).
    NotAdmin,
    /// The monthly cloud budget would be passed, is zero, or the price is
    /// unknown.
    Budget,
    /// The user cancelled the preview, it expired, or it is unknown.
    Preview,
}

impl EgressError {
    /// Stable code for logs and the API.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Offline => "AS-EGRESS-001",
            Self::Stopped => "AS-EGRESS-002",
            Self::HostNotAllowed => "AS-EGRESS-003",
            Self::AddressRefused => "AS-EGRESS-004",
            Self::Approval => "AS-EGRESS-005",
            Self::RequestRefused(_) => "AS-EGRESS-006",
            Self::RateLimited => "AS-EGRESS-007",
            Self::Ceiling => "AS-EGRESS-008",
            Self::Redirect => "AS-EGRESS-009",
            Self::TooLarge => "AS-EGRESS-010",
            Self::Timeout => "AS-EGRESS-011",
            Self::Cancelled => "AS-EGRESS-012",
            Self::Network(_) => "AS-EGRESS-013",
            Self::Ledger => "AS-EGRESS-014",
            Self::Config(_) => "AS-EGRESS-015",
            Self::NotAdmin => "AS-EGRESS-016",
            Self::Budget => "AS-EGRESS-017",
            Self::Preview => "AS-EGRESS-018",
        }
    }

    /// User-safe sentence.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            Self::Offline => "Offline mode is on",
            Self::Stopped => "all network activity is stopped",
            Self::HostNotAllowed => "the host is not allowed for this purpose",
            Self::AddressRefused => "the host is on a private or local network, or did not resolve",
            Self::Approval => "the request was not approved",
            Self::RateLimited => "too many requests; try again in a minute",
            Self::Ceiling => "the hourly network limit was reached",
            Self::Redirect => "the server redirected to a host that is not allowed",
            Self::TooLarge => "the response is too large",
            Self::Timeout => "the server did not answer in time",
            Self::Cancelled => "the request was cancelled",
            Self::Ledger => "the egress ledger could not be written",
            Self::NotAdmin => "only an admin can do this",
            Self::Budget => "the monthly cloud budget does not allow this request",
            Self::Preview => "the request was not approved in the preview",
            Self::RequestRefused(message) | Self::Network(message) | Self::Config(message) => {
                message
            }
        }
    }
}

impl fmt::Display for EgressError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for EgressError {}
