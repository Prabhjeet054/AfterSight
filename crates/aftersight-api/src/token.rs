//! Bearer tokens. The database stores the HMAC, not the secret.

use std::sync::Arc;

use aftersight_core::{Clock, CoreError, TokenId};
use aftersight_crypto::DerivedKey;
use aftersight_db::DbWriter;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::TryRngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::scope::{Grant, Scope};

type TokenMac = Hmac<Sha256>;

/// A token the caller sees once.
///
/// [`Debug`] prints the id and scope. It does not print the bearer secret.
pub struct IssuedToken {
    /// Row id.
    pub id: TokenId,
    /// Scopes stored with the token.
    pub scope: Grant,
    bearer: Zeroizing<String>,
}

impl IssuedToken {
    /// The `Authorization` credential, without the `Bearer ` prefix.
    #[must_use]
    pub fn bearer(&self) -> &str {
        &self.bearer
    }
}

impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedToken")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Parsed credential. The secret bytes are zeroized on drop.
pub struct ParsedToken {
    /// The grant's primary scope, named in the credential's prefix.
    pub scope: Scope,
    /// Row to load.
    pub id: TokenId,
    /// Zeroized on drop. The stored HMAC covers the whole bearer, not these bytes alone.
    #[allow(dead_code)]
    secret: Zeroizing<[u8; 32]>,
}

impl ParsedToken {
    /// The 32 random bytes.
    #[must_use]
    #[allow(dead_code)]
    pub fn secret(&self) -> &[u8; 32] {
        &self.secret
    }
}

impl std::fmt::Debug for ParsedToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParsedToken")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Creates a token and stores only `HMAC-SHA256(token_hmac_key, bearer)`.
///
/// The bearer form is `as_<prefix>_<id>_<base64url secret>`, where the prefix
/// names the grant's primary scope ([`Scope::prefix`]). The id is the lookup
/// key. The secret is 32 random bytes.
///
/// # Errors
///
/// [`CoreError`] when the name is empty, the random source fails, or the
/// database does not store the HMAC.
pub async fn issue_token(
    writer: &DbWriter,
    key: &DerivedKey,
    clock: &dyn Clock,
    name: &str,
    scope: impl Into<Grant>,
) -> Result<IssuedToken, CoreError> {
    let scope = scope.into();
    if name.is_empty() || name.len() > 64 {
        return Err(CoreError::api("the token name is invalid"));
    }
    let mut placeholder = random_bytes()?;
    let created_at = clock.now_ms();
    let id = writer
        .create_token(name, &scope.as_string(), &placeholder, created_at)
        .await
        .map_err(|_| CoreError::db("the token could not be stored"))?;
    placeholder.zeroize();
    let mut secret = random_bytes()?;
    let mut encoded = URL_SAFE_NO_PAD.encode(secret.as_slice());
    let bearer = format!("as_{}_{}_{}", scope.primary().prefix(), id.as_raw(), encoded);
    encoded.zeroize();
    let mut hmac = token_hmac(key, bearer.as_bytes())?;
    secret.zeroize();
    let stored = writer.set_token_hmac(id, &hmac).await;
    hmac.zeroize();
    if stored.is_err() {
        let _ = writer.revoke_token(id, clock.now_ms()).await;
        return Err(CoreError::db("the token could not be stored"));
    }
    Ok(IssuedToken { id, scope, bearer: Zeroizing::new(bearer) })
}

/// Splits `as_<scope>_<id>_<base64url>` into its parts.
///
/// The secret is the remainder after the third `_`. Base64url uses `_`, so the
/// secret is not split on that character.
#[must_use]
pub fn parse_token(value: &str) -> Option<ParsedToken> {
    let rest = value.strip_prefix("as_")?;
    let (scope_str, rest) = rest.split_once('_')?;
    let scope = Scope::from_prefix(scope_str)?;
    let (id_str, secret_str) = rest.split_once('_')?;
    let id = parse_id(id_str)?;
    let secret = decode_secret(secret_str)?;
    Some(ParsedToken { scope, id, secret: Zeroizing::new(secret) })
}

