//! Lens run accounting (`lens_runs`) and quarantine (`lenses.state`), for the
//! lens host (ADR 0050).
//!
//! A run is recorded and the failure streak counted in one transaction on the
//! writer task, so two runs can never both see four failures and neither
//! quarantine. Refused runs (rate limit, busy, governor, revoked permit) are
//! recorded but neither fail nor reset the streak: they are not the lens's
//! doing.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, DbError, StatementError};

/// Consecutive failed runs that quarantine a lens.
pub const LENS_QUARANTINE_AFTER: u32 = 5;

/// Longest `lens_runs.trigger` or `error_code` stored, in bytes.
pub const LENS_RUN_LABEL_MAX: usize = 64;

/// How one run ended (the table's CHECK).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LensRunOutcome {
    /// `handle` returned (`ok` or the lens's own `err`).
    Ok,
    /// A WebAssembly trap or host-detected misuse.
    Trap,
    /// The wall-clock limit.
    Timeout,
    /// The fuel limit.
    Fuel,
    /// The memory, table or instance limit.
    Memory,
    /// Never started or stopped by the host: not the lens's failure.
    Refused,
}

impl LensRunOutcome {
    /// The stored value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Trap => "trap",
            Self::Timeout => "timeout",
            Self::Fuel => "fuel",
            Self::Memory => "memory",
            Self::Refused => "refused",
        }
    }

    /// Counts toward quarantine.
    #[must_use]
    pub const fn is_failure(self) -> bool {
        matches!(self, Self::Trap | Self::Timeout | Self::Fuel | Self::Memory)
    }
}

/// One run to record. Metadata only: never event data, output or messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensRunWrite {
    /// `lenses.id`.
    pub lens_id: i64,
    /// Short trigger label (`meeting_ended`, `schedule_daily`, `manual`, ...).
    pub trigger: String,
    /// Unix milliseconds.
    pub started_at: i64,
    /// Wall time, milliseconds.
    pub duration_ms: u64,
    /// Fuel consumed.
    pub fuel_used: u64,
    /// Peak linear memory, bytes.
    pub mem_peak: u64,
    /// How it ended.
    pub outcome: LensRunOutcome,
    /// Short machine code (`rate_limited`, `unknown_import`, ...), never text
    /// from the lens.
    pub error_code: Option<String>,
}

/// What recording a run decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LensRunTally {
    /// The new `lens_runs.id`.
    pub run_id: i64,
    /// Failed runs since the last `ok` run.
    pub consecutive_failures: u32,
    /// This run moved the lens to `quarantined`.
    pub quarantined_now: bool,
}

/// One stored run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensRunRow {
    /// Row id.
    pub id: i64,
    /// The values written.
    pub run: LensRunWrite,
}

fn label_ok(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= LENS_RUN_LABEL_MAX
        && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The `lenses` row for an installed lens, state `enabled`. P2-16's
/// installer adds the manifest, publisher, grants and wrapped key; the lens
/// host only needs the row to exist so runs and quarantine can refer to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensRegistration {
    /// Reverse-DNS package id, unique.
    pub package_id: String,
    /// The package version.
    pub version: String,
    /// SHA-256 of `component.wasm`, 32 bytes.
    pub wasm_sha256: [u8; 32],
    /// Unix milliseconds.
    pub installed_at: i64,
}

pub(crate) fn register_lens(
    conn: &Connection,
    lens: &LensRegistration,
) -> Result<i64, StatementError> {
    let valid = |text: &str| {
        !text.is_empty()
            && text.len() <= 128
            && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
    };
    if !valid(&lens.package_id) || !valid(&lens.version) {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let sha = crate::migrate::hex_encode(&lens.wasm_sha256);
    conn.query_row(
        "INSERT INTO lenses (package_id, version, manifest, wasm_sha256, state, installed_at)
         VALUES (?1, ?2, '{}', ?3, 'enabled', ?4)
         RETURNING id",
        params![lens.package_id, lens.version, sha, lens.installed_at],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(crate) fn record_lens_run(
    conn: &Connection,
    run: &LensRunWrite,
) -> Result<LensRunTally, StatementError> {
    if !label_ok(&run.trigger) || run.error_code.as_deref().is_some_and(|code| !label_ok(code)) {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let run_id: i64 = tx
        .query_row(
            "INSERT INTO lens_runs
                (lens_id, trigger, started_at, duration_ms, fuel_used, mem_peak, outcome, error_code)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             RETURNING id",
            params![
                run.lens_id,
                run.trigger,
                run.started_at,
                to_i64(run.duration_ms),
                to_i64(run.fuel_used),
                to_i64(run.mem_peak),
                run.outcome.as_str(),
                run.error_code,
            ],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let failures: i64 = tx
        .query_row(
            "SELECT count(*) FROM lens_runs
              WHERE lens_id = ?1
                AND outcome IN ('trap', 'timeout', 'fuel', 'memory')
                AND id > COALESCE(
                    (SELECT max(id) FROM lens_runs WHERE lens_id = ?1 AND outcome = 'ok'), 0)",
            params![run.lens_id],
            |row| row.get(0),
        )
        .map_err(|err| statement_error(&err))?;
    let consecutive_failures = u32::try_from(failures).unwrap_or(u32::MAX);
    let quarantined_now =
        if run.outcome.is_failure() && consecutive_failures >= LENS_QUARANTINE_AFTER {
            tx.execute(
                "UPDATE lenses SET state = 'quarantined' WHERE id = ?1 AND state <> 'quarantined'",
                params![run.lens_id],
            )
            .map_err(|err| statement_error(&err))?
                > 0
        } else {
            false
        };
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(LensRunTally { run_id, consecutive_failures, quarantined_now })
}

pub(crate) fn lens_state(
    conn: &Connection,
    lens_id: i64,
) -> Result<Option<String>, StatementError> {
    conn.query_row("SELECT state FROM lenses WHERE id = ?1", params![lens_id], |row| row.get(0))
        .optional()
        .map_err(|err| statement_error(&err))
}

fn outcome_from(value: &str) -> Option<LensRunOutcome> {
    Some(match value {
        "ok" => LensRunOutcome::Ok,
        "trap" => LensRunOutcome::Trap,
        "timeout" => LensRunOutcome::Timeout,
        "fuel" => LensRunOutcome::Fuel,
        "memory" => LensRunOutcome::Memory,
        "refused" => LensRunOutcome::Refused,
        _ => return None,
    })
}

pub(crate) fn list_lens_runs(
    conn: &Connection,
    lens_id: i64,
) -> Result<Vec<LensRunRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, lens_id, trigger, started_at, duration_ms, fuel_used, mem_peak, outcome,
                    error_code
               FROM lens_runs WHERE lens_id = ?1 ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![lens_id], |row| {
            let outcome: String = row.get(7)?;
            let as_u64 = |at: usize| -> rusqlite::Result<u64> {
                let value: i64 = row.get(at)?;
                Ok(u64::try_from(value).unwrap_or(0))
            };
            Ok(LensRunRow {
                id: row.get(0)?,
                run: LensRunWrite {
                    lens_id: row.get(1)?,
                    trigger: row.get(2)?,
                    started_at: row.get(3)?,
                    duration_ms: as_u64(4)?,
                    fuel_used: as_u64(5)?,
                    mem_peak: as_u64(6)?,
                    outcome: outcome_from(&outcome).unwrap_or(LensRunOutcome::Trap),
                    error_code: row.get(8)?,
                },
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}
