//! The passphrase unlock socket (Linux passphrase mode, ADR 0043).
//!
//! # Purpose
//!
//! In passphrase mode the daemon cannot open its master key, and so cannot
//! serve the API (whose tokens derive from that key), until the user types
//! the passphrase. While it waits it listens on `unlock.sock` beside
//! `api.sock`, and only then. `aftersight unlock` and the desktop app send
//! the passphrase there.
//!
//! # Protocol
//!
//! The client connects, writes the passphrase as UTF-8 (at most
//! [`MAX_PASSPHRASE_BYTES`], no terminator required), and shuts down its
//! write half. The daemon answers one line: `unlocked`, `wrong`,
//! `too_short` or `failed`, then closes. A wrong passphrase costs the
//! Argon2id derivation plus [`WRONG_DELAY`] before the next connection is
//! read.
//!
//! # Invariants
//!
//! - Same transport rules as the API socket: directory `0700`, socket
//!   `0600`, and a peer whose uid differs is dropped before a byte is read.
//! - The passphrase is never logged, and the daemon's buffers holding it
//!   are zeroized.
//!
//! # Must never
//!
//! - Take the passphrase from argv or the environment.
//! - Offer to remember the passphrase.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aftersight_platform::{ExposeSecret, SecretString};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

/// The unlock socket's file name, beside the API socket.
pub const UNLOCK_SOCKET_NAME: &str = "unlock.sock";

/// The longest passphrase accepted, in bytes.
pub const MAX_PASSPHRASE_BYTES: usize = 1024;

/// The daemon's pause after a wrong passphrase.
pub const WRONG_DELAY: Duration = Duration::from_secs(1);

/// How long either side waits for the other.
pub const UNLOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// The daemon's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlockReply {
    /// The key is open; the daemon continues to start.
    Unlocked,
    /// The passphrase did not open the key.
    Wrong,
    /// First use: a new passphrase must be at least 12 characters.
    TooShort,
    /// Anything else (unreadable blob, locked memory unavailable, a
    /// passphrase that is not UTF-8 or too long).
    Failed,
}

impl UnlockReply {
    /// The wire word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unlocked => "unlocked",
            Self::Wrong => "wrong",
            Self::TooShort => "too_short",
            Self::Failed => "failed",
        }
    }

    /// Parses a wire word (surrounding whitespace ignored).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Unlocked, Self::Wrong, Self::TooShort, Self::Failed]
            .into_iter()
            .find(|reply| reply.as_str() == text.trim())
    }
}

/// `unlock.sock` beside the API socket `api_socket`.
#[must_use]
pub fn unlock_socket_beside(api_socket: &Path) -> PathBuf {
    api_socket.with_file_name(UNLOCK_SOCKET_NAME)
}

/// Whether this user's data directory already has a passphrase-wrapped
/// key (Linux passphrase mode), so a client knows to ask for a new
/// passphrase twice. `None` when the data directory cannot be resolved;
/// always `Some(false)` on macOS and Windows.
#[must_use]
pub fn passphrase_is_set() -> Option<bool> {
    let paths = aftersight_fs::AppPaths::system().ok()?;
    Some(aftersight_platform::passphrase_key_exists(paths.data_dir()))
}

/// Why the passphrase could not be delivered.
#[derive(Debug)]
pub enum UnlockError {
    /// Nothing listens: the daemon is not waiting for a passphrase.
    NotWaiting,
    /// The socket broke or the daemon did not answer in time.
    Io,
}

impl std::fmt::Display for UnlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotWaiting => "the daemon is not waiting for a passphrase",
            Self::Io => "the daemon did not answer on its unlock socket",
        })
    }
}

impl std::error::Error for UnlockError {}

/// Sends `passphrase` to the daemon waiting on [`UNLOCK_SOCKET_NAME`] in
/// `runtime_dir` (the API socket's directory) and returns its answer.
///
/// # Errors
///
/// [`UnlockError::NotWaiting`] when nothing listens there;
/// [`UnlockError::Io`] when the exchange fails or times out.
pub async fn send_passphrase(
    runtime_dir: &Path,
    passphrase: &SecretString,
) -> Result<UnlockReply, UnlockError> {
    let exchange = async {
        let mut stream = aftersight_platform::ipc(runtime_dir)
            .connect(UNLOCK_SOCKET_NAME)
            .await
            .map_err(|_| UnlockError::NotWaiting)?;
        stream
            .write_all(passphrase.expose_secret().as_bytes())
            .await
            .map_err(|_| UnlockError::Io)?;
        stream.shutdown().await.map_err(|_| UnlockError::Io)?;
        let mut answer = Vec::new();
        (&mut stream).take(64).read_to_end(&mut answer).await.map_err(|_| UnlockError::Io)?;
        std::str::from_utf8(&answer).ok().and_then(UnlockReply::parse).ok_or(UnlockError::Io)
    };
    tokio::time::timeout(UNLOCK_TIMEOUT, exchange).await.map_err(|_| UnlockError::Io)?
}

