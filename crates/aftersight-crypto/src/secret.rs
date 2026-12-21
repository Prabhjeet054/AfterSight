//! Key newtypes. Bytes leave the type only through [`with_key`](MasterKey::with_key).

use std::ops::Drop;

use zeroize::{Zeroize, Zeroizing};

use crate::random::random_bytes;

macro_rules! secret_key {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[repr(transparent)]
        pub struct $name {
            bytes: Zeroizing<[u8; 32]>,
        }

        impl $name {
            pub(crate) fn from_bytes(bytes: [u8; 32]) -> Self {
                Self { bytes: Zeroizing::new(bytes) }
            }

            /// Runs `f` on the raw key bytes.
            ///
            /// The slice is valid only for the call. A copy the closure keeps must be
            /// zeroized by the caller. This is the only way to read the bytes.
            pub fn with_key<T>(&self, f: impl FnOnce(&[u8; 32]) -> T) -> T {
                f(&self.bytes)
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                self.bytes.zeroize();
            }
        }
    };
}

secret_key! {
    /// The 32-byte root key. It is stored in the Keychain, not in the data directory.
    MasterKey
}

secret_key! {
    /// A key produced by HKDF from the master key.
    DerivedKey
}

secret_key! {
    /// The random key that seals media for one segment.
    SegmentKey
}

impl SegmentKey {
    /// Copies `bytes` into a segment key and zeroizes the local copy.
    ///
    /// The caller already holds the key, for example from [`crate::unwrap_segment_key`].
    pub fn new(mut bytes: [u8; 32]) -> Self {
        let key = Self::from_bytes(bytes);
        bytes.zeroize();
        key
    }
}

impl MasterKey {
    /// Copies the key so the store can keep one and return another.
    #[cfg(any(test, feature = "test-keystore"))]
    pub(crate) fn duplicate(&self) -> Self {
        self.with_key(|bytes| Self::from_bytes(*bytes))
    }

    /// Builds a key from `bytes` for tests. Release builds cannot call this.
    ///
    /// `test-keystore` does not compile in a release daemon, so this constructor
    /// cannot ship in `aftersightd`.
    #[cfg(any(test, feature = "test-keystore"))]
    #[must_use]
    pub fn from_test_bytes(bytes: [u8; 32]) -> Self {
        Self::from_bytes(bytes)
    }

    /// Draws a new master key from the operating-system RNG.
    ///
    /// The key is not written to the Keychain until a [`crate::KeyStore`] stores it.
    pub fn generate() -> Result<Self, aftersight_core::CoreError> {
        Ok(Self::from_bytes(random_bytes()?))
    }
}

secret_key! {
    /// The random key that encrypts one lens's storage and compiled-component
    /// cache (Phase 2). Destroying its wrapped copy crypto-shreds the lens's data.
    LensKey
}
