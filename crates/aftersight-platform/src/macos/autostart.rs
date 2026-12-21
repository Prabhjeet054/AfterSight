//! A per-user LaunchAgent: `~/Library/LaunchAgents/<label>.plist`.
//!
//! The desktop app registers the bundled agent with `SMAppService` instead
//! (same label, `apps/desktop/src-tauri/launchd/`); this is the manual and
//! CLI-only install. `launchctl` runs from its absolute path with fixed
//! arguments, never through a shell.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::autostart::{Autostart, AutostartError};

const LAUNCHCTL: &str = "/bin/launchctl";

/// A LaunchAgent for one program.
#[derive(Clone, Debug)]
pub struct LaunchAgent {
    label: String,
    program: PathBuf,
    agents_dir: PathBuf,
    use_launchctl: bool,
}

impl LaunchAgent {
    /// The agent `label` that runs `program` at login, in
    /// `~/Library/LaunchAgents`.
    ///
    /// # Errors
    ///
    /// `HOME` is unset, the label is not reverse-DNS, or `program` is relative.
    pub fn new(label: &str, program: &Path) -> Result<Self, AutostartError> {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or(AutostartError::Invalid("HOME is not set"))?;
        Self::in_dir(label, program, &PathBuf::from(home).join("Library/LaunchAgents"), true)
    }

    /// As [`new`](Self::new) with another agents directory, and `launchctl`
    /// only when `use_launchctl`. For tests.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn in_dir(
        label: &str,
        program: &Path,
        agents_dir: &Path,
        use_launchctl: bool,
    ) -> Result<Self, AutostartError> {
        let label_ok = label.split('.').count() >= 3
            && label.split('.').all(|part| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if !label_ok {
            return Err(AutostartError::Invalid("the label is not a reverse-DNS name"));
        }
        if !program.is_absolute() {
            return Err(AutostartError::Invalid("the program path is not absolute"));
        }
        Ok(Self {
            label: label.to_owned(),
            program: program.to_path_buf(),
            agents_dir: agents_dir.to_path_buf(),
            use_launchctl,
        })
    }

    /// Where the plist goes.
    #[must_use]
    pub fn plist_path(&self) -> PathBuf {
        self.agents_dir.join(format!("{}.plist", self.label))
    }

    /// The plist: run at load, restart after a crash but not after a clean
    /// exit, at most every 30 s, as an interactive process (the bundled agent
    /// uses the same values).
    #[must_use]
    pub fn plist(&self) -> String {
        let program = xml_escape(&self.program.to_string_lossy());
        let label = xml_escape(&self.label);
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n\
             \t<key>Label</key>\n\t<string>{label}</string>\n\
             \t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{program}</string>\n\t</array>\n\
             \t<key>RunAtLoad</key>\n\t<true/>\n\
             \t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n\
             \t<key>ThrottleInterval</key>\n\t<integer>30</integer>\n\
             \t<key>ProcessType</key>\n\t<string>Interactive</string>\n\
             \t<key>LimitLoadToSessionType</key>\n\t<string>Aqua</string>\n\
             </dict>\n</plist>\n"
        )
    }

    fn launchctl(&self, args: &[&str]) -> Result<(), AutostartError> {
        if !self.use_launchctl {
            return Ok(());
        }
        let status = Command::new(LAUNCHCTL)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|_| AutostartError::Manager("launchctl could not be run"))?;
        if status.success() {
            Ok(())
        } else {
            Err(AutostartError::Manager("launchctl refused the request"))
        }
    }

    fn domain() -> String {
        format!("gui/{}", rustix::process::getuid().as_raw())
    }
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

impl Autostart for LaunchAgent {
    fn install(&self) -> Result<(), AutostartError> {
        // launchd refuses a group- or world-writable plist; ~/Library/LaunchAgents
        // itself is created owner-only if missing.
        aftersight_fs::ensure_private_dir(&self.agents_dir)
            .map_err(|_| AutostartError::Io("the LaunchAgents directory could not be created"))?;
        let path = self.plist_path();
        if self.is_installed() {
            // Replace a loaded agent: unload first, ignore "not loaded".
            let _ = self.launchctl(&["bootout", &format!("{}/{}", Self::domain(), self.label)]);
        }
        aftersight_fs::atomic_write(&path, self.plist().as_bytes())
            .map_err(|_| AutostartError::Io("the LaunchAgent could not be written"))?;
        self.launchctl(&["bootstrap", &Self::domain(), &path.to_string_lossy()])
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        let _ = self.launchctl(&["bootout", &format!("{}/{}", Self::domain(), self.label)]);
        match std::fs::remove_file(self.plist_path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(AutostartError::Io("the LaunchAgent could not be removed")),
        }
    }

    fn is_installed(&self) -> bool {
        std::fs::symlink_metadata(self.plist_path()).is_ok_and(|meta| meta.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_escapes_the_path_and_matches_the_bundled_agent() {
        let agent = LaunchAgent::in_dir(
            "com.aftersight.daemon",
            Path::new("/Apps/A & B/aftersightd"),
            Path::new("/nonexistent"),
            false,
        )
        .expect("valid");
        let plist = agent.plist();
        assert!(plist.contains("<string>/Apps/A &amp; B/aftersightd</string>"));
        assert!(plist.contains("<string>com.aftersight.daemon</string>"));
        assert!(plist.contains("<key>ThrottleInterval</key>\n\t<integer>30</integer>"));
        assert!(LaunchAgent::in_dir("daemon", Path::new("/x"), Path::new("/n"), false).is_err());
        assert!(LaunchAgent::in_dir("a.b.c", Path::new("rel/x"), Path::new("/n"), false).is_err());
        assert!(LaunchAgent::in_dir("a.b.c;rm", Path::new("/x"), Path::new("/n"), false).is_err());
    }
}