/// Reads one passphrase from an accepted unlock connection: at most
/// [`MAX_PASSPHRASE_BYTES`] of UTF-8, one trailing newline dropped. `None`
/// for anything else (the caller answers [`UnlockReply::Failed`]).
///
/// # Errors
///
/// The read failed or timed out.
pub async fn read_passphrase<S>(stream: &mut S) -> std::io::Result<Option<SecretString>>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = Zeroizing::new(Vec::with_capacity(MAX_PASSPHRASE_BYTES + 1));
    let limit = u64::try_from(MAX_PASSPHRASE_BYTES + 1).unwrap_or(u64::MAX);
    tokio::time::timeout(UNLOCK_TIMEOUT, stream.take(limit).read_to_end(&mut buffer))
        .await
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    if buffer.len() > MAX_PASSPHRASE_BYTES {
        return Ok(None);
    }
    let text = match std::str::from_utf8(&buffer) {
        Ok(text) => text.strip_suffix('\n').unwrap_or(text),
        Err(_) => return Ok(None),
    };
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(SecretString::from(text.to_owned())))
}

/// Writes the answer line.
///
/// # Errors
///
/// The write failed.
pub async fn write_reply<S>(stream: &mut S, reply: UnlockReply) -> std::io::Result<()>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    stream.write_all(reply.as_str().as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_round_trip_and_unknown_words_are_none() {
        for reply in
            [UnlockReply::Unlocked, UnlockReply::Wrong, UnlockReply::TooShort, UnlockReply::Failed]
        {
            assert_eq!(UnlockReply::parse(&format!("{}\n", reply.as_str())), Some(reply));
        }
        assert_eq!(UnlockReply::parse("ok"), None);
        assert_eq!(
            unlock_socket_beside(Path::new("/run/user/1000/aftersight/api.sock")),
            PathBuf::from("/run/user/1000/aftersight/unlock.sock")
        );
    }

    #[tokio::test]
    async fn a_passphrase_is_read_once_and_bounded() {
        let read = |bytes: Vec<u8>| async move {
            let mut cursor = std::io::Cursor::new(bytes);
            read_passphrase(&mut cursor).await.expect("read")
        };
        let got = read(b"correct horse battery\n".to_vec()).await.expect("some");
        assert_eq!(got.expose_secret(), "correct horse battery");
        assert!(read(Vec::new()).await.is_none(), "empty");
        assert!(read(vec![0xff, 0xfe]).await.is_none(), "not UTF-8");
        assert!(read(vec![b'a'; MAX_PASSPHRASE_BYTES + 1]).await.is_none(), "too long");
        assert!(read(vec![b'a'; MAX_PASSPHRASE_BYTES]).await.is_some(), "the limit itself");
    }

    #[tokio::test]
    async fn the_client_gets_the_servers_answer_and_a_missing_socket_is_not_waiting() {
        let dir = tempfile::tempdir().expect("dir");
        let runtime = dir.path().join("run");
        assert!(matches!(
            send_passphrase(&runtime, &SecretString::from("x".to_owned())).await,
            Err(UnlockError::NotWaiting)
        ));
        let listener = aftersight_platform::ipc(&runtime).bind(UNLOCK_SOCKET_NAME).expect("bind");
        let server = tokio::spawn(async move {
            let mut stream = listener.accept().await.expect("accept");
            let got = read_passphrase(&mut stream).await.expect("read").expect("some");
            let reply = if got.expose_secret() == "right one here" {
                UnlockReply::Unlocked
            } else {
                UnlockReply::Wrong
            };
            write_reply(&mut stream, reply).await.expect("reply");
        });
        let reply = send_passphrase(&runtime, &SecretString::from("right one here".to_owned()))
            .await
            .expect("answer");
        assert_eq!(reply, UnlockReply::Unlocked);
        server.await.expect("server");
    }
}
