//! Load and save failures. Messages name fields, not file paths or setting values.

use std::fmt;

use aftersight_core::CoreError;

use crate::validate::Violation;

/// Why a settings load, migration, or save stopped.
#[derive(Debug)]
pub enum ConfigError {
    /// Filesystem failure. The display text is a [`CoreError`] and has no path.
    Io(CoreError),
    /// The document is not TOML this build understands.
    Parse {
        /// A short serde or TOML message, capped and single-line.
        message: String,
    },
    /// Schema migration could not bring the file to this build.
    Schema {
        /// Version found in the file, or `None` when it was not an integer.
        found: Option<u32>,
        /// What the operator can do.
        message: &'static str,
    },
    /// Environment, CLI, or validation rejected the merged settings.
    ///
    /// Every problem found in that pass is included.
    Rejected {
        /// Weakening attempts, unknown variables, and range violations.
        reasons: Vec<Rejection>,
    },
}

/// One reason merged settings were refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// `AFTERSIGHT_*` name that does not match a setting.
    UnknownEnv {
        /// The variable name, without its value.
        key: String,
    },
    /// A known variable whose value could not be parsed. The value is omitted.
    InvalidValue {
        /// The variable or field name.
        key: String,
    },
    /// An environment or CLI change would have made privacy weaker.
    Weakening {
        /// Dotted field, such as `privacy.skip_private_browsing`.
        field: &'static str,
    },
    /// A setting that only the settings file may change.
    FileOnly {
        /// Dotted field, such as `llm.ollama_url`.
        field: &'static str,
    },
    /// A value is outside its allowed range or combination.
    Invalid {
        /// The validation failure.
        violation: Violation,
    },
}

impl ConfigError {
    pub(crate) fn parse(err: impl fmt::Display) -> Self {
        let mut message = String::new();
        for ch in err.to_string().chars() {
            if ch == '\n' || ch == '\r' {
                break;
            }
            message.push(ch);
            if message.len() >= 180 {
                break;
            }
        }
        Self::Parse { message }
    }

    pub(crate) fn rejected(reasons: Vec<Rejection>) -> Self {
        Self::Rejected { reasons }
    }

    /// Maps this failure onto the shared config error code.
    ///
    /// The core error stays a static sentence. Field names stay on [`Display`]
    /// for this type so a person can fix the file.
    pub fn core_error(&self) -> CoreError {
        match self {
            Self::Io(error) => match error.kind() {
                aftersight_core::ErrorKind::Io => CoreError::io(error.message()),
                aftersight_core::ErrorKind::Config => CoreError::config(error.message()),
                aftersight_core::ErrorKind::Crypto => CoreError::crypto(error.message()),
                aftersight_core::ErrorKind::Db => CoreError::db(error.message()),
                aftersight_core::ErrorKind::Permission => CoreError::permission(error.message()),
                aftersight_core::ErrorKind::Capture => CoreError::capture(error.message()),
                aftersight_core::ErrorKind::Api => CoreError::api(error.message()),
                aftersight_core::ErrorKind::Integrity => CoreError::integrity(error.message()),
            },
            Self::Parse { .. } => CoreError::config("settings file could not be parsed"),
            Self::Schema { .. } => CoreError::config("settings schema version is unsupported"),
            Self::Rejected { .. } => CoreError::config("settings were rejected"),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Parse { message } => write!(formatter, "AS-CONFIG-001: {message}"),
            Self::Schema { found, message } => match found {
                Some(version) => write!(formatter, "AS-CONFIG-001: schema {version}: {message}"),
                None => write!(formatter, "AS-CONFIG-001: {message}"),
            },
            Self::Rejected { reasons } => {
                write!(formatter, "AS-CONFIG-001:")?;
                for reason in reasons {
                    write!(formatter, " {reason};")?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEnv { key } => write!(formatter, "unknown environment variable {key}"),
            Self::InvalidValue { key } => {
                write!(formatter, "{key} has a value this build cannot use")
            }
            Self::Weakening { field } => {
                write!(formatter, "{field} cannot be weakened from the environment or CLI")
            }
            Self::FileOnly { field } => {
                write!(formatter, "{field} can only be set in the settings file")
            }
            Self::Invalid { violation } => write!(formatter, "{violation}"),
        }
    }
}

impl std::error::Error for ConfigError {}
