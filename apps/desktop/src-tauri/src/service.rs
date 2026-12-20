//! aftersightd as a per-user `LaunchAgent` registered with `SMAppService`.
//!
//! The agent's plist ships inside the app bundle at
//! `Contents/Library/LaunchAgents/com.aftersight.daemon.plist`, with
//! `BundleProgram` pointing at `Contents/MacOS/aftersightd`, `KeepAlive`, and
//! `ThrottleInterval` 30. Registering starts the daemon and keeps it running
//! after the app quits; unregistering stops it. macOS may ask the user to
//! approve it in System Settings > General > Login Items.

use serde::Serialize;

use crate::error::CommandError;

/// launchd label and plist name of the agent. The CLI uses the same label.
pub const LABEL: &str = "com.aftersight.daemon";

/// What `SMAppService` reports for the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceStatus {
    /// Not registered: the daemon does not start at login.
    NotRegistered,
    /// Registered and allowed to run.
    Enabled,
    /// Registered, waiting for the user to allow it in Login Items.
    RequiresApproval,
    /// The plist is not in this bundle (a development build).
    NotFound,
}

/// The agent's current status.
#[must_use]
pub fn status() -> ServiceStatus {
    mac::status()
}

/// Registers the agent, which starts the daemon now and at every login.
///
/// # Errors
///
/// [`CommandError::service`] when macOS refuses.
pub fn start() -> Result<ServiceStatus, CommandError> {
    match status() {
        ServiceStatus::Enabled => restart().map(|()| ServiceStatus::Enabled),
        // macOS reports `NotFound` for a bundled agent that was never
        // registered, as well as for one that is missing. Registering tells
        // the two apart: it succeeds for the first and fails for the second.
        ServiceStatus::NotFound => {
            mac::register().map_err(|code| {
                CommandError::service(&format!(
                    "macOS could not find the background service in this app (error {code}). \
                     Move Aftersight to the Applications folder and open it again."
                ))
            })?;
            Ok(status())
        }
        ServiceStatus::NotRegistered | ServiceStatus::RequiresApproval => {
            mac::register().map_err(|code| {
                CommandError::service(&format!("macOS did not register the daemon (error {code})"))
            })?;
            Ok(status())
        }
    }
}

/// Unregisters the agent, which stops the daemon until it is started again.
///
/// # Errors
///
/// [`CommandError::service`] when macOS refuses.
pub fn stop() -> Result<ServiceStatus, CommandError> {
    if matches!(status(), ServiceStatus::NotRegistered | ServiceStatus::NotFound) {
        return Ok(status());
    }
    mac::unregister().map_err(|code| {
        CommandError::service(&format!("macOS did not unregister the daemon (error {code})"))
    })?;
    Ok(status())
}

/// Restarts the running daemon so it reads settings that apply only at start.
///
/// # Errors
///
/// [`CommandError::service`] when launchd refuses.
pub fn restart() -> Result<(), CommandError> {
    let target = format!("gui/{}/{LABEL}", rustix::process::getuid().as_raw());
    let status = std::process::Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &target])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| CommandError::service("launchctl could not be run"))?;
    if status.success() {
        Ok(())
    } else {
        Err(CommandError::service("launchd did not restart the daemon; is it installed?"))
    }
}

/// Opens System Settings > General > Login Items.
pub fn open_login_items() {
    mac::open_login_items();
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod mac {
    //! The only unsafe code in the app: Objective-C calls into
    //! `ServiceManagement`. Each takes no pointers from us beyond a retained
    //! `NSString`, and `SMAppService` is documented as callable from any thread.

    use objc2::rc::Retained;
    use objc2_foundation::NSString;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    use super::{ServiceStatus, LABEL};

    fn service() -> Retained<SMAppService> {
        let name = NSString::from_str(&format!("{LABEL}.plist"));
        // SAFETY: `name` is a valid NSString that outlives the call.
        unsafe { SMAppService::agentServiceWithPlistName(&name) }
    }

    pub fn status() -> ServiceStatus {
        // SAFETY: a plain property read on a retained object.
        let status = unsafe { service().status() };
        match status {
            SMAppServiceStatus::Enabled => ServiceStatus::Enabled,
            SMAppServiceStatus::RequiresApproval => ServiceStatus::RequiresApproval,
            SMAppServiceStatus::NotFound => ServiceStatus::NotFound,
            _ => ServiceStatus::NotRegistered,
        }
    }

    pub fn register() -> Result<(), isize> {
        // SAFETY: no arguments; the error out-pointer is managed by objc2.
        unsafe { service().registerAndReturnError() }.map_err(|error| error.code())
    }

    pub fn unregister() -> Result<(), isize> {
        // SAFETY: as `register`.
        unsafe { service().unregisterAndReturnError() }.map_err(|error| error.code())
    }

    pub fn open_login_items() {
        // SAFETY: a class method with no arguments.
        unsafe { SMAppService::openSystemSettingsLoginItems() };
    }
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use super::ServiceStatus;

    pub fn status() -> ServiceStatus {
        ServiceStatus::NotFound
    }

    pub fn register() -> Result<(), isize> {
        Err(-1)
    }

    pub fn unregister() -> Result<(), isize> {
        Err(-1)
    }

    pub fn open_login_items() {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_bundled_plist_keeps_the_daemon_alive_with_a_30_second_throttle() {
        let plist = include_str!("../launchd/com.aftersight.daemon.plist");
        assert!(plist.contains("<key>Label</key>\n\t<string>com.aftersight.daemon</string>"));
        assert!(plist
            .contains("<key>BundleProgram</key>\n\t<string>Contents/MacOS/aftersightd</string>"));
        assert!(plist.contains("<key>KeepAlive</key>\n\t<true/>"));
        assert!(plist.contains("<key>ThrottleInterval</key>\n\t<integer>30</integer>"));
        assert!(!plist.contains("EnvironmentVariables"), "no secrets or settings in the plist");
    }
}
