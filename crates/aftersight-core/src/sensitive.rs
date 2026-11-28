//! A wrapper whose formatting and serialization refuse to reveal the value.

use std::fmt;

use serde::de::{Deserialize, Deserializer};

/// Substituted for a secret in `Debug`, `Display`, and redacted logs.
pub const REDACTED: &str = "[REDACTED]";

/// Holds a value that logs and `Display` must not reveal.
///
/// `Sensitive<T>` does not implement `Serialize`. Storage code opts in by
/// serializing the reference from [`Sensitive::expose_for_storage`].
///
/// ```compile_fail,E0277
/// let secret = aftersight_core::Sensitive::new(String::from("hunter2"));
/// let _json = serde_json::to_string(&secret);
/// ```
#[must_use]
pub struct Sensitive<T> {
    value: T,
}

impl<T> Sensitive<T> {
    /// Wraps `value`. Formatting this wrapper does not read `value`.
    pub const fn new(value: T) -> Self {
        Self { value }
    }

    /// Returns the inner value for deliberate storage or cryptographic use.
    ///
    /// This is the only borrowed view of the value. Serializing the returned
    /// reference is the caller's explicit choice.
    pub const fn expose_for_storage(&self) -> &T {
        &self.value
    }

    /// Consumes the wrapper and returns the inner value.
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> fmt::Debug for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T> fmt::Display for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T: Clone> Clone for Sensitive<T> {
    fn clone(&self) -> Self {
        Self { value: self.value.clone() }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Sensitive<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_hide_the_value() {
        let secret = Sensitive::new("hunter2");
        let debug = format!("{secret:?}");
        let display = format!("{secret}");
        assert_eq!(debug, REDACTED);
        assert_eq!(display, REDACTED);
        assert!(!debug.contains("hunter2"));
        assert!(!display.contains("hunter2"));
    }

    #[test]
    fn expose_for_storage_is_the_serialization_opt_in() {
        let secret = Sensitive::new(String::from("hunter2"));
        let json = serde_json::to_string(secret.expose_for_storage()).unwrap();
        assert_eq!(json, "\"hunter2\"");
        assert!(!format!("{secret:?}").contains("hunter2"));
    }

    #[test]
    fn deserialize_rewraps_without_displaying() {
        let secret: Sensitive<String> = serde_json::from_str("\"hunter2\"").unwrap();
        assert_eq!(secret.to_string(), REDACTED);
        assert_eq!(secret.expose_for_storage(), "hunter2");
    }
}
