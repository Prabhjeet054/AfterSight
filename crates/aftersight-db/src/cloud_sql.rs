//! Standing grants (`egress_grants`), the monthly cloud spend
//! (`cloud_spend`) and configured providers (`cloud_providers`), for the
//! outbound pipeline (ADR 0047).
//!
//! A grant use is taken in one statement on the writer task, so two
//! requests can never both take the last use, and a revoked or expired grant
//! is never taken.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{statement_error, DbError, StatementError};

/// Longest a grant may last, in milliseconds (the table's CHECK).
pub const GRANT_MAX_MS: i64 = 2_592_000_000;

/// A new standing grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantWrite {
    /// `cloud_llm`, `cloud_stt` or `lens:<id>`.
    pub purpose: String,
    /// `cloud_providers.id` for cloud purposes; `None` for a lens.
    pub provider_id: Option<i64>,
    /// Data class bitmask covered.
    pub data_classes: u32,
    /// Requests allowed, at least 1.
    pub max_requests: u32,
    /// Bytes allowed, at least 1.
    pub max_bytes: u64,
    /// Unix milliseconds.
    pub created_at: i64,
    /// Unix milliseconds, after `created_at` and at most 30 days later.
    pub expires_at: i64,
}

/// One stored grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRow {
    /// Row id.
    pub id: i64,
    /// The values written.
    pub grant: GrantWrite,
    /// Requests used.
    pub used_requests: u32,
    /// Bytes used.
    pub used_bytes: u64,
    /// Unix milliseconds when revoked.
    pub revoked_at: Option<i64>,
}

/// One request asking a grant to cover it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantTake {
    /// Purpose label.
    pub purpose: String,
    /// Provider id, for cloud purposes.
    pub provider_id: Option<i64>,
    /// Data classes in the request: all must be covered.
    pub data_classes: u32,
    /// Request bytes.
    pub bytes: u64,
    /// Unix milliseconds.
    pub now_ms: i64,
}

/// A new configured provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudProviderWrite {
    /// `anthropic`, `openai`, `openai_compat` or `stt_<name>`.
    pub kind: String,
    /// `https://...`.
    pub base_url: String,
    /// Model name, when the kind needs one.
    pub model: Option<String>,
    /// The secrets store entry that holds the key (not the key).
    pub secret_ref: String,
    /// Enabled.
    pub enabled: bool,
    /// Unix milliseconds.
    pub created_at: i64,
    /// The user marked it a private gateway: it may resolve to a private
    /// address, and the ledger marks every request to it (P2-13).
    pub private_gateway: bool,
    /// `bearer` or `api_key` (Azure `OpenAI`).
    pub auth_header: String,
}

/// One stored cloud provider. The key is in the secrets store, never here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudProviderRow {
    /// `cloud_providers.id`.
    pub id: i64,
    /// The values written (the model as last chosen).
    pub provider: CloudProviderWrite,
    /// When the user acknowledged, for this speech-to-text provider, that
    /// spoken secrets reach it (P2-14). `None` until then.
    pub audio_warning_acked_at: Option<i64>,
}

const PROVIDER_COLUMNS: &str = "id, kind, base_url, model, secret_ref, enabled, created_at, \
                                private_gateway, auth_header, audio_warning_acked_at";

fn provider_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudProviderRow> {
    Ok(CloudProviderRow {
        id: row.get(0)?,
        provider: CloudProviderWrite {
            kind: row.get(1)?,
            base_url: row.get(2)?,
            model: row.get(3)?,
            secret_ref: row.get(4)?,
            enabled: row.get::<_, i64>(5)? != 0,
            created_at: row.get(6)?,
            private_gateway: row.get::<_, i64>(7)? != 0,
            auth_header: row.get(8)?,
        },
        audio_warning_acked_at: row.get(9)?,
    })
}

/// Every configured provider, by id.
pub(crate) fn list_providers(conn: &Connection) -> Result<Vec<CloudProviderRow>, StatementError> {
    let sql = concat!(
        "SELECT id, kind, base_url, model, secret_ref, enabled, created_at, \
                                private_gateway, auth_header, audio_warning_acked_at",
        " FROM cloud_providers ORDER BY id"
    );
    debug_assert!(sql.contains(PROVIDER_COLUMNS));
    let mut stmt = conn.prepare(sql).map_err(|err| statement_error(&err))?;
    let rows = stmt.query_map([], provider_row).map_err(|err| statement_error(&err))?;
    rows.collect::<Result<_, _>>().map_err(|err| statement_error(&err))
}

