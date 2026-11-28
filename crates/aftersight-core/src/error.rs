//! Stable error codes and user-safe messages. Payloads stay off `Display`.

use std::fmt;
use std::io::ErrorKind as IoKind;

use crate::sensitive::Sensitive;

/// Which subsystem produced a [`CoreError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// Settings were missing or invalid.
    Config,
    /// A filesystem or other I/O operation failed.
    Io,
    /// Encryption, decryption, or key handling failed.
    Crypto,
    /// The database rejected or failed an operation.
    Db,
    /// An operating-system privacy permission is missing.
    Permission,
    /// Screen or text capture failed.
    Capture,
    /// The local API rejected a request or could not start.
    Api,
    /// Stored bytes failed an integrity check.
    Integrity,
}

/// An error safe to show to the user and to write in a log.
///
/// Each variant carries a stable code such as `AS-CRYPTO-001` and a static
/// message. A caller may attach a [`Sensitive`] detail for programmatic
/// context. `Display` and `Debug` include the code and the message only.
#[must_use]
pub enum CoreError {
    /// See [`ErrorKind::Config`]. Code `AS-CONFIG-001`.
    Config(Coded),
    /// See [`ErrorKind::Io`]. Code `AS-IO-001`.
    Io(Coded),
    /// See [`ErrorKind::Crypto`]. Code `AS-CRYPTO-001`.
    Crypto(Coded),
    /// See [`ErrorKind::Db`]. Code `AS-DB-001`.
    Db(Coded),
    /// See [`ErrorKind::Permission`]. Code `AS-PERMISSION-001`.
    Permission(Coded),
    /// See [`ErrorKind::Capture`]. Code `AS-CAPTURE-001`.
    Capture(Coded),
    /// See [`ErrorKind::Api`]. Code `AS-API-001`.
    Api(Coded),
    /// See [`ErrorKind::Integrity`]. Code `AS-INTEGRITY-001`.
    Integrity(Coded),
}

/// Code, user-safe message, and an optional detail that must not be formatted.
pub struct Coded {
    code: &'static str,
    message: &'static str,
    detail: Option<Sensitive<String>>,
}

impl CoreError {
    /// Configuration error `AS-CONFIG-001`.
    ///
    /// `message` is shown to the user. It must be a fixed phrase, not a path,
    /// title, URL, or captured string.
    pub fn config(message: &'static str) -> Self {
        Self::Config(Coded::new("AS-CONFIG-001", message))
    }

    /// I/O error `AS-IO-001`.
    ///
    /// `message` is shown to the user and must not include a path.
    pub fn io(message: &'static str) -> Self {
        Self::Io(Coded::new("AS-IO-001", message))
    }

    /// Maps an [`std::io::Error`] using only its [`std::io::ErrorKind`].
    ///
    /// The operating system's message is discarded because it often contains a path.
    pub fn from_io(err: &std::io::Error) -> Self {
        let message = match err.kind() {
            IoKind::NotFound => "a required file is missing",
            IoKind::PermissionDenied => "permission denied",
            IoKind::AlreadyExists => "a file already exists",
            IoKind::WouldBlock => "the operation would block",
            IoKind::InvalidInput => "invalid input",
            IoKind::InvalidData => "invalid data",
            IoKind::TimedOut => "the operation timed out",
            IoKind::Interrupted => "the operation was interrupted",
            IoKind::UnexpectedEof => "unexpected end of file",
            IoKind::OutOfMemory => "out of memory",
            IoKind::WriteZero => "a write returned no bytes",
            _ => "input/output failed",
        };
        Self::io(message)
    }

    /// Cryptographic error `AS-CRYPTO-001`.
    ///
    /// `message` must not include key material, nonces, or plaintext.
    pub fn crypto(message: &'static str) -> Self {
        Self::Crypto(Coded::new("AS-CRYPTO-001", message))
    }

    /// Database error `AS-DB-001`.
    ///
    /// `message` must not include SQL bound to captured text.
    pub fn db(message: &'static str) -> Self {
        Self::Db(Coded::new("AS-DB-001", message))
    }

    /// Missing OS privacy permission `AS-PERMISSION-001`.
    ///
    /// This is screen recording or accessibility, not a filesystem errno.
    pub fn permission(message: &'static str) -> Self {
        Self::Permission(Coded::new("AS-PERMISSION-001", message))
    }

    /// Capture error `AS-CAPTURE-001`.
    ///
    /// `message` must not include window titles or captured text.
    pub fn capture(message: &'static str) -> Self {
        Self::Capture(Coded::new("AS-CAPTURE-001", message))
    }

    /// Local API error `AS-API-001`.
    ///
    /// `message` must not include bearer tokens or request bodies.
    pub fn api(message: &'static str) -> Self {
        Self::Api(Coded::new("AS-API-001", message))
    }