/// `HMAC-SHA256` of `message` under the token key.
///
/// # Errors
///
/// [`CoreError`] when the MAC key is rejected. A 32-byte key is accepted.
pub fn token_hmac(key: &DerivedKey, message: &[u8]) -> Result<[u8; 32], CoreError> {
    key.with_key(|bytes| {
        let mut mac = TokenMac::new_from_slice(bytes).map_err(|_| ())?;
        mac.update(message);
        let digest = mac.finalize().into_bytes();
        let mut out = [0_u8; 32];
        out.copy_from_slice(&digest);
        Ok(out)
    })
    .map_err(|()| CoreError::crypto("the token mac could not be computed"))
}

/// Constant-time compare of two 32-byte MACs.
#[must_use]
pub fn mac_matches(expected: &[u8], stored: &[u8]) -> bool {
    expected.len() == stored.len() && bool::from(expected.ct_eq(stored))
}

/// Loads `Authorization` and returns the credential without the scheme.
#[must_use]
pub fn bearer_header(value: &str) -> Option<&str> {
    let (scheme, rest) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") || rest.is_empty() || rest.contains(' ') {
        return None;
    }
    Some(rest)
}

fn parse_id(value: &str) -> Option<TokenId> {
    if value.is_empty() || value.len() > 19 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if value.starts_with('0') && value != "0" {
        return None;
    }
    let id = value.parse::<i64>().ok()?;
    if id <= 0 {
        return None;
    }
    Some(TokenId::from_raw(id))
}

fn decode_secret(value: &str) -> Option<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut secret = [0_u8; 32];
    secret.copy_from_slice(&bytes);
    Some(secret)
}

fn random_bytes() -> Result<[u8; 32], CoreError> {
    let mut bytes = [0_u8; 32];
    let mut rng = OsRng;
    if rng.try_fill_bytes(&mut bytes).is_err() {
        bytes.zeroize();
        return Err(CoreError::crypto("the operating system random source failed"));
    }
    Ok(bytes)
}

/// Shared token key.
pub type TokenKey = Arc<DerivedKey>;

#[cfg(test)]
mod tests {
    use super::{bearer_header, mac_matches, parse_token, token_hmac};
    use crate::scope::Scope;
    use aftersight_crypto::{derive_key, KeyClass, MasterKey};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    #[test]
    fn a_credential_parses_and_the_mac_matches_in_constant_time() {
        let master = MasterKey::generate().expect("rng");
        let key = derive_key(&master, KeyClass::TokenHmac, b"").expect("phase 0 key class");
        let secret = URL_SAFE_NO_PAD.encode([7_u8; 32]);
        let sample = format!("as_read_7_{secret}");
        let parsed = parse_token(&sample).expect("parse");
        assert_eq!(parsed.id.as_raw(), 7);
        assert_eq!(parsed.scope, Scope::Read);
        assert_eq!(parsed.secret(), &[7_u8; 32]);
        let raw = [0xff_u8; 32];
        let underscored = URL_SAFE_NO_PAD.encode(raw);
        assert!(underscored.contains('_'), "{underscored}");
        let with_underscore = format!("as_admin_42_{underscored}");
        let parsed = parse_token(&with_underscore).expect("underscore secret");
        assert_eq!(parsed.id.as_raw(), 42);
        assert_eq!(parsed.scope, Scope::Admin);
        assert_eq!(parsed.secret(), &raw);
        assert!(parse_token("as_read_7_short").is_none());
        let mac = token_hmac(&key, sample.as_bytes()).expect("mac");
        assert!(mac_matches(&mac, &mac));
        let mut other = mac;
        other[0] ^= 1;
        assert!(!mac_matches(&mac, &other));
        assert_eq!(bearer_header("Bearer as_read_7_x"), Some("as_read_7_x"));
        assert_eq!(bearer_header("bearer as_read_7_x"), Some("as_read_7_x"));
        assert!(bearer_header("Basic as_read_7_x").is_none());
    }
}