/// Sets the chosen model (`None` clears it). False when the id is absent.
pub(crate) fn set_provider_model(
    conn: &Connection,
    id: i64,
    model: Option<&str>,
) -> Result<bool, StatementError> {
    if model.is_some_and(|model| !valid_model(model)) {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let changed = conn
        .execute("UPDATE cloud_providers SET model = ?2 WHERE id = ?1", params![id, model])
        .map_err(|err| statement_error(&err))?;
    Ok(changed > 0)
}

/// Turns a provider on or off. False when the id is absent.
pub(crate) fn set_provider_enabled(
    conn: &Connection,
    id: i64,
    enabled: bool,
) -> Result<bool, StatementError> {
    let changed = conn
        .execute(
            "UPDATE cloud_providers SET enabled = ?2 WHERE id = ?1",
            params![id, i64::from(enabled)],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(changed > 0)
}

/// Records the one-time audio warning acknowledgement for a speech-to-text
/// provider (P2-14). Keeps the first time. False when the id is absent or
/// the provider is not a speech-to-text provider.
pub(crate) fn ack_audio_warning(
    conn: &Connection,
    id: i64,
    at: i64,
) -> Result<bool, StatementError> {
    let changed = conn
        .execute(
            "UPDATE cloud_providers
             SET audio_warning_acked_at = coalesce(audio_warning_acked_at, ?2)
             WHERE id = ?1 AND kind GLOB 'stt_*'",
            params![id, at],
        )
        .map_err(|err| statement_error(&err))?;
    Ok(changed > 0)
}

/// Deletes a provider (its grants go with it). False when the id is absent.
pub(crate) fn delete_provider(conn: &Connection, id: i64) -> Result<bool, StatementError> {
    let changed = conn
        .execute("DELETE FROM cloud_providers WHERE id = ?1", params![id])
        .map_err(|err| statement_error(&err))?;
    Ok(changed > 0)
}

/// A provider's model id: 1 to 200 printable ASCII characters, no spaces.
#[must_use]
pub fn valid_model(model: &str) -> bool {
    (1..=200).contains(&model.len()) && model.bytes().all(|byte| byte.is_ascii_graphic())
}

fn purpose_ok(purpose: &str) -> bool {
    matches!(purpose, "cloud_llm" | "cloud_stt")
        || purpose.strip_prefix("lens:").is_some_and(|id| {
            !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit())
        })
}

fn valid_grant(grant: &GrantWrite) -> bool {
    let cloud = matches!(grant.purpose.as_str(), "cloud_llm" | "cloud_stt");
    purpose_ok(&grant.purpose)
        && cloud == grant.provider_id.is_some()
        && grant.max_requests >= 1
        && grant.max_bytes >= 1
        && i64::try_from(grant.max_bytes).is_ok()
        && grant.expires_at > grant.created_at
        && grant.expires_at - grant.created_at <= GRANT_MAX_MS
        && grant.data_classes != 0
}

pub(crate) fn create_grant(conn: &Connection, grant: &GrantWrite) -> Result<i64, StatementError> {
    if !valid_grant(grant) {
        return Err(StatementError::Db(DbError::Invalid));
    }
    conn.query_row(
        "INSERT INTO egress_grants (
            purpose, provider_id, data_classes, max_requests, max_bytes, created_at, expires_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
        params![
            grant.purpose,
            grant.provider_id,
            grant.data_classes,
            grant.max_requests,
            i64::try_from(grant.max_bytes).unwrap_or(i64::MAX),
            grant.created_at,
            grant.expires_at,
        ],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}

/// Revokes a grant. `Ok(false)` when there is no such grant or it was
/// already revoked.
pub(crate) fn revoke_grant(conn: &Connection, id: i64, at: i64) -> Result<bool, StatementError> {
    conn.execute(
        "UPDATE egress_grants SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
        params![id, at],
    )
    .map(|changed| changed == 1)
    .map_err(|err| statement_error(&err))
}

/// Takes one use of the active grant that covers `take` and expires first.
pub(crate) fn take_grant(
    conn: &Connection,
    take: &GrantTake,
) -> Result<Option<i64>, StatementError> {
    if !purpose_ok(&take.purpose) {
        return Ok(None);
    }
    let bytes = i64::try_from(take.bytes).unwrap_or(i64::MAX);
    conn.query_row(
        "UPDATE egress_grants
            SET used_requests = used_requests + 1, used_bytes = used_bytes + ?4
          WHERE id = (
            SELECT id FROM egress_grants
             WHERE purpose = ?1 AND provider_id IS ?2
               AND revoked_at IS NULL AND expires_at > ?5
               AND (?3 & ~data_classes) = 0
               AND used_requests < max_requests
               AND used_bytes + ?4 <= max_bytes
             ORDER BY expires_at, id LIMIT 1
          )
          RETURNING id",
        params![take.purpose, take.provider_id, take.data_classes, bytes, take.now_ms],
        |row| row.get(0),
    )
    .optional()
    .map_err(|err| statement_error(&err))
}

pub(crate) fn list_grants(conn: &Connection) -> Result<Vec<GrantRow>, StatementError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, purpose, provider_id, data_classes, max_requests, max_bytes,
                    used_requests, used_bytes, created_at, expires_at, revoked_at
             FROM egress_grants ORDER BY id",
        )
        .map_err(|err| statement_error(&err))?;
    let rows = stmt
        .query_map([], |row| {
            let max_bytes: i64 = row.get(5)?;
            let used_bytes: i64 = row.get(7)?;
            Ok(GrantRow {
                id: row.get(0)?,
                grant: GrantWrite {
                    purpose: row.get(1)?,
                    provider_id: row.get(2)?,
                    data_classes: row.get(3)?,
                    max_requests: row.get(4)?,
                    max_bytes: u64::try_from(max_bytes).unwrap_or(0),
                    created_at: row.get(8)?,
                    expires_at: row.get(9)?,
                },
                used_requests: row.get(6)?,
                used_bytes: u64::try_from(used_bytes).unwrap_or(0),
                revoked_at: row.get(10)?,
            })
        })
        .map_err(|err| statement_error(&err))?;
    rows.collect::<Result<_, _>>().map_err(|err| statement_error(&err))
}

