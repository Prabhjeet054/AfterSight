//! Start the daemon at login: the `Autostart` trait.
//!
//! Per-user only: a LaunchAgent (macOS), an HKCU `Run` key or a logon task
//! (Windows), a systemd `--user` unit plus XDG autostart (Linux). Never a
//! system service, never root.

/// How the login item is registered.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AutostartMethod {
    /// This OS's usual per-user item: a LaunchAgent (macOS), the HKCU `Run`
    /// key (Windows), a systemd user unit plus XDG autostart (Linux).
    #[default]
    LoginItem,
    /// A Task Scheduler logon task for the current user (Windows only;
    /// elsewhere `Unsupported`). Never a service, never SYSTEM.
    LogonTask,
}

/// An autostart failure. Messages contain no path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AutostartError {
    /// The login item file could not be written or removed.
    Io(&'static str),
    /// The OS service manager refused (`launchctl`, `schtasks`, `systemctl`).
    Manager(&'static str),
    /// The program path or label is not acceptable.
    Invalid(&'static str),
    /// This OS has no implementation yet.
    Unsupported(&'static str),
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(what)
            | Self::Manager(what)
            | Self::Invalid(what)
            | Self::Unsupported(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for AutostartError {}

/// Installs and removes the per-user login item.
pub trait Autostart: Send + Sync {
    /// Installs the login item and asks the service manager to load it.
    /// Installing again replaces the item.
    ///
    /// # Errors
    ///
    /// The item could not be written or loaded.
    fn install(&self) -> Result<(), AutostartError>;

    /// Unloads and removes the login item. Removing nothing is success.
    ///
    /// # Errors
    ///
    /// The item could not be removed.
    fn uninstall(&self) -> Result<(), AutostartError>;

    /// True when the login item is installed.
    fn is_installed(&self) -> bool;
}
