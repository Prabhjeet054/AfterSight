//! Login items on Linux: a `systemd --user` unit for the daemon (preferred),
//! and an XDG autostart entry for the tray app.
//!
//! # The unit (`~/.config/systemd/user/<label>.service`)
//!
//! Started with the graphical session (`WantedBy=graphical-session.target`,
//! so the display and PipeWire environment the desktop imports into the user
//! manager is there), restarted after a crash at most every 30 s, and
//! sandboxed with directives that leave capture working:
//!
//! | Directive | Why it is safe for capture |
//! |---|---|
//! | `NoNewPrivileges=yes` | The daemon never needs setuid helpers. |
//! | `ProtectSystem=strict` + `ReadWritePaths=<data dir>` | Everything else is read-only; the data directory (settings, database, media, logs, models) stays writable. |
//! | `RuntimeDirectory=aftersight` (`0700`), `RuntimeDirectoryPreserve=yes` | systemd creates `$XDG_RUNTIME_DIR/aftersight` writable for the API socket. It is kept after a stop, so the start-failure record `aftersight doctor` reads survives a failed start (the folder still goes at logout). The PipeWire, Wayland and D-Bus sockets beside it stay reachable (read-only mounts still allow `connect`). |
//! | `PrivateTmp=yes` | The daemon uses no shared `/tmp`. |
//! | `BindReadOnlyPaths=-/tmp/.X11-unix` | The one shared `/tmp` path capture needs: the X server's sockets, for the X11 backend (ADR 0045). Read-only (`connect` still works); skipped when absent (a Wayland session without Xwayland). Not every X server also listens on the abstract socket. |
//! | `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK` | Unix sockets (API, D-Bus, PipeWire, Wayland), loopback TCP (optional API port, Ollama), netlink (interface and route changes). |
//! | `LockPersonality=yes` | No `personality(2)` changes. |
//! | `MemoryDenyWriteExecute=yes` | Unless [`SystemdUnit::allow_jit`]: builds with GPU inference (`vulkan`) load Mesa drivers, whose software fallback (lavapipe, llvmpipe) JIT-compiles CPU code and crashes under this. |
//! | `UMask=0077` | New files are owner-only. |
//! | `RestrictSUIDSGID`, `RestrictNamespaces`, `SystemCallArchitectures=native` | The daemon makes no set-id files, creates no namespaces, and runs native code only. |
//! | `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectClock` | Capture loads no modules, reads no kernel log, sets no clock. |
//! | `KeyringMode=private`, `CapabilityBoundingSet=` | The master key lives in the Secret Service or locked memory, never the kernel keyring; a user service has no capabilities to keep. |
//!
//! Left out on purpose, because they break capture or inference on real
//! desktops: `PrivateDevices` (hides `/dev/dri`, the GPU), `RestrictRealtime`
//! (PipeWire clients ask RTKit for real-time audio threads),
//! `SystemCallFilter` (GPU drivers and ONNX Runtime use calls outside
//! `@system-service`), `PrivateNetwork` (loopback Ollama), `ProtectHome`
//! (adds nothing to `ProtectSystem=strict`, which already makes `/home`
//! read-only outside the data directory). `ProtectKernelTunables`,
//! `ProtectControlGroups` and `ProtectHostname` are left out too: a user
//! manager that cannot remount `/proc/sys`, the cgroup tree or create a UTS
//! namespace (containers, some hardened kernels) refuses to start the unit
//! at all, and a daemon that never starts captures nothing. The measured
//! exposure is in ADR 0043.
//!
//! In a user manager the filesystem directives imply `PrivateUsers=yes`,
//! which needs unprivileged user namespaces; where the kernel disables them
//! the unit fails to start and `systemctl --user status` says why
//! (documented in PLATFORM_SUPPORT.md).
//!
//! `systemctl` runs from its absolute path with fixed arguments, never
//! through a shell: `daemon-reload` and `enable` on install (the unit starts
//! at the next login, never a second daemon now), `disable` on uninstall.
//!
//! # The tray app (`~/.config/autostart/<name>.desktop`)
//!
//! Window managers that never reach `graphical-session.target` still run
//! XDG autostart entries; the tray app starts the daemon unit from there.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::autostart::{Autostart, AutostartError};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

