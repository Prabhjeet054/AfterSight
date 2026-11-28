//! A name that can be carried around without the secret bytes.

use std::fmt;

use secrecy::SecretString;

use aftersight_core::CoreError;

use crate::name::validate_name;
use crate::store::SecretStore;

/// A credential name. The secret is loaded only inside [`SecretRef::with_secret`].
///
/// Callers pass this into the function that needs the credential. The closure
/// is the point of use. The secret must not be copied into a prompt, an
/// environment variable, a process argument, a log line, or an error string.
#[derive(Clone, Eq, PartialEq)]
pub struct SecretRef {
    name: String,
}

impl SecretRef {
    /// Builds a reference after checking the name pattern.
    ///
    /// This does not read the database and does not require the name to exist.
    pub fn new(name: &str) -> Result<Self, CoreError> {
        validate_name(name)?;
        Ok(Self { name: name.to_owned() })
    }

    /// The stored name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Loads the secret and hands it to `use_secret` for this call only.
    ///
    /// Returns `Ok(None)` when the name is not in the store. The `SecretString`
    /// is dropped, and therefore zeroized, when `use_secret` returns.
    pub fn with_secret<T>(
        &self,
        store: &SecretStore,
        use_secret: impl FnOnce(&SecretString) -> T,
    ) -> Result<Option<T>, CoreError> {
        Ok(store.get(&self.name)?.as_ref().map(use_secret))
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRef").field("name", &self.name).finish()
    }
}
