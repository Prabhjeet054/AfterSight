//! Shared server state. The token key stays in memory.

use std::sync::Arc;

use aftersight_core::{Clock, HealthReport};
use aftersight_crypto::DerivedKey;
use aftersight_db::{DbReader, DbWriter};
use governor::clock::DefaultClock;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::RateLimiter;
use tokio::sync::watch;

use crate::token::TokenKey;

/// Per-token rate limiter. The key is the token id, or `0` when there is no token.
pub type Limiter = RateLimiter<i64, DefaultKeyedStateStore<i64>, DefaultClock>;

/// Dependencies the daemon passes in. The audit key stays on the database writer.
pub struct ApiDeps {
    /// Read-only pool.
    pub reader: DbReader,
    /// Single writer.
    pub writer: DbWriter,
    /// `KeyClass::TokenHmac`.
    pub token_hmac_key: DerivedKey,
    /// Clock for token timestamps and audit rows.
    pub clock: Arc<dyn Clock>,
    /// Latest supervisor report. `GET /v1/health` returns a clone.
    pub health: watch::Receiver<HealthReport>,
}

/// Cloned into the router.
#[derive(Clone)]
pub struct AppState {
    /// Read-only pool.
    pub reader: DbReader,
    /// Single writer.
    pub writer: DbWriter,
    /// Token HMAC key.
    pub token_key: TokenKey,
    /// Clock.
    pub clock: Arc<dyn Clock>,
    /// Health snapshots.
    pub health: watch::Receiver<HealthReport>,
    /// Rate limiter.
    pub limiter: Arc<Limiter>,
}

impl AppState {
    /// Builds the shared state.
    #[must_use]
    pub fn new(deps: ApiDeps, limiter: Arc<Limiter>) -> Self {
        Self {
            reader: deps.reader,
            writer: deps.writer,
            token_key: Arc::new(deps.token_hmac_key),
            clock: deps.clock,
            health: deps.health,
            limiter,
        }
    }
}
