//! "Delete all data": crypto-shred, remove, exit.
//!
//! Order matters. Capture is held first, so no new frame is sealed. The
//! master key is destroyed next: every database page and every sealed frame
//! is encrypted under keys derived from it, so from this point nothing
//! captured can be read, even if removing a file fails. Then the data and log
//! folders are removed, and the process exits shortly after the answer is
//! sent. launchd starts a fresh daemon, which creates a new key and first-run
//! settings with capture off.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{CaptureControl, DataEraser, DeletedAll, EraseError, PauseGate};
use aftersight_core::{Clock, CoreError, SystemClock};
use aftersight_fs::AppPaths;

/// How long the process waits after answering before it exits.
pub const EXIT_AFTER: Duration = Duration::from_millis(500);

/// Destroys the master key wherever this build keeps it.
pub type KeyDestroyer = Box<dyn Fn() -> Result<(), CoreError> + Send + Sync>;

/// The daemon's erase.
pub struct Eraser {
    paths: AppPaths,
    gate: Arc<PauseGate>,
    destroy_key: KeyDestroyer,
    exit: Box<dyn Fn() + Send + Sync>,
}

impl Eraser {
    /// Erases `paths`, holding `gate` first. `destroy_key` removes the master
    /// key; the process exits [`EXIT_AFTER`] after the erase.
    #[must_use]
    pub fn new(paths: AppPaths, gate: Arc<PauseGate>, destroy_key: KeyDestroyer) -> Self {
        Self {
            paths,
            gate,
            destroy_key,
            exit: Box::new(|| {
                std::thread::spawn(|| {
                    std::thread::sleep(EXIT_AFTER);
                    // No graceful shutdown: flushing the writer would recreate
                    // the files just removed.
                    std::process::exit(0);
                });
            }),
        }
    }

    #[cfg(test)]
    fn without_exit(mut self) -> Self {
        self.exit = Box::new(|| {});
        self
    }

    fn run(&self, remove_models: bool) -> Result<DeletedAll, EraseError> {
        self.gate.pause(None, SystemClock.now_ms());
        (self.destroy_key)().map_err(|_| EraseError::Key)?;
        let models = self.paths.data_dir().join("models");
        let stash = self.paths.data_dir().with_file_name(".aftersight-models-keep");
        let stashed = !remove_models && stash_dir(&models, &stash);
        let data = remove_tree(self.paths.data_dir());
        let logs = remove_tree(self.paths.logs_dir());
        if stashed {
            let _ = std::fs::create_dir_all(self.paths.data_dir());
            let _ = std::fs::rename(&stash, &models);
        }
        tracing::warn!(files_removed = data && logs, "all data deleted; exiting");
        (self.exit)();
        Ok(DeletedAll { key_destroyed: true, files_removed: data && logs, restarting: true })
    }
}

impl DataEraser for Eraser {
    fn erase(&self) -> Pin<Box<dyn Future<Output = Result<DeletedAll, EraseError>> + Send + '_>> {
        Box::pin(async move { self.run(false) })
    }

    fn erase_options(
        &self,
        remove_models: bool,
    ) -> Pin<Box<dyn Future<Output = Result<DeletedAll, EraseError>> + Send + '_>> {
        Box::pin(async move { self.run(remove_models) })
    }
}

/// Moves `models` aside so a data-directory wipe can put it back. Missing is fine.
fn stash_dir(models: &std::path::Path, stash: &std::path::Path) -> bool {
    if !models.is_dir() {
        return false;
    }
    let _ = std::fs::remove_dir_all(stash);
    std::fs::rename(models, stash).is_ok()
}

/// Removes `dir` and everything in it. A missing folder counts as removed.
fn remove_tree(dir: &std::path::Path) -> bool {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use aftersight_api::{CaptureControl, DataEraser, EraseError, PauseGate};
    use aftersight_core::{Clock, CoreError, SystemClock};
    use aftersight_fs::AppPaths;

    use super::Eraser;

    fn paths() -> (tempfile::TempDir, AppPaths) {
        let temp = tempfile::tempdir().expect("temp");
        let paths = AppPaths::from_root(temp.path()).expect("paths");
        paths.prepare().expect("prepare");
        std::fs::write(paths.data_dir().join("aftersight.db"), b"cipher").expect("db");
        std::fs::write(paths.media_dir().join("1.asm"), b"cipher").expect("media");
        std::fs::write(paths.logs_dir().join("daemon.log"), b"log").expect("log");
        (temp, paths)
    }

    #[tokio::test]
    async fn the_key_goes_first_then_every_file() {
        let (_temp, paths) = paths();
        let gate = Arc::new(PauseGate::new());
        let destroyed = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&destroyed);
        let data = paths.data_dir().to_path_buf();
        let eraser = Eraser::new(
            paths.clone(),
            Arc::clone(&gate),
            Box::new(move || {
                assert!(
                    data.join("aftersight.db").exists(),
                    "the key is destroyed before files go"
                );
                seen.store(true, Ordering::SeqCst);
                Ok(())
            }),
        )
        .without_exit();
        let done = eraser.erase().await.expect("erase");
        assert!(done.key_destroyed && done.files_removed && done.restarting);
        assert!(destroyed.load(Ordering::SeqCst));
        assert!(!paths.data_dir().exists() && !paths.logs_dir().exists());
        assert!(gate.status(SystemClock.now_ms()).paused, "capture is held");
    }

    #[tokio::test]
    async fn nothing_is_removed_when_the_key_cannot_be_destroyed() {
        let (_temp, paths) = paths();
        let eraser = Eraser::new(
            paths.clone(),
            Arc::new(PauseGate::new()),
            Box::new(|| Err(CoreError::crypto("keychain refused"))),
        )
        .without_exit();
        assert_eq!(eraser.erase().await, Err(EraseError::Key));
        assert!(paths.data_dir().join("aftersight.db").exists());
        assert!(paths.media_dir().join("1.asm").exists());
    }

    #[tokio::test]
    async fn models_stay_unless_the_box_is_ticked() {
        let (_kept, kept) = paths();
        let models = kept.data_dir().join("models").join("whisper");
        std::fs::create_dir_all(&models).expect("models");
        std::fs::write(models.join("model.bin"), b"weights").expect("model");
        let eraser = Eraser::new(kept.clone(), Arc::new(PauseGate::new()), Box::new(|| Ok(())))
            .without_exit();
        eraser.erase_options(false).await.expect("keep models");
        assert!(kept.data_dir().join("models/whisper/model.bin").is_file());
        assert!(!kept.data_dir().join("aftersight.db").exists());

        let (_again, again) = paths();
        let models = again.data_dir().join("models");
        std::fs::create_dir_all(&models).expect("models");
        std::fs::write(models.join("model.bin"), b"weights").expect("model");
        let eraser = Eraser::new(again.clone(), Arc::new(PauseGate::new()), Box::new(|| Ok(())))
            .without_exit();
        eraser.erase_options(true).await.expect("remove models");
        assert!(!again.data_dir().exists());
    }
}
