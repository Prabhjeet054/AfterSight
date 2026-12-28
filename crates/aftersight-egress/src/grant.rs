//! Standing grants (`cloud.approval = "grant"`, ADR 0047).
//!
//! A grant lets requests skip the preview. It is created only in the desktop
//! app, by the user, and is bounded by purpose, provider, data classes, a
//! request count, a byte count and an expiry of at most 30 days. Each use
//! is taken atomically in the store (decrementing what is left) and the
//! request is ledgered with `approval = grant:<id>`. A revoked or expired
//! grant is never taken: the store checks at the moment of use, so a
//! revocation applies to the next request.
//!
//! A grant covers a request only when every data class in the request is in
//! the grant, so audio transcripts are covered only by a grant that names
//! them. When no grant covers a request, the broker falls back to the
//! preview.

use std::sync::{Mutex, PoisonError};

use crate::ledger::LedgerError;
use crate::resolve::BoxFuture;

/// Longest a grant may last: 30 days, in milliseconds.
pub const MAX_GRANT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// One request asking to be covered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantUse {
    /// [`crate::Purpose::label`]: `cloud_llm`, `cloud_stt` or `lens:<id>`.
    pub purpose: String,
    /// `cloud_providers.id` for cloud purposes; `None` for a lens.
    pub provider_id: Option<i64>,
    /// [`crate::DataClasses::bits`] of the payload.
    pub data_classes: u32,
    /// Payload length.
    pub bytes: u64,
    /// Unix milliseconds.
    pub now_ms: i64,
}

/// Where grants are kept. The daemon's implementation is `egress_grants`.
pub trait GrantStore: Send + Sync {
    /// Takes one use of an active grant that covers `request`, and returns its
    /// id. `Ok(None)` when none does.
    fn take(&self, request: GrantUse) -> BoxFuture<'_, Result<Option<i64>, LedgerError>>;
}

/// One grant, in [`MemoryGrants`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryGrant {
    /// Id.
    pub id: i64,
    /// Purpose label.
    pub purpose: String,
    /// Provider id, for cloud purposes.
    pub provider_id: Option<i64>,
    /// Data classes covered.
    pub data_classes: u32,
    /// Requests allowed.
    pub max_requests: u32,
    /// Bytes allowed.
    pub max_bytes: u64,
    /// Requests used.
    pub used_requests: u32,
    /// Bytes used.
    pub used_bytes: u64,
    /// Unix milliseconds when it stops.
    pub expires_at: i64,
    /// Unix milliseconds when it was revoked.
    pub revoked_at: Option<i64>,
}

impl MemoryGrant {
    /// True when the grant covers `request` now and has room for it.
    #[must_use]
    pub fn covers(&self, request: &GrantUse) -> bool {
        self.revoked_at.is_none()
            && request.now_ms < self.expires_at
            && self.purpose == request.purpose
            && self.provider_id == request.provider_id
            && request.data_classes & !self.data_classes == 0
            && self.used_requests < self.max_requests
            && self.used_bytes.saturating_add(request.bytes) <= self.max_bytes
    }
}

/// Grants kept in memory, for tests.
#[derive(Default)]
pub struct MemoryGrants {
    grants: Mutex<Vec<MemoryGrant>>,
}

impl MemoryGrants {
    /// Adds a grant.
    pub fn add(&self, grant: MemoryGrant) {
        self.grants.lock().unwrap_or_else(PoisonError::into_inner).push(grant);
    }

    /// Revokes a grant.
    pub fn revoke(&self, id: i64, now_ms: i64) {
        for grant in self.grants.lock().unwrap_or_else(PoisonError::into_inner).iter_mut() {
            if grant.id == id {
                grant.revoked_at.get_or_insert(now_ms);
            }
        }
    }

    /// Every grant, as it stands.
    #[must_use]
    pub fn all(&self) -> Vec<MemoryGrant> {
        self.grants.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl GrantStore for MemoryGrants {
    fn take(&self, request: GrantUse) -> BoxFuture<'_, Result<Option<i64>, LedgerError>> {
        Box::pin(async move {
            let mut grants = self.grants.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(grant) = grants
                .iter_mut()
                .filter(|grant| grant.covers(&request))
                .min_by_key(|grant| grant.expires_at)
            else {
                return Ok(None);
            };
            grant.used_requests += 1;
            grant.used_bytes += request.bytes;
            Ok(Some(grant.id))
        })
    }
}
