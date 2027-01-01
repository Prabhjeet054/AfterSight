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

/// Longest `lens_runs.cap_calls` JSON stored, in bytes (the table's CHECK).
pub const LENS_CAP_CALLS_MAX: usize = 4096;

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
    /// The run's host calls as counts: a JSON object from call name to
    /// `{"ok":n,"denied":n,"error":n}` (P2-17). `{}` when it made none.
    pub cap_calls: String,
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

/// A JSON object of call name to `{"ok","denied","error"}` counts. Only
/// the characters such an object needs are accepted (the column's CHECK
/// adds `json_valid`), so no lens text can ride along.
fn cap_calls_ok(json: &str) -> bool {
    json.len() <= LENS_CAP_CALLS_MAX
        && json.starts_with('{')
        && json.ends_with('}')
        && json
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"{}\":,._-".contains(&b))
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
    if !label_ok(&run.trigger)
        || run.error_code.as_deref().is_some_and(|code| !label_ok(code))
        || !cap_calls_ok(&run.cap_calls)
    {
        return Err(StatementError::Db(DbError::Constraint));
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let run_id: i64 = tx
        .query_row(
            "INSERT INTO lens_runs
                (lens_id, trigger, started_at, duration_ms, fuel_used, mem_peak, outcome, error_code,
                 cap_calls)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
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
                run.cap_calls,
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
                "UPDATE lenses SET state = 'quarantined', state_reason = 'failures'
                  WHERE id = ?1 AND state <> 'quarantined'",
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
                    error_code, cap_calls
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
                    cap_calls: row.get(9)?,
                },
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|err| statement_error(&err))
}

// ------------------------------------------------ packages and trust (P2-16)

/// A `lenses` row written by the installer before the lens key exists. It
/// starts `disabled` with reason `installing`; [`LensActivation`] finishes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensInstallWrite {
    /// The manifest's reverse-DNS id, unique.
    pub package_id: String,
    /// Semver version.
    pub version: String,
    /// `trusted_publishers.key_id`, or `None` for an unsigned package.
    pub publisher_key_id: Option<String>,
    /// The parsed manifest as JSON (what the consent screen showed).
    pub manifest_json: String,
    /// SHA-256 of `component.wasm`.
    pub wasm_sha256: [u8; 32],
    /// The capabilities the user granted, as a JSON array of strings.
    pub granted_caps_json: String,
    /// Unix milliseconds.
    pub installed_at: i64,
}

/// A new version of an installed lens, written only after any re-consent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensUpdateWrite {
    /// `lenses.id`.
    pub lens_id: i64,
    /// The version being replaced; the update applies only if it is current.
    pub from_version: String,
    /// The new version.
    pub version: String,
    /// The new manifest as JSON.
    pub manifest_json: String,
    /// SHA-256 of the new `component.wasm`.
    pub wasm_sha256: [u8; 32],
    /// Granted capabilities after the update, JSON array.
    pub granted_caps_json: String,
    /// Unix milliseconds, for the audit row.
    pub at: i64,
}

/// An installed lens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensRow {
    /// `lenses.id`.
    pub id: i64,
    /// Reverse-DNS package id.
    pub package_id: String,
    /// Publisher key id, `None` when unsigned.
    pub publisher_key_id: Option<String>,
    /// Semver version.
    pub version: String,
    /// Manifest JSON.
    pub manifest_json: String,
    /// Hex SHA-256 of `component.wasm`.
    pub wasm_sha256: String,
    /// Granted capabilities, JSON array.
    pub granted_caps_json: String,
    /// `enabled`, `disabled` or `quarantined`.
    pub state: String,
    /// Why it is not enabled (`installing`, `failures`, `revoked:<code>`, `user`).
    pub state_reason: Option<String>,
    /// Unix milliseconds.
    pub installed_at: i64,
    /// The wrapped lens key; `None` once crypto-shredded or before activation.
    pub wrapped_key: Option<Vec<u8>>,
}

