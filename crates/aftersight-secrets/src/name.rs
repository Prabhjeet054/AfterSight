//! Secret names. The pattern is `^[a-z0-9_.-]{1,64}$`.

use aftersight_core::CoreError;

/// Accepts a secret name.
///
/// The name is an identifier, not the secret. An invalid name is rejected
/// without copying it into the error.
pub fn validate_name(name: &str) -> Result<(), CoreError> {
    let bytes = name.as_bytes();
    if (1..=64).contains(&bytes.len())
        && bytes.iter().all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
    {
        Ok(())
    } else {
        Err(CoreError::crypto("secret name is invalid"))
    }
}
