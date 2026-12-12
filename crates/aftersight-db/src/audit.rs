//! HMAC chain for `audit_log`. The key is the audit key. Payloads are not captured text.

use aftersight_core::TokenId;
use aftersight_crypto::DerivedKey;
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{statement_error, DbError, StatementError};
use crate::rows::{AuditLogRow, AuditWrite};
use crate::write_sql;

/// Link used when the log is empty. The first row stores this as `prev_hmac`.
pub const AUDIT_GENESIS: [u8; 32] = [0_u8; 32];

/// `verify_audit_chain` stopped on this row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuditChainBreak {
    /// `audit_log.id` of the first row that does not match the chain.
    pub row_id: i64,
}

/// Appends one chained audit row and returns its id.
///
/// The previous HMAC is read in this call. Callers on the writer task run it
/// inside the writer's connection so two appends cannot fork the chain.
pub(crate) fn append_chained(
    conn: &Connection,
    key: &DerivedKey,
    ts: i64,
    actor: Option<TokenId>,
    action: &str,
    target: Option<&str>,
    result: &str,
) -> Result<i64, StatementError> {
    let prev = last_hmac(conn)?;
    let target_bytes = target.unwrap_or("");
    let hmac = seal(key, &prev, ts, actor, action, target_bytes, result)?;
    write_sql::insert_audit(
        conn,
        &AuditWrite {
            ts,
            actor_token_id: actor,
            action: action.to_owned(),
            target: target.map(str::to_owned),
            result: result.to_owned(),
            prev_hmac: Some(prev),
            hmac,
        },
    )
}

/// Checks every row, in `id` order, against `key`.
///
/// The first failing row is [`AuditChainBreak::row_id`]. A matching chain
/// returns `Ok`.
pub fn verify_audit_chain(rows: &[AuditLogRow], key: &DerivedKey) -> Result<(), AuditChainBreak> {
    let mut prev = AUDIT_GENESIS.to_vec();
    for row in rows {
        let stored_prev = row.prev_hmac.as_deref().unwrap_or(&[]);
        let target = row.target.as_deref().unwrap_or("");
        let expected =
            seal(key, &prev, row.ts, row.actor_token_id, &row.action, target, &row.result)
                .map_err(|_| AuditChainBreak { row_id: row.id })?;
        let prev_ok =
            stored_prev.len() == prev.len() && bool::from(stored_prev.ct_eq(prev.as_slice()));
        let hmac_ok = expected.len() == row.hmac.len()
            && bool::from(expected.as_slice().ct_eq(row.hmac.as_slice()));
        if !prev_ok || !hmac_ok {
            return Err(AuditChainBreak { row_id: row.id });
        }
        prev.clone_from(&row.hmac);
    }
    Ok(())
}

pub(crate) fn last_hmac(conn: &Connection) -> Result<Vec<u8>, StatementError> {
    let found: Option<Vec<u8>> = conn
        .query_row("SELECT hmac FROM audit_log ORDER BY id DESC LIMIT 1", [], |row| row.get(0))
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(found.unwrap_or_else(|| AUDIT_GENESIS.to_vec()))
}

fn seal(
    key: &DerivedKey,
    prev: &[u8],
    ts: i64,
    actor: Option<TokenId>,
    action: &str,
    target: &str,
    result: &str,
) -> Result<Vec<u8>, StatementError> {
    let mut payload = Vec::new();
    payload.extend_from_slice(prev);
    payload.extend_from_slice(&ts.to_be_bytes());
    match actor {
        Some(id) => {
            payload.push(1);
            payload.extend_from_slice(&id.as_raw().to_be_bytes());
        }
        None => payload.push(0),
    }
    payload.extend_from_slice(action.as_bytes());
    payload.push(0xff);
    payload.extend_from_slice(target.as_bytes());
    payload.push(0xff);
    payload.extend_from_slice(result.as_bytes());
    key.with_key(|bytes| mac(bytes, &payload)).map_err(|()| StatementError::Db(DbError::Operation))
}

fn mac(key: &[u8; 32], payload: &[u8]) -> Result<Vec<u8>, ()> {
    let mut hasher = Hmac::<Sha256>::new_from_slice(key).map_err(|_| ())?;
    hasher.update(payload);
    Ok(hasher.finalize().into_bytes().to_vec())
}

pub(crate) fn list_audit(conn: &Connection) -> Result<Vec<AuditLogRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, ts, actor_token_id, action, target, result, prev_hmac, hmac
             FROM audit_log ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            let actor: Option<i64> = row.get(2)?;
            Ok(AuditLogRow {
                id: row.get(0)?,
                ts: row.get(1)?,
                actor_token_id: actor.map(TokenId::from_raw),
                action: row.get(3)?,
                target: row.get(4)?,
                result: row.get(5)?,
                prev_hmac: row.get(6)?,
                hmac: row.get(7)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| statement_error(&err))?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};

    use aftersight_core::TokenId;

    use super::verify_audit_chain;

    #[test]
    fn a_tampered_hmac_is_the_broken_row() {
        let master = MasterKey::generate().expect("rng");
        let key = derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class");
        let conn = rusqlite::Connection::open_in_memory().expect("memory");
        conn.execute_batch(
            "CREATE TABLE audit_log (
                id INTEGER PRIMARY KEY,
                ts INTEGER NOT NULL,
                actor_token_id INTEGER,
                action TEXT NOT NULL,
                target TEXT,
                result TEXT NOT NULL,
                prev_hmac BLOB,
                hmac BLOB NOT NULL
            );",
        )
        .expect("schema");
        let first = super::append_chained(
            &conn,
            &key,
            10,
            Some(TokenId::from_raw(4)),
            "capture.pause",
            None,
            "ok",
        )
        .expect("first");
        let _second =
            super::append_chained(&conn, &key, 11, None, "segment.shred", Some("9"), "ok")
                .expect("second");
        let mut rows = super::list_audit(&conn).expect("list");
        assert!(verify_audit_chain(&rows, &key).is_ok());
        rows[0].hmac[0] ^= 0xff;
        let broken = verify_audit_chain(&rows, &key).expect_err("tamper");
        assert_eq!(broken.row_id, first);
    }
}