/// A `systemd --user` unit for one program.
#[derive(Clone, Debug)]
pub struct SystemdUnit {
    label: String,
    program: PathBuf,
    unit_dir: PathBuf,
    data_dir: PathBuf,
    use_systemctl: bool,
    allow_jit: bool,
}

/// `$XDG_CONFIG_HOME` when absolute, else `~/.config`.
fn config_home() -> Result<PathBuf, AutostartError> {
    if let Some(config) =
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
    {
        return Ok(config);
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or(AutostartError::Invalid("HOME is not set"))?;
    Ok(PathBuf::from(home).join(".config"))
}

fn valid_label(label: &str) -> bool {
    label.split('.').count() >= 3
        && label.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_path(path: &Path) -> Result<&str, AutostartError> {
    if !path.is_absolute() {
        return Err(AutostartError::Invalid("the program path is not absolute"));
    }
    let text = path.to_str().ok_or(AutostartError::Invalid("the program path is not UTF-8"))?;
    if text.chars().any(char::is_control) {
        return Err(AutostartError::Invalid("the program path has a control character"));
    }
    Ok(text)
}

/// A path for `ExecStart=` / `ReadWritePaths=`: double-quoted, with `\` and
/// `"` escaped, `%` (specifiers) doubled and `$` (variables) doubled.
pub(crate) fn systemd_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// A path for a desktop entry's `Exec=`: double-quoted with `"`, `` ` ``,
/// `$` and `\` backslash-escaped, then the string escape of the whole value
/// (every `\` doubled), and `%` doubled (field codes).
pub(crate) fn desktop_exec_quote(text: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in text.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\").replace('%', "%%")
}

/// Writes `bytes` to `path` (mode `0644`) through a new temporary file and a
/// rename, creating missing parents `0700`. Existing parents are left as
/// they are (they belong to the desktop, not to Aftersight).
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), AutostartError> {
    let parent = path.parent().ok_or(AutostartError::Io("the file has no directory"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|_| AutostartError::Io("the directory could not be created"))?;
    if std::fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(AutostartError::Io("the directory is a symlink"));
    }
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|name| name.to_str()).unwrap_or("item"),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        // `create_new` is O_EXCL: an existing name, symlink included, fails.
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(AutostartError::Io("the file could not be written"));
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), AutostartError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(AutostartError::Io("the file could not be removed")),
    }
}

impl SystemdUnit {
    /// The unit `<label>.service` in `~/.config/systemd/user` (or
    /// `$XDG_CONFIG_HOME/systemd/user`), writable data in this user's
    /// Aftersight data directory.
    ///
    /// # Errors
    ///
    /// `HOME` is unset, the label is not reverse-DNS, or `program` is not an
    /// absolute UTF-8 path.
    pub fn new(label: &str, program: &Path) -> Result<Self, AutostartError> {
        let data_dir = aftersight_fs::AppPaths::system()
            .map_err(|_| AutostartError::Invalid("the data directory could not be resolved"))?
            .data_dir()
            .to_path_buf();
        Self::in_dirs(label, program, &config_home()?.join("systemd").join("user"), &data_dir, true)
    }

