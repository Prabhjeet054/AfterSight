//! Settings the API can read and replace. A save failure leaves the previous value.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aftersight_config::Settings;

/// Why a replacement was not stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsStoreError {
    /// [`Settings::validate`] returned at least one violation.
    Invalid,
    /// The file could not be written. Memory was left unchanged.
    Store,
}

/// Current settings. `dir` is `None` in tests that do not touch a config file.
#[derive(Clone)]
pub struct SettingsHandle {
    current: Arc<Mutex<Settings>>,
    dir: Option<Arc<PathBuf>>,
}

impl SettingsHandle {
    /// Memory only.
    #[must_use]
    pub fn memory(settings: Settings) -> Self {
        Self { current: Arc::new(Mutex::new(settings)), dir: None }
    }

    /// Memory plus `settings.toml` under `dir`.
    #[must_use]
    pub fn persisted(settings: Settings, dir: PathBuf) -> Self {
        Self { current: Arc::new(Mutex::new(settings)), dir: Some(Arc::new(dir)) }
    }

    /// Directory holding `settings.toml`, when this handle persists.
    #[must_use]
    pub fn config_dir(&self) -> Option<&std::path::Path> {
        self.dir.as_deref().map(PathBuf::as_path)
    }

    /// A clone of the current settings.
    #[must_use]
    pub fn get(&self) -> Settings {
        self.lock().clone()
    }

    /// Validates, writes the file when this handle has a directory, then stores `next`.
    ///
    /// # Errors
    ///
    /// [`SettingsStoreError::Invalid`] when validation fails.
    /// [`SettingsStoreError::Store`] when the file cannot be written.
    pub fn replace(&self, next: Settings) -> Result<(), SettingsStoreError> {
        if !next.validate().is_empty() {
            return Err(SettingsStoreError::Invalid);
        }
        if let Some(dir) = &self.dir {
            next.save(dir.as_ref()).map_err(|_| SettingsStoreError::Store)?;
        }
        *self.lock() = next;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Settings> {
        self.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