fn valid_month(month: u32) -> bool {
    (197_001..=999_912).contains(&month) && (1..=12).contains(&(month % 100))
}

/// Adds `micro_usd` to `month` unless the total would pass `limit`.
pub(crate) fn reserve_spend(
    conn: &Connection,
    month: u32,
    micro_usd: u64,
    limit: u64,
) -> Result<bool, StatementError> {
    if !valid_month(month) {
        return Err(StatementError::Db(DbError::Invalid));
    }
    let (Ok(micro_usd), Ok(limit)) = (i64::try_from(micro_usd), i64::try_from(limit)) else {
        return Ok(false);
    };
    let spent = spent(conn, month)?;
    let Some(total) = i64::try_from(spent).ok().and_then(|spent| spent.checked_add(micro_usd))
    else {
        return Ok(false);
    };
    if total > limit {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO cloud_spend (month, micro_usd) VALUES (?1, ?2)
         ON CONFLICT(month) DO UPDATE SET micro_usd = micro_usd + excluded.micro_usd",
        params![month, micro_usd],
    )
    .map_err(|err| statement_error(&err))?;
    Ok(true)
}

pub(crate) fn spent(conn: &Connection, month: u32) -> Result<u64, StatementError> {
    let spent: Option<i64> = conn
        .query_row("SELECT micro_usd FROM cloud_spend WHERE month = ?1", params![month], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|err| statement_error(&err))?;
    Ok(spent.map_or(0, |spent| u64::try_from(spent).unwrap_or(0)))
}

pub(crate) fn insert_provider(
    conn: &Connection,
    provider: &CloudProviderWrite,
) -> Result<i64, StatementError> {
    if !provider.base_url.starts_with("https://")
        || provider.secret_ref.is_empty()
        || provider.secret_ref.len() > 255
        || provider.model.as_deref().is_some_and(|model| !valid_model(model))
        || !matches!(provider.auth_header.as_str(), "bearer" | "api_key")
    {
        return Err(StatementError::Db(DbError::Invalid));
    }
    conn.query_row(
        "INSERT INTO cloud_providers (kind, base_url, model, secret_ref, enabled, created_at,
                                      private_gateway, auth_header)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
        params![
            provider.kind,
            provider.base_url,
            provider.model,
            provider.secret_ref,
            i64::from(provider.enabled),
            provider.created_at,
            i64::from(provider.private_gateway),
            provider.auth_header,
        ],
        |row| row.get(0),
    )
    .map_err(|err| statement_error(&err))
}