    /// As [`new`](Self::new) with other directories, and `systemctl` only
    /// when `use_systemctl`. For tests.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn in_dirs(
        label: &str,
        program: &Path,
        unit_dir: &Path,
        data_dir: &Path,
        use_systemctl: bool,
    ) -> Result<Self, AutostartError> {
        if !valid_label(label) {
            return Err(AutostartError::Invalid("the label is not a reverse-DNS name"));
        }
        valid_path(program)?;
        valid_path(data_dir)
            .map_err(|_| AutostartError::Invalid("the data directory path is not usable"))?;
        Ok(Self {
            label: label.to_owned(),
            program: program.to_path_buf(),
            unit_dir: unit_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            use_systemctl,
            allow_jit: false,
        })
    }

    /// Leaves out `MemoryDenyWriteExecute=yes`: for builds that load GPU
    /// drivers which JIT-compile CPU code (the `vulkan` feature).
    #[must_use]
    pub fn allow_jit(mut self, allow: bool) -> Self {
        self.allow_jit = allow;
        self
    }

    /// The unit's file name.
    #[must_use]
    pub fn unit_name(&self) -> String {
        format!("{}.service", self.label)
    }

    /// Where the unit goes.
    #[must_use]
    pub fn unit_path(&self) -> PathBuf {
        self.unit_dir.join(self.unit_name())
    }

    /// The unit file.
    #[must_use]
    pub fn unit(&self) -> String {
        let program = systemd_quote(&self.program.to_string_lossy());
        let data = systemd_quote(&self.data_dir.to_string_lossy());
        let mdwe = if self.allow_jit {
            "# GPU drivers in this build JIT-compile CPU code (lavapipe/llvmpipe):\n\
             MemoryDenyWriteExecute=no\n"
        } else {
            "MemoryDenyWriteExecute=yes\n"
        };
        format!(
            "# Written by Aftersight. Hardening: ADR 0043 \"As built\".\n\
             [Unit]\n\
             Description=Aftersight daemon\n\
             PartOf=graphical-session.target\n\
             After=graphical-session.target\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart={program}\n\
             Restart=on-failure\n\
             RestartSec=30\n\
             UMask=0077\n\
             RuntimeDirectory=aftersight\n\
             RuntimeDirectoryMode=0700\n\
             RuntimeDirectoryPreserve=yes\n\
             NoNewPrivileges=yes\n\
             ProtectSystem=strict\n\
             ReadWritePaths={data}\n\
             PrivateTmp=yes\n\
             BindReadOnlyPaths=-/tmp/.X11-unix\n\
             RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK\n\
             LockPersonality=yes\n\
             RestrictSUIDSGID=yes\n\
             RestrictNamespaces=yes\n\
             SystemCallArchitectures=native\n\
             ProtectKernelModules=yes\n\
             ProtectKernelLogs=yes\n\
             ProtectClock=yes\n\
             KeyringMode=private\n\
             CapabilityBoundingSet=\n\
             {mdwe}\
             \n\
             [Install]\n\
             WantedBy=graphical-session.target\n"
        )
    }

    fn systemctl(&self, args: &[&str]) -> Result<(), AutostartError> {
        if !self.use_systemctl {
            return Ok(());
        }
        let status = Command::new(SYSTEMCTL)
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| AutostartError::Manager("systemctl could not be run"))?;
        if status.success() {
            Ok(())
        } else {
            Err(AutostartError::Manager("systemctl refused the request"))
        }
    }
}

impl Autostart for SystemdUnit {
    fn install(&self) -> Result<(), AutostartError> {
        // ReadWritePaths= needs the directory to exist when the unit starts.
        aftersight_fs::ensure_private_dir(&self.data_dir)
            .map_err(|_| AutostartError::Io("the data directory could not be created"))?;
        write_file(&self.unit_path(), self.unit().as_bytes())?;
        self.systemctl(&["daemon-reload"])?;
        self.systemctl(&["enable", &self.unit_name()])
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        if self.is_installed() {
            let _ = self.systemctl(&["disable", &self.unit_name()]);
        }
        remove_file(&self.unit_path())?;
        let _ = self.systemctl(&["daemon-reload"]);
        Ok(())
    }

    fn is_installed(&self) -> bool {
        std::fs::symlink_metadata(self.unit_path()).is_ok_and(|meta| meta.is_file())
    }
}

/// An XDG autostart entry (`~/.config/autostart/<name>.desktop`), for the
/// tray app.
#[derive(Clone, Debug)]
pub struct XdgAutostart {
    name: String,
    display_name: String,
    program: PathBuf,
    autostart_dir: PathBuf,
}

impl XdgAutostart {
    /// The entry `<name>.desktop` (a reverse-DNS name) that runs `program`.
    ///
    /// # Errors
    ///
    /// `HOME` is unset, the name is not reverse-DNS, or `program` is not an
    /// absolute UTF-8 path.
    pub fn new(name: &str, display_name: &str, program: &Path) -> Result<Self, AutostartError> {
        Self::in_dir(name, display_name, program, &config_home()?.join("autostart"))
    }

