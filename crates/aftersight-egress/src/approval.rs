//! [`ApprovalToken`]: proof that a request was approved, bound to its body.
//!
//! - `System` tokens are minted only by the model download and update shims,
//!   for bodies with no user content, and say whether the user started it.
//! - `Preview` and `Grant` tokens are minted only by the preview flow and by
//!   standing grants (`crate::EgressBroker::send_payload`), with the
//!   request's estimated cost, which the broker counts against the monthly
//!   budget.
//!
//! A token is not `Clone`: [`crate::EgressBroker::request`] consumes it. The
//! broker also remembers every serial it has seen, so a token can never
//! approve two requests, and refuses a token whose payload hash is not the
//! SHA-256 of the body it arrives with.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::body::OutboundBody;

/// How a request was approved. Stored as `egress_ledger.approval`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalKind {
    /// A model download or update check, with no user content.
    System,
    /// The user approved this exact payload in the preview.
    Preview,
    /// Covered by a standing grant (`egress_grants.id`).
    Grant {
        /// `egress_grants.id`.
        grant_id: i64,
    },
    /// Cloud speech-to-text for a meeting the user opted in from its banner
    /// (P2-14, ADR 0049). Audio has no preview: the per-meeting choice is
    /// the approval.
    Meeting {
        /// `meetings.id`.
        meeting_id: i64,
    },
}

impl ApprovalKind {
    /// `system`, `preview`, `grant:<id>` or `meeting:<id>`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::System => "system".to_owned(),
            Self::Preview => "preview".to_owned(),
            Self::Grant { grant_id } => {
                let mut label = String::from("grant:");
                label.push_str(&grant_id.to_string());
                label
            }
            Self::Meeting { meeting_id } => {
                let mut label = String::from("meeting:");
                label.push_str(&meeting_id.to_string());
                label
            }
        }
    }
}

/// Who started a model download or update check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Initiator {
    /// The user asked for it (an install button, "Check for updates", accepting
    /// audio consent, which installs the VAD model).
    User,
    /// Something the daemon decided on its own, such as a scheduled update
    /// check. Refused while Offline mode is on.
    Background,
}

/// Single-use approval for one request body.
pub struct ApprovalToken {
    kind: ApprovalKind,
    initiator: Initiator,
    payload_sha256: [u8; 32],
    serial: u64,
    cost_micro_usd: u64,
}

static SERIAL: AtomicU64 = AtomicU64::new(1);

impl ApprovalToken {
    fn mint(
        kind: ApprovalKind,
        initiator: Initiator,
        body: &OutboundBody,
        cost_micro_usd: u64,
    ) -> Self {
        Self {
            kind,
            initiator,
            payload_sha256: body.sha256(),
            serial: SERIAL.fetch_add(1, Ordering::Relaxed),
            cost_micro_usd,
        }
    }

    /// For the shims only.
    pub(crate) fn system(initiator: Initiator, body: &OutboundBody) -> Self {
        Self::mint(ApprovalKind::System, initiator, body, 0)
    }

    /// For the preview flow only.
    pub(crate) fn preview(body: &OutboundBody, cost_micro_usd: u64) -> Self {
        Self::mint(ApprovalKind::Preview, Initiator::User, body, cost_micro_usd)
    }

    /// For standing grants only.
    pub(crate) fn grant(grant_id: i64, body: &OutboundBody, cost_micro_usd: u64) -> Self {
        Self::mint(ApprovalKind::Grant { grant_id }, Initiator::User, body, cost_micro_usd)
    }

    /// For a meeting opted in to cloud speech-to-text only
    /// (`crate::EgressBroker::send_audio`).
    pub(crate) fn meeting(meeting_id: i64, body: &OutboundBody, cost_micro_usd: u64) -> Self {
        Self::mint(ApprovalKind::Meeting { meeting_id }, Initiator::User, body, cost_micro_usd)
    }

    /// Estimated cost the request counts against the budget.
    pub(crate) fn cost_micro_usd(&self) -> u64 {
        self.cost_micro_usd
    }

    /// How the request was approved.
    #[must_use]
    pub fn kind(&self) -> ApprovalKind {
        self.kind
    }

    pub(crate) fn initiator(&self) -> Initiator {
        self.initiator
    }

    pub(crate) fn payload_sha256(&self) -> &[u8; 32] {
        &self.payload_sha256
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// A copy with a chosen serial, to test the broker's reuse check.
    #[cfg(test)]
    pub(crate) fn forge_for_test(token: &Self, serial: u64) -> Self {
        Self {
            serial,
            ..Self::mint(token.kind, token.initiator, &OutboundBody::empty(), token.cost_micro_usd)
        }
        .with_hash(token.payload_sha256)
    }

    #[cfg(test)]
    fn with_hash(mut self, hash: [u8; 32]) -> Self {
        self.payload_sha256 = hash;
        self
    }
}

impl fmt::Debug for ApprovalToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ApprovalToken").field("kind", &self.kind).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_match_the_ledger_check_constraint() {
        assert_eq!(ApprovalKind::System.label(), "system");
        assert_eq!(ApprovalKind::Preview.label(), "preview");
        assert_eq!(ApprovalKind::Grant { grant_id: 7 }.label(), "grant:7");
        assert_eq!(ApprovalKind::Meeting { meeting_id: 12 }.label(), "meeting:12");
    }

    #[test]
    fn tokens_are_bound_to_the_body_and_unique() {
        let body = OutboundBody::empty();
        let first = ApprovalToken::preview(&body, 0);
        let second = ApprovalToken::preview(&body, 0);
        assert_eq!(first.payload_sha256(), &body.sha256());
        assert_ne!(first.serial(), second.serial());
    }
}
