//! Why the daemon's last start failed, for `aftersight doctor` when nothing answers.
//!
//! The daemon writes `<runtime dir>/start-failure.json` (mode 0600, atomic) when
//! it cannot start, and removes it once the API is serving. The record holds a
//! kind, a time, and for settings the loader's one-line message. It never holds
//! a key, a token, captured text, or a path.

use serde::{Deserialize, Serialize};

/// File name inside the runtime directory.
pub const START_FAILURE_FILE: &str = "start-failure.json";
/// Longest `detail` kept.
pub const MAX_START_DETAIL: usize = 512;
const MAX_FILE: u64 = 4_096;

/// What stopped the start.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartFailureKind {
    /// `settings.toml` did not parse or failed validation.
    Settings,
    /// The keychain did not return the master key.
    Keychain,
    /// There is no key store to keep the master key in (Linux: no Secret
    /// Service on the session bus, and passphrase mode is not chosen). No
    /// key was created.
    NoKeyStore,
    /// Neither `secrets.db` nor the capture database opens with the master key.
    KeyMismatch,
    /// The keystore holds no master key but the data directory holds
    /// encrypted data. No new key was created (P2-04).
    KeyMissing,
    /// A master key is stored but cannot be unwrapped on this machine
    /// (Windows: the TPM was cleared or reset, or the data folder came from
    /// another PC). No new key was created and nothing fell back to DPAPI (P2-05).
    KeyUnavailable,
    /// `secrets.db` opens but the capture database does not: another key, or damage.
    DatabaseKey,
    /// The capture database is in use, from a newer build, or otherwise refused.
    Database,
    /// `secrets.db` could not be opened for another reason.
    Secrets,
    /// Anything else, such as the socket.
    Other,
}

/// The record on disk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartFailure {
    /// Always 1.
    pub version: u32,
    /// What failed.
    pub kind: StartFailureKind,
    /// Unix milliseconds.
    pub at: i64,
    /// One line from the settings loader. `None` for other kinds.
    pub detail: Option<String>,
}

impl StartFailure {
    /// A record for `kind` at `at`. `detail` is cut to one line of [`MAX_START_DETAIL`] bytes.
    #[must_use]
    pub fn new(kind: StartFailureKind, at: i64, detail: Option<&str>) -> Self {
        let detail = detail.map(|text| {
            let line: String =
                text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
            let mut end = line.len().min(MAX_START_DETAIL);
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line[..end].to_owned()
        });
        Self { version: 1, kind, at, detail }
    }

    /// One sentence on what happened.
    #[must_use]
    pub fn summary(&self) -> String {
        let base = match self.kind {
            StartFailureKind::Settings => "The last start failed: settings.toml is invalid",
            StartFailureKind::Keychain => {
                "The last start failed: the master key could not be read from the key store \
                 (the login keychain on macOS, the Secret Service keyring on Linux); it is \
                 locked or access was refused"
            }
            StartFailureKind::NoKeyStore => {
                "The last start failed: there is no Secret Service in this session (no keyring \
                 such as GNOME Keyring or KWallet is running), so the master key has nowhere to \
                 be kept; no key was created"
            }
            StartFailureKind::KeyMismatch => {
                "The last start failed: the master key in the keychain opens neither secrets.db \
                 nor the capture database, so the keychain item was replaced"
            }
            StartFailureKind::KeyMissing => {
                "The last start failed: the master key is missing from the keystore and the data \
                 directory already holds encrypted data, so no new key was created"
            }
            StartFailureKind::KeyUnavailable => {
                "The last start failed: the master key is stored but this machine can no longer \
                 unwrap it (the TPM was cleared or reset, or the data came from another PC), so \
                 no new key was created"
            }
            StartFailureKind::DatabaseKey => {
                "The last start failed: the capture database does not open with the key in the \
                 keychain. It was encrypted with a different key, or it is damaged"
            }
            StartFailureKind::Database => {
                "The last start failed: the capture database could not be opened"
            }
            StartFailureKind::Secrets => "The last start failed: secrets.db could not be opened",
            StartFailureKind::Other => "The last start failed",
        };
        match &self.detail {
            Some(detail) => format!("{base} ({detail})."),
            None => format!("{base}."),
        }
    }

