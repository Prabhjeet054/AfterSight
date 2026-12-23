//! `start`, `stop`, and `restart` through launchd.
//!
//! The launch agent is `com.aftersight.daemon` in the user's GUI domain. The
//! desktop app registers it with `SMAppService` from the plist inside
//! `Aftersight.app`; a manual install uses
//! `~/Library/LaunchAgents/com.aftersight.daemon.plist`. Either way the label is
//! the same, so this module kicks a loaded agent first and loads the plist file
//! only when launchd does not know the label. `launchctl` runs from its
//! absolute path with fixed arguments, never through a shell.
//!
//! `stop` boots the agent out until the next login or start. To keep it from
//! starting at login, stop it in the app, which unregisters it.

use std::path::PathBuf;
use std::time::Duration;

use crate::auth;
use crate::exit::{Exit, Failure};
use crate::output::{self, JSON_VERSION};

/// launchd label of the daemon.
pub const LAUNCH_LABEL: &str = "com.aftersight.daemon";
const LAUNCHCTL: &str = "/bin/launchctl";
/// How long start, stop and restart wait for the daemon to answer or go
/// quiet. Longer than launchd's 10 s throttle between starts, and than a
/// first start that opens and migrates the database.
const WAIT: Duration = Duration::from_secs(30);
const NOT_INSTALLED_FIX: &str = "Open the Aftersight app once to install the launch agent, \
                                 or check ~/Library/LaunchAgents/com.aftersight.daemon.plist.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Start,
    Stop,
    Restart,
}

impl Action {
    const fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

pub async fn run(action: Action, json: bool) -> Result<(), Failure> {
    let was_running = answers().await;
    let changed = match action {
        Action::Start if was_running => false,
        Action::Start => {
            start()?;
            true
        }
        Action::Stop if !was_running => false,
        Action::Stop => {
            launchctl(&["bootout", &service_target()])?;
            true
        }
        Action::Restart => {
            restart()?;
            true
        }
    };
    let want_running = action != Action::Stop;
    let running = if changed { wait_for(want_running).await } else { was_running };
    if running != want_running {
        let message = if want_running {
            "launchd accepted the request but the daemon is not answering"
        } else {
            "launchd accepted the request but the daemon is still answering"
        };
        return Err(Failure::new(
            if want_running { Exit::Unavailable } else { Exit::Error },
            message,
        )
        .with_fix("Run `aftersight doctor`, and check Console.app for com.aftersight.daemon."));
    }
    if json {
        return output::json(&output::Service {
            version: JSON_VERSION,
            action: action.name(),
            running,
            changed,
        });
    }
    let message = match (action, changed) {
        (Action::Start, false) => "Aftersight is already running.",
        (Action::Stop, false) => "Aftersight is not running.",
        (Action::Start, true) => "Aftersight started.",
        (Action::Stop, true) => "Aftersight stopped.",
        (Action::Restart, _) => "Aftersight restarted.",
    };
    println!("{message}");
    Ok(())
}

/// Starts the agent: kicks it when launchd has it loaded (the app's
/// `SMAppService` registration, or an earlier bootstrap), else loads the plist.
pub fn start() -> Result<(), Failure> {
    if launchctl(&["kickstart", &service_target()]).is_ok() {
        return Ok(());
    }
    let plist = plist_path()?;
    if !plist.is_file() {
        return Err(Failure::error("the Aftersight launch agent is not installed")
            .with_fix(NOT_INSTALLED_FIX));
    }
    let plist =
        plist.to_str().ok_or_else(|| Failure::error("the launch agent path is not UTF-8"))?;
    // A race with another loader is not an error; kickstart below starts it.
    let _ = launchctl(&["bootstrap", &domain(), plist]);
    launchctl(&["kickstart", &service_target()])
}

/// Kills and relaunches the agent, or loads and starts it when it is not loaded.
pub fn restart() -> Result<(), Failure> {
    if launchctl(&["kickstart", "-k", &service_target()]).is_ok() {
        return Ok(());
    }
    start()
}

/// The daemon answers `GET /v1/ping` on its socket.
pub async fn answers() -> bool {
    match auth::anonymous() {
        Ok(client) => client.ping().await.is_ok(),
        Err(_) => false,
    }
}

async fn wait_for(running: bool) -> bool {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let now = answers().await;
        if now == running || tokio::time::Instant::now() >= deadline {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// `~/Library/LaunchAgents/com.aftersight.daemon.plist`.
pub fn plist_path() -> Result<PathBuf, Failure> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| Failure::error("HOME is not set"))?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LAUNCH_LABEL}.plist")))
}

fn domain() -> String {
    format!("gui/{}", aftersight_api::current_uid())
}

fn service_target() -> String {
    format!("{}/{LAUNCH_LABEL}", domain())
}

/// `/bin/launchctl`. A debug build (tests only) honours `AFTERSIGHT_TEST_LAUNCHCTL`
/// so the end-to-end suite can drive a fake; a release build ignores it.
fn launchctl_program() -> std::ffi::OsString {
    #[cfg(debug_assertions)]
    if let Some(fake) =
        std::env::var_os("AFTERSIGHT_TEST_LAUNCHCTL").filter(|path| !path.is_empty())
    {
        return fake;
    }
    std::ffi::OsString::from(LAUNCHCTL)
}

#[cfg(target_os = "macos")]
fn launchctl(args: &[&str]) -> Result<(), Failure> {
    let status = std::process::Command::new(launchctl_program())
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| Failure::error("launchctl could not be run"))?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::error("launchctl refused the request").with_fix(NOT_INSTALLED_FIX))
    }
}

#[cfg(not(target_os = "macos"))]
fn launchctl(_args: &[&str]) -> Result<(), Failure> {
    let _ = launchctl_program();
    Err(Failure::error("start, stop, and restart need launchd, which is macOS only"))
}

#[cfg(test)]
mod tests {
    use super::{plist_path, service_target, LAUNCH_LABEL};

    #[test]
    fn the_target_is_the_users_gui_domain() {
        let target = service_target();
        assert!(target.starts_with("gui/") && target.ends_with(LAUNCH_LABEL), "{target}");
        if std::env::var_os("HOME").is_some() {
            let plist = plist_path().expect("plist");
            assert!(plist.ends_with("Library/LaunchAgents/com.aftersight.daemon.plist"));
        }
    }
}