    /// Integrity error `AS-INTEGRITY-001`.
    ///
    /// `message` must not include the failing bytes.
    pub fn integrity(message: &'static str) -> Self {
        Self::Integrity(Coded::new("AS-INTEGRITY-001", message))
    }

    /// Attaches context that `Display` and `Debug` omit.
    pub fn with_detail(mut self, detail: Sensitive<String>) -> Self {
        self.coded_mut().detail = Some(detail);
        self
    }

    /// The subsystem that failed.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Config(_) => ErrorKind::Config,
            Self::Io(_) => ErrorKind::Io,
            Self::Crypto(_) => ErrorKind::Crypto,
            Self::Db(_) => ErrorKind::Db,
            Self::Permission(_) => ErrorKind::Permission,
            Self::Capture(_) => ErrorKind::Capture,
            Self::Api(_) => ErrorKind::Api,
            Self::Integrity(_) => ErrorKind::Integrity,
        }
    }

    /// Stable code, for example `AS-CRYPTO-001`.
    pub fn code(&self) -> &'static str {
        self.coded().code
    }

    /// User-safe message. This string is fixed by the caller and contains no payload.
    pub fn message(&self) -> &'static str {
        self.coded().message
    }

    /// Context omitted from `Display` and `Debug`.
    pub fn detail(&self) -> Option<&Sensitive<String>> {
        self.coded().detail.as_ref()
    }

    fn coded(&self) -> &Coded {
        match self {
            Self::Config(coded)
            | Self::Io(coded)
            | Self::Crypto(coded)
            | Self::Db(coded)
            | Self::Permission(coded)
            | Self::Capture(coded)
            | Self::Api(coded)
            | Self::Integrity(coded) => coded,
        }
    }

    fn coded_mut(&mut self) -> &mut Coded {
        match self {
            Self::Config(coded)
            | Self::Io(coded)
            | Self::Crypto(coded)
            | Self::Db(coded)
            | Self::Permission(coded)
            | Self::Capture(coded)
            | Self::Api(coded)
            | Self::Integrity(coded) => coded,
        }
    }
}

impl Coded {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message, detail: None }
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl fmt::Debug for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreError")
            .field("kind", &self.kind())
            .field("code", &self.code())
            .field("message", &self.message())
            .finish()
    }
}

impl std::error::Error for CoreError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_has_the_code_and_not_the_payload() {
        let payload = "hunter2-payload";
        let cases = [
            CoreError::config("configuration is invalid"),
            CoreError::io("input/output failed"),
            CoreError::crypto("a cryptographic operation failed"),
            CoreError::db("the database operation failed"),
            CoreError::permission("a required permission is missing"),
            CoreError::capture("screen capture failed"),
            CoreError::api("the local API request failed"),
            CoreError::integrity("stored data failed an integrity check"),
        ];
        for error in cases {
            let error = error.with_detail(Sensitive::new(payload.to_string()));
            let display = error.to_string();
            let debug = format!("{error:?}");
            assert!(display.contains(error.code()), "{display}");
            assert!(display.contains(error.message()), "{display}");
            assert!(!display.contains(payload), "{display}");
            assert!(!debug.contains(payload), "{debug}");
            assert!(error.detail().is_some());
        }
    }

    #[test]
    fn codes_are_stable_class_ids() {
        let cases = [
            (CoreError::config("configuration is invalid"), "AS-CONFIG-001"),
            (CoreError::io("input/output failed"), "AS-IO-001"),
            (CoreError::crypto("a cryptographic operation failed"), "AS-CRYPTO-001"),
            (CoreError::db("the database operation failed"), "AS-DB-001"),
            (CoreError::permission("a required permission is missing"), "AS-PERMISSION-001"),
            (CoreError::capture("screen capture failed"), "AS-CAPTURE-001"),
            (CoreError::api("the local API request failed"), "AS-API-001"),
            (CoreError::integrity("stored data failed an integrity check"), "AS-INTEGRITY-001"),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert!(code.starts_with("AS-"));
            assert_eq!(code.chars().filter(|ch| *ch == '-').count(), 2);
        }
    }

    #[test]
    fn io_mapping_drops_the_os_message() {
        let path = "/Users/me/Library/Application Support/Aftersight/secret.db";
        let os = std::io::Error::new(IoKind::NotFound, path);
        let error = CoreError::from_io(&os);
        let display = error.to_string();
        assert_eq!(error.kind(), ErrorKind::Io);
        assert!(display.contains("AS-IO-001"));
        assert!(!display.contains(path));
        assert!(!display.contains("Users"));
        assert!(!format!("{error:?}").contains(path));
    }
}