    /// What to do. Never suggests deleting data.
    #[must_use]
    pub const fn fix(&self) -> &'static str {
        match self.kind {
            StartFailureKind::Settings => {
                "Correct the key or value named above in settings.toml in the Aftersight config \
                 directory (unknown keys are refused, not ignored), then run `aftersight start`."
            }
            StartFailureKind::Keychain => {
                "macOS: unlock the login keychain and allow Aftersight to read the item \
                 com.aftersight.master, then run `aftersight start`. Linux: unlock the login \
                 keyring (the prompt the daemon asked for, or Passwords and Keys / KWallet \
                 Manager); a waiting daemon continues by itself, with no new key."
            }
            StartFailureKind::NoKeyStore => {
                "Start a Secret Service (GNOME Keyring, KWallet or KeePassXC with its Secret \
                 Service on) and run `aftersight restart`; or set `keystore = \"passphrase\"` \
                 under `[platform.linux]` in settings.toml, run `aftersight restart`, then \
                 `aftersight unlock`."
            }
            StartFailureKind::KeyMismatch => {
                "Restore the original com.aftersight.master item to the login keychain from a \
                 backup, then run `aftersight start`. Nothing was deleted; do not delete the data \
                 directory, it cannot be read without that key."
            }
            StartFailureKind::KeyMissing => {
                "Nothing was deleted. Restore the master key item (on macOS, com.aftersight.master \
                 in the login keychain, from a keychain or Time Machine backup), then run \
                 `aftersight start`. A new key cannot read the existing data. To start over \
                 instead, move the data directory aside (keep it) and run `aftersight start`."
            }
            StartFailureKind::KeyUnavailable => {
                "Nothing was deleted. A TPM-wrapped key works only on the PC and TPM that created \
                 it: if the data folder was copied here, run Aftersight on the original PC. A \
                 cleared TPM cannot be undone, and the existing data cannot be read again. To \
                 start over, move the data directory aside (keep it, in case the original TPM \
                 comes back) and run `aftersight start`."
            }
            StartFailureKind::DatabaseKey => {
                "Nothing was deleted. If capture.db came from another Mac or a backup, restore the \
                 keychain item com.aftersight.master that belongs to it. Otherwise move capture.db \
                 aside (keep it) and run `aftersight start` to begin a new database."
            }
            StartFailureKind::Database => {
                "Make sure no other aftersightd is running, then run `aftersight start`. If it \
                 still fails, copy the data directory somewhere safe before changing anything."
            }
            StartFailureKind::Secrets => {
                "Check that secrets.db in the data directory is yours and mode 0600, then run \
                 `aftersight start`."
            }
            StartFailureKind::Other => {
                "Run `aftersight start` and check Console.app for aftersightd."
            }
        }
    }
}

/// Reads the record in `runtime_dir`. A missing, oversized, symlinked, or
/// malformed file is `None`.
#[must_use]
pub fn read_start_failure(runtime_dir: &std::path::Path) -> Option<StartFailure> {
    let path = runtime_dir.join(START_FAILURE_FILE);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::{read_start_failure, StartFailure, StartFailureKind, START_FAILURE_FILE};

    #[test]
    fn records_round_trip_and_detail_is_one_bounded_line() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(read_start_failure(dir.path()), None);
        let long = format!("line one\nline two {}", "é".repeat(400));
        let record = StartFailure::new(StartFailureKind::Settings, 5, Some(&long));
        let detail = record.detail.clone().expect("detail");
        assert!(detail.len() <= 512 && !detail.contains('\n'));
        std::fs::write(
            dir.path().join(START_FAILURE_FILE),
            serde_json::to_vec(&record).expect("json"),
        )
        .expect("write");
        assert_eq!(read_start_failure(dir.path()), Some(record));
        std::fs::write(dir.path().join(START_FAILURE_FILE), b"{\"version\":1}").expect("write");
        assert_eq!(read_start_failure(dir.path()), None);
        for kind in [
            StartFailureKind::Settings,
            StartFailureKind::Keychain,
            StartFailureKind::NoKeyStore,
            StartFailureKind::KeyMismatch,
            StartFailureKind::KeyMissing,
            StartFailureKind::KeyUnavailable,
            StartFailureKind::DatabaseKey,
            StartFailureKind::Database,
            StartFailureKind::Secrets,
            StartFailureKind::Other,
        ] {
            let fix = StartFailure::new(kind, 0, None).fix();
            assert!(
                !fix.to_lowercase().contains("rm ") && !fix.contains("delete the database"),
                "{fix}"
            );
        }
    }
}