/// A trusted publisher key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedPublisherRow {
    /// Hex key id (fingerprint).
    pub key_id: String,
    /// Ed25519 public key.
    pub public_key: [u8; 32],
    /// Name the user gave it (or the built-in name).
    pub display_name: String,
    /// Unix milliseconds.
    pub added_at: i64,
    /// `builtin` or `user`.
    pub added_by: String,
    /// HTTPS URL of its signed revocation list.
    pub revocation_url: Option<String>,
    /// Highest revocation-list sequence accepted.
    pub revocation_seq: u64,
}

/// What uninstalling removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LensUninstallTally {
    /// `lens_storage` rows deleted.
    pub storage_rows: u64,
    /// Suggestions from the lens deleted (0 when kept).
    pub suggestions_deleted: u64,
    /// Suggestions from the lens kept.
    pub suggestions_kept: u64,
}

/// Longest publisher display name, characters.
pub const PUBLISHER_NAME_MAX: usize = 64;

fn state_reason_ok(reason: &str) -> bool {
    !reason.is_empty()
        && reason.len() <= 64
        && reason
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:".contains(&b))
}

fn package_label_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

fn key_id_ok(key_id: &str) -> bool {
    key_id.len() == 32 && key_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn json_array_ok(json: &str) -> bool {
    json.len() <= 64 * 1024 && json.starts_with('[') && json.ends_with(']')
}

fn constraint() -> StatementError {
    StatementError::Db(DbError::Constraint)
}

fn lens_target(lens_id: i64) -> String {
    let mut target = String::from("lens:");
    target.push_str(&lens_id.to_string());
    target
}

pub(crate) fn insert_installing_lens(
    conn: &Connection,
    lens: &LensInstallWrite,
) -> Result<i64, StatementError> {
    if !package_label_ok(&lens.package_id)
        || !package_label_ok(&lens.version)
        || lens.publisher_key_id.as_deref().is_some_and(|id| !key_id_ok(id))
        || !json_array_ok(&lens.granted_caps_json)
        || lens.manifest_json.len() > 64 * 1024
    {
        return Err(constraint());
    }
    let sha = crate::migrate::hex_encode(&lens.wasm_sha256);
    conn.query_row(
        "INSERT INTO lenses (package_id, publisher_key_id, version, manifest, wasm_sha256,
                             granted_caps, state, state_reason, installed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'disabled', 'installing', ?7)
         RETURNING id",
        params![
            lens.package_id,
            lens.publisher_key_id,
            lens.version,
            lens.manifest_json,
            sha,
            lens.granted_caps_json,
            lens.installed_at
        ],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

/// Finishes an install: stores the wrapped key, enables the lens and appends
/// the `lens_install` audit row, in one transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensActivation {
    /// `lenses.id`, still `installing`.
    pub lens_id: i64,
    /// The lens key wrapped under the lens root (73 bytes).
    pub wrapped_key: Vec<u8>,
    /// Unix milliseconds.
    pub at: i64,
}

pub(crate) fn activate_lens(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    activation: &LensActivation,
) -> Result<(), StatementError> {
    if activation.wrapped_key.len() != 73 {
        return Err(constraint());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let changed = tx
        .execute(
            "UPDATE lenses SET wrapped_key = ?2, state = 'enabled', state_reason = NULL
              WHERE id = ?1 AND state_reason = 'installing' AND wrapped_key IS NULL",
            params![activation.lens_id, activation.wrapped_key],
        )
        .map_err(|err| statement_error(&err))?;
    if changed != 1 {
        return Err(constraint());
    }
    let target = lens_target(activation.lens_id);
    crate::audit::append_chained(
        &tx,
        audit_key,
        activation.at,
        None,
        "lens_install",
        Some(&target),
        "ok",
    )?;
    tx.commit().map_err(|err| statement_error(&err))
}

pub(crate) fn update_lens(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    update: &LensUpdateWrite,
) -> Result<(), StatementError> {
    if !package_label_ok(&update.version)
        || !json_array_ok(&update.granted_caps_json)
        || update.manifest_json.len() > 64 * 1024
    {
        return Err(constraint());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let sha = crate::migrate::hex_encode(&update.wasm_sha256);
    let changed = tx
        .execute(
            "UPDATE lenses SET version = ?3, manifest = ?4, wasm_sha256 = ?5, granted_caps = ?6
              WHERE id = ?1 AND version = ?2 AND wrapped_key IS NOT NULL",
            params![
                update.lens_id,
                update.from_version,
                update.version,
                update.manifest_json,
                sha,
                update.granted_caps_json
            ],
        )
        .map_err(|err| statement_error(&err))?;
    if changed != 1 {
        return Err(constraint());
    }
    let target = lens_target(update.lens_id);
    crate::audit::append_chained(
        &tx,
        audit_key,
        update.at,
        None,
        "lens_update",
        Some(&target),
        "ok",
    )?;
    tx.commit().map_err(|err| statement_error(&err))
}

/// A state change with its reason and audit row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensStateWrite {
    /// `lenses.id`.
    pub lens_id: i64,
    /// `enabled`, `disabled` or `quarantined`.
    pub state: String,
    /// Short code, required unless `enabled`.
    pub reason: Option<String>,
    /// Unix milliseconds.
    pub at: i64,
}

pub(crate) fn set_lens_state(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    change: &LensStateWrite,
) -> Result<bool, StatementError> {
    let enabled = change.state == "enabled";
    if !matches!(change.state.as_str(), "enabled" | "disabled" | "quarantined")
        || enabled != change.reason.is_none()
        || change.reason.as_deref().is_some_and(|reason| !state_reason_ok(reason))
    {
        return Err(constraint());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    // A quarantine is never lifted by a plain enable or disable: only a new
    // quarantine reason replaces it.
    let changed = tx
        .execute(
            "UPDATE lenses SET state = ?2, state_reason = ?3
              WHERE id = ?1 AND wrapped_key IS NOT NULL
                AND (state <> 'quarantined' OR ?2 = 'quarantined')
                AND (state <> ?2 OR state_reason IS NOT ?3)",
            params![change.lens_id, change.state, change.reason],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        let action = match change.state.as_str() {
            "enabled" => "lens_enable",
            "disabled" => "lens_disable",
            _ => "lens_quarantine",
        };
        let target = lens_target(change.lens_id);
        let result = change.reason.as_deref().unwrap_or("ok");
        crate::audit::append_chained(
            &tx,
            audit_key,
            change.at,
            None,
            action,
            Some(&target),
            result,
        )?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(changed == 1)
}

pub(crate) fn uninstall_lens(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    lens_id: i64,
    keep_suggestions: bool,
    at: i64,
) -> Result<Option<LensUninstallTally>, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let exists: Option<i64> = tx
        .query_row("SELECT id FROM lenses WHERE id = ?1", params![lens_id], |row| row.get(0))
        .optional()
        .map_err(|err| statement_error(&err))?;
    if exists.is_none() {
        return Ok(None);
    }
    let target = lens_target(lens_id);
    let storage_rows = tx
        .execute("DELETE FROM lens_storage WHERE lens_id = ?1", params![lens_id])
        .map_err(|err| statement_error(&err))?;
    // Crypto-shred first, so the key is gone even from the row's last image.
    tx.execute("UPDATE lenses SET wrapped_key = NULL WHERE id = ?1", params![lens_id])
        .map_err(|err| statement_error(&err))?;
    let (suggestions_deleted, suggestions_kept) = if keep_suggestions {
        let kept: i64 = tx
            .query_row(
                "SELECT count(*) FROM suggestions WHERE source = ?1",
                params![target],
                |row| row.get(0),
            )
            .map_err(|err| statement_error(&err))?;
        (0, u64::try_from(kept).unwrap_or(0))
    } else {
        let deleted = tx
            .execute("DELETE FROM suggestions WHERE source = ?1", params![target])
            .map_err(|err| statement_error(&err))?;
        (u64::try_from(deleted).unwrap_or(0), 0)
    };
    tx.execute("DELETE FROM lenses WHERE id = ?1", params![lens_id])
        .map_err(|err| statement_error(&err))?;
    let result = if keep_suggestions { "ok_kept_suggestions" } else { "ok" };
    crate::audit::append_chained(
        &tx,
        audit_key,
        at,
        None,
        "lens_uninstall",
        Some(&target),
        result,
    )?;
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(Some(LensUninstallTally {
        storage_rows: u64::try_from(storage_rows).unwrap_or(0),
        suggestions_deleted,
        suggestions_kept,
    }))
}

fn lens_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LensRow> {
    Ok(LensRow {
        id: row.get(0)?,
        package_id: row.get(1)?,
        publisher_key_id: row.get(2)?,
        version: row.get(3)?,
        manifest_json: row.get(4)?,
        wasm_sha256: row.get(5)?,
        granted_caps_json: row.get(6)?,
        state: row.get(7)?,
        state_reason: row.get(8)?,
        installed_at: row.get(9)?,
        wrapped_key: row.get(10)?,
    })
}

pub(crate) fn get_lens(conn: &Connection, lens_id: i64) -> Result<Option<LensRow>, StatementError> {
    conn.query_row(
        "SELECT id, package_id, publisher_key_id, version, manifest, wasm_sha256,
                granted_caps, state, state_reason, installed_at, wrapped_key
           FROM lenses WHERE id = ?1",
        params![lens_id],
        lens_row,
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn lens_by_package(
    conn: &Connection,
    package_id: &str,
) -> Result<Option<LensRow>, StatementError> {
    conn.query_row(
        "SELECT id, package_id, publisher_key_id, version, manifest, wasm_sha256,
                granted_caps, state, state_reason, installed_at, wrapped_key
           FROM lenses WHERE package_id = ?1",
        params![package_id],
        lens_row,
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn list_lenses(conn: &Connection) -> Result<Vec<LensRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, package_id, publisher_key_id, version, manifest, wasm_sha256,
                    granted_caps, state, state_reason, installed_at, wrapped_key
               FROM lenses ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], lens_row)
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// A publisher key to trust.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedPublisherWrite {
    /// Hex key id: the first 16 bytes of the key's SHA-256, 32 characters.
    pub key_id: String,
    /// Ed25519 public key.
    pub public_key: [u8; 32],
    /// Name to show.
    pub display_name: String,
    /// `builtin` or `user`.
    pub added_by: String,
    /// HTTPS URL of its revocation list.
    pub revocation_url: Option<String>,
    /// Unix milliseconds.
    pub added_at: i64,
}

fn display_name_ok(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed == name
        && name.chars().count() <= PUBLISHER_NAME_MAX
        && !name.chars().any(char::is_control)
}

pub(crate) fn trust_publisher(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    publisher: &TrustedPublisherWrite,
) -> Result<bool, StatementError> {
    if !key_id_ok(&publisher.key_id)
        || !matches!(publisher.added_by.as_str(), "builtin" | "user")
        || !display_name_ok(&publisher.display_name)
        || publisher.revocation_url.as_deref().is_some_and(|url| {
            !url.starts_with("https://") || url.len() > 512 || url.chars().any(char::is_whitespace)
        })
    {
        return Err(constraint());
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let changed = tx
        .execute(
            "INSERT INTO trusted_publishers
                 (key_id, public_key, display_name, added_at, added_by, revocation_url)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (key_id) DO NOTHING",
            params![
                publisher.key_id,
                publisher.public_key.as_slice(),
                publisher.display_name,
                publisher.added_at,
                publisher.added_by,
                publisher.revocation_url
            ],
        )
        .map_err(|err| statement_error(&err))?;
    if changed == 1 {
        let mut target = String::from("publisher:");
        target.push_str(&publisher.key_id);
        crate::audit::append_chained(
            &tx,
            audit_key,
            publisher.added_at,
            None,
            "publisher_trust",
            Some(&target),
            "ok",
        )?;
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(changed == 1)
}

/// Why a publisher could not be removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublisherRemoval {
    /// Removed.
    Removed,
    /// Not trusted in the first place.
    Unknown,
    /// The compiled-in key cannot be removed.
    Builtin,
    /// Lenses from this publisher are installed; uninstall them first.
    InUse,
}

pub(crate) fn untrust_publisher(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    key_id: &str,
    at: i64,
) -> Result<PublisherRemoval, StatementError> {
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let added_by: Option<String> = tx
        .query_row(
            "SELECT added_by FROM trusted_publishers WHERE key_id = ?1",
            params![key_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let outcome = match added_by.as_deref() {
        None => PublisherRemoval::Unknown,
        Some("builtin") => PublisherRemoval::Builtin,
        Some(_) => {
            let used: i64 = tx
                .query_row(
                    "SELECT count(*) FROM lenses WHERE publisher_key_id = ?1",
                    params![key_id],
                    |row| row.get(0),
                )
                .map_err(|err| statement_error(&err))?;
            if used > 0 {
                PublisherRemoval::InUse
            } else {
                tx.execute("DELETE FROM trusted_publishers WHERE key_id = ?1", params![key_id])
                    .map_err(|err| statement_error(&err))?;
                let mut target = String::from("publisher:");
                target.push_str(key_id);
                crate::audit::append_chained(
                    &tx,
                    audit_key,
                    at,
                    None,
                    "publisher_untrust",
                    Some(&target),
                    "ok",
                )?;
                PublisherRemoval::Removed
            }
        }
    };
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(outcome)
}

pub(crate) fn list_trusted_publishers(
    conn: &Connection,
) -> Result<Vec<TrustedPublisherRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT key_id, public_key, display_name, added_at, added_by, revocation_url,
                    revocation_seq
               FROM trusted_publishers ORDER BY added_at, key_id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            let key: Vec<u8> = row.get(1)?;
            let mut public_key = [0u8; 32];
            if key.len() == 32 {
                public_key.copy_from_slice(&key);
            }
            let seq: i64 = row.get(6)?;
            Ok(TrustedPublisherRow {
                key_id: row.get(0)?,
                public_key,
                display_name: row.get(2)?,
                added_at: row.get(3)?,
                added_by: row.get(4)?,
                revocation_url: row.get(5)?,
                revocation_seq: u64::try_from(seq).unwrap_or(0),
            })
        })
        .map_err(|err| statement_error(&err))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| statement_error(&err));
    rows
}

/// A verified revocation list's effect, applied in one transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationWrite {
    /// The publisher whose list this is.
    pub key_id: String,
    /// The list's sequence number; must be above the stored one.
    pub sequence: u64,
    /// `(lenses.id, reason code)` to quarantine.
    pub quarantine: Vec<(i64, String)>,
    /// Unix milliseconds.
    pub at: i64,
}

/// What applying a revocation list did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevocationOutcome {
    /// Applied; these lens ids were newly quarantined.
    Applied(Vec<i64>),
    /// The sequence was not above the last one accepted: nothing applied.
    Stale,
    /// The publisher is not trusted.
    UnknownPublisher,
}

pub(crate) fn apply_revocation(
    conn: &Connection,
    audit_key: &aftersight_crypto::DerivedKey,
    revocation: &RevocationWrite,
) -> Result<RevocationOutcome, StatementError> {
    let sequence = i64::try_from(revocation.sequence).map_err(|_| constraint())?;
    for (_, reason) in &revocation.quarantine {
        if !state_reason_ok(reason) {
            return Err(constraint());
        }
    }
    let tx = conn.unchecked_transaction().map_err(|err| statement_error(&err))?;
    let stored: Option<i64> = tx
        .query_row(
            "SELECT revocation_seq FROM trusted_publishers WHERE key_id = ?1",
            params![revocation.key_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| statement_error(&err))?;
    let Some(stored) = stored else {
        return Ok(RevocationOutcome::UnknownPublisher);
    };
    if sequence <= stored {
        return Ok(RevocationOutcome::Stale);
    }
    tx.execute(
        "UPDATE trusted_publishers SET revocation_seq = ?2 WHERE key_id = ?1",
        params![revocation.key_id, sequence],
    )
    .map_err(|err| statement_error(&err))?;
    let mut quarantined = Vec::new();
    for (lens_id, reason) in &revocation.quarantine {
        let changed = tx
            .execute(
                "UPDATE lenses SET state = 'quarantined', state_reason = ?3
                  WHERE id = ?1 AND publisher_key_id = ?2
                    AND (state <> 'quarantined' OR state_reason IS NOT ?3)",
                params![lens_id, revocation.key_id, reason],
            )
            .map_err(|err| statement_error(&err))?;
        if changed == 1 {
            let target = lens_target(*lens_id);
            crate::audit::append_chained(
                &tx,
                audit_key,
                revocation.at,
                None,
                "lens_quarantine",
                Some(&target),
                reason,
            )?;
            quarantined.push(*lens_id);
        }
    }
    tx.commit().map_err(|err| statement_error(&err))?;
    Ok(RevocationOutcome::Applied(quarantined))
}