    /// As [`new`](Self::new) in another directory. For tests.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn in_dir(
        name: &str,
        display_name: &str,
        program: &Path,
        autostart_dir: &Path,
    ) -> Result<Self, AutostartError> {
        if !valid_label(name) {
            return Err(AutostartError::Invalid("the label is not a reverse-DNS name"));
        }
        if display_name.is_empty() || display_name.chars().any(char::is_control) {
            return Err(AutostartError::Invalid("the display name is not usable"));
        }
        valid_path(program)?;
        Ok(Self {
            name: name.to_owned(),
            display_name: display_name.to_owned(),
            program: program.to_path_buf(),
            autostart_dir: autostart_dir.to_path_buf(),
        })
    }

    /// Where the entry goes.
    #[must_use]
    pub fn entry_path(&self) -> PathBuf {
        self.autostart_dir.join(format!("{}.desktop", self.name))
    }

    /// The desktop entry.
    #[must_use]
    pub fn entry(&self) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={}\n\
             Exec={}\n\
             Terminal=false\n\
             NoDisplay=true\n\
             X-GNOME-Autostart-enabled=true\n",
            self.display_name.replace('\\', "\\\\"),
            desktop_exec_quote(&self.program.to_string_lossy())
        )
    }
}

impl Autostart for XdgAutostart {
    fn install(&self) -> Result<(), AutostartError> {
        write_file(&self.entry_path(), self.entry().as_bytes())
    }

    fn uninstall(&self) -> Result<(), AutostartError> {
        remove_file(&self.entry_path())
    }

    fn is_installed(&self) -> bool {
        std::fs::symlink_metadata(self.entry_path()).is_ok_and(|meta| meta.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_for_systemd_and_desktop_entries() {
        assert_eq!(systemd_quote("/opt/A B/aftersightd"), "\"/opt/A B/aftersightd\"");
        assert_eq!(systemd_quote("/x/100%/$HOME/\"q\"\\"), "\"/x/100%%/$$HOME/\\\"q\\\"\\\\\"");
        assert_eq!(desktop_exec_quote("/opt/A B/tray"), "\"/opt/A B/tray\"");
        assert_eq!(desktop_exec_quote("/x/$y/50%"), "\"/x/\\\\$y/50%%\"");
        assert!(SystemdUnit::in_dirs(
            "daemon",
            Path::new("/x"),
            Path::new("/u"),
            Path::new("/d"),
            false
        )
        .is_err());
        assert!(SystemdUnit::in_dirs(
            "a.b.c",
            Path::new("rel"),
            Path::new("/u"),
            Path::new("/d"),
            false
        )
        .is_err());
        assert!(SystemdUnit::in_dirs(
            "a.b.c",
            Path::new("/x\ny"),
            Path::new("/u"),
            Path::new("/d"),
            false
        )
        .is_err());
        assert!(XdgAutostart::in_dir("a.b.c;rm", "A", Path::new("/x"), Path::new("/a")).is_err());
    }

    #[test]
    fn the_unit_carries_the_hardening_and_jit_is_opt_in() {
        let unit = SystemdUnit::in_dirs(
            "com.aftersight.daemon",
            Path::new("/opt/aftersight/aftersightd"),
            Path::new("/nonexistent"),
            Path::new("/home/u/.local/share/aftersight"),
            false,
        )
        .expect("valid");
        let text = unit.unit();
        for line in [
            "ExecStart=\"/opt/aftersight/aftersightd\"",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ReadWritePaths=\"/home/u/.local/share/aftersight\"",
            "PrivateTmp=yes",
            "BindReadOnlyPaths=-/tmp/.X11-unix",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
            "LockPersonality=yes",
            "RestrictNamespaces=yes",
            "ProtectKernelModules=yes",
            "KeyringMode=private",
            "CapabilityBoundingSet=",
            "MemoryDenyWriteExecute=yes",
            "RuntimeDirectory=aftersight",
            "RuntimeDirectoryMode=0700",
            "UMask=0077",
            "WantedBy=graphical-session.target",
        ] {
            assert!(text.lines().any(|l| l == line), "missing {line}:\n{text}");
        }
        assert_eq!(unit.unit_name(), "com.aftersight.daemon.service");
        let jit = unit.allow_jit(true).unit();
        assert!(jit.lines().any(|l| l == "MemoryDenyWriteExecute=no"));
        assert!(!jit.lines().any(|l| l == "MemoryDenyWriteExecute=yes"));
    }
}
