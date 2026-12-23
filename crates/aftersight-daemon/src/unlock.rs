//! Linux passphrase mode: waits on `unlock.sock` for the passphrase.
//!
//! # Purpose
//!
//! The daemon cannot open its key, and so cannot serve the API, until the
//! user types the passphrase (ADR 0043). This listens on `unlock.sock`
//! (protocol in `aftersight_api::unlock`) until a passphrase opens the
//! wrapped key, then removes the socket.
//!
//! # Invariants
//!
//! - The socket is bound through the platform IPC layer: `0600` in a `0700`
//!   directory, and a peer of another uid is dropped before a byte is read.
//! - One attempt at a time; a wrong passphrase waits `WRONG_DELAY` before
//!   the next connection is read.
//! - The passphrase lives only in a `secrecy` box; it is never logged.
//!
//! # Must never
//!
//! - Store or remember the passphrase.
//! - Create a key here: unlocking only makes the store usable; the caller's
//!   fail-closed `master_key` decides whether a key may be created.

use std::path::Path;
use std::time::Instant;

use aftersight_api::{read_passphrase, write_reply, UnlockReply, UNLOCK_SOCKET_NAME, WRONG_DELAY};
use aftersight_core::CoreError;
use aftersight_platform::{KeyStoreError, PassphraseKeyStore, SHORT_PASSPHRASE, WRONG_PASSPHRASE};

/// The longest one unlock attempt (Argon2id derivation) may take.
const ATTEMPT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// Serves `unlock.sock` in `runtime_dir` until a passphrase unlocks `store`.
///
/// # Errors
///
/// The socket could not be bound.
pub(crate) async fn wait_for_passphrase(
    runtime_dir: &Path,
    store: &PassphraseKeyStore,
) -> Result<(), CoreError> {
    let listener = aftersight_platform::ipc(runtime_dir)
        .bind(UNLOCK_SOCKET_NAME)
        .map_err(|_| CoreError::io("the unlock socket could not be bound"))?;
    let _remove = RemoveOnDrop(runtime_dir.join(UNLOCK_SOCKET_NAME));
    tracing::warn!(
        "passphrase mode: waiting for the passphrase; run `aftersight unlock` or open the app"
    );
    loop {
        let Ok(mut stream) = listener.accept().await else { continue };
        // SO_PEERCRED (Linux): who asked, for the log. Never the passphrase.
        if let Ok(peer) = aftersight_platform::ipc(runtime_dir).peer_identity(&stream) {
            tracing::info!(
                peer_user = ?peer.user,
                peer_pid = ?peer.pid,
                peer_exe = ?peer.exe_path,
                "unlock connection"
            );
        } else {
            tracing::info!("unlock connection; the peer was not reported");
        }
        let reply = match read_passphrase(&mut stream).await {
            Ok(Some(passphrase)) => {
                let worker = store.clone();
                tokio::task::spawn_blocking(move || {
                    worker.unlock(&passphrase, Instant::now() + ATTEMPT_DEADLINE)
                })
                .await
                .map_or(UnlockReply::Failed, |result| reply_for(&result))
            }
            Ok(None) => UnlockReply::Failed,
            Err(_) => continue,
        };
        let _ = write_reply(&mut stream, reply).await;
        match reply {
            UnlockReply::Unlocked => {
                tracing::info!("passphrase accepted");
                return Ok(());
            }
            UnlockReply::Wrong => {
                tracing::warn!("a wrong passphrase was entered");
                tokio::time::sleep(WRONG_DELAY).await;
            }
            UnlockReply::TooShort | UnlockReply::Failed => {}
        }
    }
}

/// The wire answer for an unlock result.
fn reply_for(result: &Result<(), KeyStoreError>) -> UnlockReply {
    match result {
        Ok(()) => UnlockReply::Unlocked,
        Err(KeyStoreError::Backend(why)) if *why == WRONG_PASSPHRASE => UnlockReply::Wrong,
        Err(KeyStoreError::Backend(why)) if *why == SHORT_PASSPHRASE => UnlockReply::TooShort,
        Err(_) => UnlockReply::Failed,
    }
}

struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|meta| !meta.is_dir()) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aftersight_api::send_passphrase;
    use aftersight_platform::{ExposeSecret, KeyStore, SecretString};

    use super::*;

    fn secret(text: &str) -> SecretString {
        SecretString::from(text.to_owned())
    }

    #[test]
    fn store_errors_map_to_the_wire_words() {
        let backend = |why| Err(KeyStoreError::Backend(why));
        assert_eq!(reply_for(&Ok(())), UnlockReply::Unlocked);
        assert_eq!(
            reply_for(&backend("the passphrase did not unlock the master key")),
            UnlockReply::Wrong
        );
        assert_eq!(
            reply_for(&backend("the passphrase must be at least 12 characters")),
            UnlockReply::TooShort
        );
        assert_eq!(reply_for(&Err(KeyStoreError::Locked)), UnlockReply::Failed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_socket_takes_a_passphrase_sets_it_once_and_then_goes_away() {
        let root = tempfile::tempdir().expect("dir");
        let data = root.path().join("data");
        let runtime = root.path().join("run");
        let store = PassphraseKeyStore::new(&data);
        let socket = runtime.join(UNLOCK_SOCKET_NAME);

        // First use: too short is refused, then a long one sets it.
        let waiting = {
            let (runtime, store) = (runtime.clone(), store.clone());
            tokio::spawn(async move { wait_for_passphrase(&runtime, &store).await })
        };
        while !socket.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mode = std::fs::metadata(&socket).expect("socket").permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);
        assert_eq!(
            send_passphrase(&runtime, &secret("short")).await.expect("answer"),
            UnlockReply::TooShort
        );
        assert_eq!(
            send_passphrase(&runtime, &secret("a long first passphrase")).await.expect("answer"),
            UnlockReply::Unlocked
        );
        waiting.await.expect("join").expect("unlocked");
        assert!(!socket.exists(), "the socket is removed once unlocked");
        let created = store
            .load_or_create_master(Instant::now() + ATTEMPT_DEADLINE)
            .expect("the caller creates the key");

        // A restart: a wrong passphrase stays locked, the right one opens it.
        let again = PassphraseKeyStore::new(&data);
        let waiting = {
            let (runtime, store) = (runtime.clone(), again.clone());
            tokio::spawn(async move { wait_for_passphrase(&runtime, &store).await })
        };
        while !socket.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            send_passphrase(&runtime, &secret("not the passphrase")).await.expect("answer"),
            UnlockReply::Wrong
        );
        assert!(!again.is_unlocked());
        assert_eq!(
            send_passphrase(&runtime, &secret("a long first passphrase")).await.expect("answer"),
            UnlockReply::Unlocked
        );
        waiting.await.expect("join").expect("unlocked");
        let loaded =
            Arc::new(again).load_master(Instant::now() + ATTEMPT_DEADLINE).expect("same key");
        assert_eq!(loaded.expose_secret(), created.expose_secret());
    }
}
