//! Operating-system random bytes. Failure does not fall back to a weaker source.

use rand::rngs::OsRng;
use rand::TryRngCore;
use zeroize::Zeroize;

use aftersight_core::CoreError;

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N], CoreError> {
    let mut bytes = [0u8; N];
    let mut rng = OsRng;
    if rng.try_fill_bytes(&mut bytes).is_err() {
        bytes.zeroize();
        return Err(CoreError::crypto("the operating system random source failed"));
    }
    Ok(bytes)
}
