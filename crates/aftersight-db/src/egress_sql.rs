//! `egress_ledger`: one row per network request, HMAC-chained under the audit
//! key like `audit_log`, in its own chain. Rows are metadata only: the
//! payload is never stored, only its SHA-256 (ADR 0046).

use aftersight_crypto::DerivedKey;
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{statement_error, DbError, StatementError};

/// Link used when the ledger is empty. The first row stores this as `prev_hmac`.
pub const EGRESS_GENESIS: [u8; 32] = [0_u8; 32];

/// Longest `host` accepted (a DNS name).
const MAX_HOST: usize = 253;
/// Longest `outcome` label accepted.
const MAX_OUTCOME: usize = 32;

/// One ledger row to append. Built by the daemon from an
/// `aftersight_egress::LedgerRecord`.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressLedgerWrite {
    /// Unix milliseconds.
    pub ts: i64,
    /// `model_download`, `update_check`, `cloud_llm`, `cloud_stt` or `lens:<id>`.
    pub purpose: String,
    /// Host of this hop, or `-`.
    pub host: String,
    /// Body bytes sent.
    pub bytes_out: u64,
    /// Body bytes received.
    pub bytes_in: u64,
    /// Data class bitmask (`aftersight_egress::DataClasses`).
    pub data_classes: u32,
    /// Redactions by the outbound pipeline.
    pub redaction_count: u32,
    /// Pseudonyms by the outbound pipeline.
    pub pseudonym_count: u32,
    /// Lowercase hex SHA-256 of the bytes sent, or `None`.
    pub payload_sha256: Option<String>,
    /// `preview`, `system`, `grant:<id>` or `meeting:<id>`, or `None`.
    pub approval: Option<String>,
    /// Outcome label.
    pub outcome: String,
    /// Sent to a provider the user marked as a private gateway (P2-13).
    pub private_gateway: bool,
    /// The cloud provider (`cloud_providers.id`), for cloud purposes (P2-14).
    pub provider_id: Option<i64>,
    /// Milliseconds of audio sent, for cloud speech-to-text (P2-14).
    pub audio_ms: Option<u64>,
}

/// One stored ledger row.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressLedgerRow {
    /// Row id.
    pub id: i64,
    /// The values written.
    pub row: EgressLedgerWrite,
    /// Previous link in the chain.
    pub prev_hmac: Option<Vec<u8>>,
    /// HMAC of this row.
    pub hmac: Vec<u8>,
}

impl std::fmt::Debug for EgressLedgerWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EgressLedgerWrite")
            .field("ts", &self.ts)
            .field("purpose", &self.purpose)
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for EgressLedgerRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EgressLedgerRow")
            .field("id", &self.id)
            .field("row", &self.row)
            .finish_non_exhaustive()
    }
}

/// `verify_egress_chain` stopped on this row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EgressChainBreak {
    /// `egress_ledger.id` of the first row that does not match.
    pub row_id: i64,
}

fn valid(write: &EgressLedgerWrite) -> bool {
    let purpose_ok = matches!(
        write.purpose.as_str(),
        "model_download" | "update_check" | "cloud_llm" | "cloud_stt"
    ) || write.purpose.strip_prefix("lens:").is_some_and(|id| {
        !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit())
    });
    let hash_ok = write.payload_sha256.as_ref().is_none_or(|hash| {
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    let approval_ok = write.approval.as_ref().is_none_or(|approval| {
        approval == "preview"
            || approval == "system"
            || ["grant:", "meeting:"].iter().any(|prefix| {
                approval.strip_prefix(prefix).is_some_and(|id| {
                    !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit())
                })
            })
    });
    let provider_ok = write.provider_id.is_none_or(|id| id > 0);
    let audio_ok = write.audio_ms.is_none_or(|ms| i64::try_from(ms).is_ok());
    purpose_ok
        && hash_ok
        && approval_ok
        && provider_ok
        && audio_ok
        && !write.host.is_empty()
        && write.host.len() <= MAX_HOST
        && !write.outcome.is_empty()
        && write.outcome.len() <= MAX_OUTCOME
        && i64::try_from(write.bytes_out).is_ok()
        && i64::try_from(write.bytes_in).is_ok()
}

