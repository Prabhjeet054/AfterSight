//! The monthly cloud budget (`cloud.monthly_budget_usd`, ADR 0047).
//!
//! Every cloud request carries an estimated cost, from the provider's price
//! table, in its approval token. The broker adds it to this month's spend
//! before sending and refuses the request when the total would pass the
//! budget. A budget of 0, the default, refuses every cloud request. Lens
//! requests are not billed and are not counted.
//!
//! The estimate is an upper bound (input bytes / 4 tokens, plus the request's
//! output limit). The spend store keeps one row per calendar month (UTC).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use crate::ledger::LedgerError;
use crate::resolve::BoxFuture;

/// Micro-dollars in one dollar.
pub const MICRO_USD_PER_USD: u64 = 1_000_000;

/// Where spend is kept. The daemon's implementation is the `cloud_spend`
/// table; [`MemorySpend`] is for tests and a broker with no store.
pub trait SpendStore: Send + Sync {
    /// Adds `micro_usd` to `month` (`yyyymm`) unless the month's total would
    /// pass `limit_micro_usd`. `Ok(true)` when it was added.
    fn reserve(
        &self,
        month: u32,
        micro_usd: u64,
        limit_micro_usd: u64,
    ) -> BoxFuture<'_, Result<bool, LedgerError>>;

    /// This month's total so far.
    fn spent(&self, month: u32) -> BoxFuture<'_, Result<u64, LedgerError>>;
}

/// Spend kept in memory.
#[derive(Default)]
pub struct MemorySpend {
    months: Mutex<HashMap<u32, u64>>,
}

impl SpendStore for MemorySpend {
    fn reserve(
        &self,
        month: u32,
        micro_usd: u64,
        limit_micro_usd: u64,
    ) -> BoxFuture<'_, Result<bool, LedgerError>> {
        Box::pin(async move {
            let mut months = self.months.lock().unwrap_or_else(PoisonError::into_inner);
            let total = months.entry(month).or_insert(0);
            match total.checked_add(micro_usd) {
                Some(next) if next <= limit_micro_usd => {
                    *total = next;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }

    fn spent(&self, month: u32) -> BoxFuture<'_, Result<u64, LedgerError>> {
        Box::pin(async move {
            Ok(self
                .months
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&month)
                .copied()
                .unwrap_or(0))
        })
    }
}

/// `yyyymm` (UTC) of Unix milliseconds.
#[must_use]
pub fn month_of(unix_ms: i64) -> u32 {
    let days = unix_ms.div_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    u32::try_from(year * 100 + month).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{month_of, MemorySpend, SpendStore};

    #[test]
    fn months_are_utc_calendar_months() {
        assert_eq!(month_of(0), 197_001);
        assert_eq!(month_of(951_782_400_000), 200_002, "2000-02-29");
        assert_eq!(month_of(1_798_761_599_999), 202_612, "2026-12-31T23:59:59.999Z");
        assert_eq!(month_of(1_798_761_600_000), 202_701);
    }

    #[tokio::test]
    async fn reserve_stops_at_the_limit() {
        let spend = MemorySpend::default();
        assert!(spend.reserve(202_612, 600, 1_000).await.unwrap());
        assert!(!spend.reserve(202_612, 401, 1_000).await.unwrap());
        assert!(spend.reserve(202_612, 400, 1_000).await.unwrap());
        assert!(!spend.reserve(202_612, 1, 1_000).await.unwrap());
        assert!(spend.reserve(202_701, 1, 1_000).await.unwrap(), "a new month starts at zero");
        assert_eq!(spend.spent(202_612).await.unwrap(), 1_000);
        assert!(!spend.reserve(202_612, u64::MAX, u64::MAX).await.unwrap());
    }
}
