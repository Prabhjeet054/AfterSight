//! Permission samples. The macOS backend is the production source. Tests use a script.

use std::sync::{Arc, Mutex};

/// Screen Recording and Accessibility as last sampled.
///
/// Both flags are checks. Neither one asks the user for a grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PermissionSnapshot {
    /// `CGPreflightScreenCaptureAccess` was true.
    pub screen_recording: bool,
    /// Accessibility trust was true, with the prompt left off.
    pub accessibility: bool,
}

/// Reads the current grants without showing a prompt.
pub trait PermissionSource: Send + Sync {
    /// The latest sample.
    fn snapshot(&self) -> PermissionSnapshot;
}

/// A source whose sample the test replaces.
#[derive(Clone, Debug)]
pub struct ScriptPermissions {
    current: Arc<Mutex<PermissionSnapshot>>,
}

impl ScriptPermissions {
    /// Starts at `snapshot`.
    #[must_use]
    pub fn new(snapshot: PermissionSnapshot) -> Self {
        Self { current: Arc::new(Mutex::new(snapshot)) }
    }

    /// Replaces the sample the next read returns.
    pub fn set(&self, snapshot: PermissionSnapshot) {
        *lock(&self.current) = snapshot;
    }
}

impl PermissionSource for ScriptPermissions {
    fn snapshot(&self) -> PermissionSnapshot {
        *lock(&self.current)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