/// Appends one chained row and returns its id. Runs on the writer task, so
/// two appends cannot fork the chain.
pub(crate) fn append_chained(
    conn: &Connection,
    key: &DerivedKey,
    write: &EgressLedgerWrite,
) -> Result<i64, StatementError> {
    if !valid(write) {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let prev = last_hmac(conn)?;
    let hmac = seal(key, &prev, write)?;
    conn.query_row(
        "INSERT INTO egress_ledger (
            ts, purpose, host, bytes_out, bytes_in, data_classes, redaction_count,
            pseudonym_count, payload_sha256, approval, outcome, prev_hmac, hmac, private_gateway,
            provider_id, audio_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         RETURNING id",
        params![
            write.ts,
            write.purpose,
            write.host,
            i64::try_from(write.bytes_out).unwrap_or(i64::MAX),
            i64::try_from(write.bytes_in).unwrap_or(i64::MAX),
            write.data_classes,
            write.redaction_count,
            write.pseudonym_count,
            write.payload_sha256,
            write.approval,
            write.outcome,
            prev,
            hmac,
            i64::from(write.private_gateway),
            write.provider_id,
            write.audio_ms.and_then(|ms| i64::try_from(ms).ok()),
        ],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

fn last_hmac(conn: &Connection) -> Result<Vec<u8>, StatementError> {
    let found: Option<Vec<u8>> = conn
        .query_row("SELECT hmac FROM egress_ledger ORDER BY id DESC LIMIT 1", [], |row| row.get(0))
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(found.unwrap_or_else(|| EGRESS_GENESIS.to_vec()))
}

/// Checks every row, in id order. The first failing row is the break.
pub fn verify_egress_chain(
    rows: &[EgressLedgerRow],
    key: &DerivedKey,
) -> Result<(), EgressChainBreak> {
    let mut prev = EGRESS_GENESIS.to_vec();
    for row in rows {
        let stored_prev = row.prev_hmac.as_deref().unwrap_or(&[]);
        let expected =
            seal(key, &prev, &row.row).map_err(|_| EgressChainBreak { row_id: row.id })?;
        let prev_ok =
            stored_prev.len() == prev.len() && bool::from(stored_prev.ct_eq(prev.as_slice()));
        let hmac_ok = expected.len() == row.hmac.len()
            && bool::from(expected.as_slice().ct_eq(row.hmac.as_slice()));
        if !prev_ok || !hmac_ok {
            return Err(EgressChainBreak { row_id: row.id });
        }
        prev.clone_from(&row.hmac);
    }
    Ok(())
}

/// Domain separation from the `audit_log` chain, which uses the same key.
const DOMAIN: &[u8] = b"aftersight.egress_ledger.v1\0";

fn seal(
    key: &DerivedKey,
    prev: &[u8],
    write: &EgressLedgerWrite,
) -> Result<Vec<u8>, StatementError> {
    let mut payload = Vec::with_capacity(256);
    payload.extend_from_slice(DOMAIN);
    payload.extend_from_slice(prev);
    payload.extend_from_slice(&write.ts.to_be_bytes());
    for text in [write.purpose.as_str(), write.host.as_str()] {
        payload.extend_from_slice(text.as_bytes());
        payload.push(0xff);
    }
    payload.extend_from_slice(&write.bytes_out.to_be_bytes());
    payload.extend_from_slice(&write.bytes_in.to_be_bytes());
    payload.extend_from_slice(&write.data_classes.to_be_bytes());
    payload.extend_from_slice(&write.redaction_count.to_be_bytes());
    payload.extend_from_slice(&write.pseudonym_count.to_be_bytes());
    for text in
        [write.payload_sha256.as_deref(), write.approval.as_deref(), Some(write.outcome.as_str())]
    {
        match text {
            Some(text) => {
                payload.push(1);
                payload.extend_from_slice(text.as_bytes());
            }
            None => payload.push(0),
        }
        payload.push(0xff);
    }
    // Appended only when set, so rows written before 0013 verify unchanged.
    if write.private_gateway {
        payload.extend_from_slice(b"private_gateway");
        payload.push(0xff);
    }
    // Likewise from 0014: each only when set.
    if let Some(provider_id) = write.provider_id {
        payload.extend_from_slice(b"provider_id");
        payload.extend_from_slice(&provider_id.to_be_bytes());
        payload.push(0xff);
    }
    if let Some(audio_ms) = write.audio_ms {
        payload.extend_from_slice(b"audio_ms");
        payload.extend_from_slice(&audio_ms.to_be_bytes());
        payload.push(0xff);
    }
    key.with_key(|bytes| {
        let mut mac = Hmac::<Sha256>::new_from_slice(bytes).map_err(|_| ())?;
        mac.update(&payload);
        Ok(mac.finalize().into_bytes().to_vec())
    })
    .map_err(|()| StatementError::Db(DbError::Operation))
}

/// Rows with `from <= ts < to`, optionally one purpose, oldest first, at most `limit`.
pub(crate) fn list(
    conn: &Connection,
    from: i64,
    to: i64,
    purpose: Option<&str>,
    limit: u32,
) -> Result<Vec<EgressLedgerRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, purpose, host, bytes_out, bytes_in, data_classes, redaction_count,
                    pseudonym_count, payload_sha256, approval, outcome, prev_hmac, hmac,
                    private_gateway, provider_id, audio_ms
             FROM egress_ledger
             WHERE ts >= ?1 AND ts < ?2 AND (?3 IS NULL OR purpose = ?3)
             ORDER BY id LIMIT ?4",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map(params![from, to, purpose, limit], |row| {
            let bytes_out: i64 = row.get(4)?;
            let bytes_in: i64 = row.get(5)?;
            Ok(EgressLedgerRow {
                id: row.get(0)?,
                row: EgressLedgerWrite {
                    ts: row.get(1)?,
                    purpose: row.get(2)?,
                    host: row.get(3)?,
                    bytes_out: u64::try_from(bytes_out).unwrap_or(0),
                    bytes_in: u64::try_from(bytes_in).unwrap_or(0),
                    data_classes: row.get(6)?,
                    redaction_count: row.get(7)?,
                    pseudonym_count: row.get(8)?,
                    payload_sha256: row.get(9)?,
                    approval: row.get(10)?,
                    outcome: row.get(11)?,
                    private_gateway: row.get::<_, i64>(14)? != 0,
                    provider_id: row.get(15)?,
                    audio_ms: row
                        .get::<_, Option<i64>>(16)?
                        .map(|ms| u64::try_from(ms).unwrap_or(0)),
                },
                prev_hmac: row.get(12)?,
                hmac: row.get(13)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| statement_error(&err))?);
    }
    Ok(out)
}

/// Every row, for the chain check.
pub(crate) fn list_all(conn: &Connection) -> Result<Vec<EgressLedgerRow>, StatementError> {
    list(conn, i64::MIN, i64::MAX, None, u32::MAX)
}
