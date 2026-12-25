//! App identities from `/proc`: the executable's file name (or, where the
//! sandbox cannot resolve `exe`, the command line's first word), `comm`,
//! and the desktop-file id from the process's cgroup scope.
//!
//! Desktops launch apps into systemd scopes named after the desktop file:
//! `app-gnome-org.gnome.TextEditor-1234.scope`, `app-flatpak-org.keepassxc.KeePassXC-5678.scope`,
//! `app-org.kde.konsole@12ab.service`. Flatpak apps also carry their id in
//! the scope. The id is a hint for exclusions, never a security boundary:
//! any same-user process can rename itself.

use std::fs;

use crate::model::AppIdentity;

/// The identity of `pid`, plus `extra` ids (X11 `WM_CLASS`, AT-SPI names).
/// An unreadable process gives only `extra`.
///
/// The first id is the app's key (stored with each frame): the desktop id,
/// else the executable. An interpreter is no app, so for one (an app run
/// from a terminal under `python3`, `java`, `gjs`) the extras come first;
/// otherwise every such app would be stored as one.
#[must_use]
pub fn identity(pid: u32, extra: &[String], name: &str) -> AppIdentity {
    let mut ids = Vec::new();
    let mut process = Vec::new();
    let mut interpreted = false;
    if pid != 0 {
        if let Some(scope) = fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .as_deref()
            .and_then(desktop_id_from_cgroup)
        {
            ids.push(scope);
        }
        // The daemon's sandbox (a user namespace) may not resolve `exe`;
        // the command line's first word is the same hint, readable there.
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok().and_then(|exe| {
            exe.file_name()
                .and_then(|file| file.to_str())
                .map(|file| file.trim_end_matches(" (deleted)").to_owned())
        });
        if let Some(file) = exe.or_else(|| argv0(pid)) {
            interpreted = is_interpreter(&file);
            process.push(file);
        }
        if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
            process.push(comm.trim().to_owned());
        }
    }
    let extra = extra.iter().filter(|id| !id.trim().is_empty()).cloned();
    if interpreted && ids.is_empty() {
        ids.extend(extra);
        ids.extend(process);
    } else {
        ids.extend(process);
        ids.extend(extra);
    }
    let display =
        if name.is_empty() { ids.first().cloned().unwrap_or_default() } else { name.to_owned() };
    AppIdentity::new(pid, ids, display)
}

/// The file name of `pid`'s first command-line word.
fn argv0(pid: u32) -> Option<String> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = cmdline.split(|&byte| byte == 0).next()?;
    let first = std::str::from_utf8(first).ok()?;
    // Some apps rewrite argv[0] to a whole line ("app --flag").
    let first = first.split(' ').next()?;
    let file = first.rsplit('/').next()?;
    (!file.is_empty()).then(|| file.to_owned())
}

/// A language runtime rather than an app: `python3.12`, `java`, `node`.
fn is_interpreter(exe: &str) -> bool {
    const RUNTIMES: [&str; 12] = [
        "python", "perl", "ruby", "node", "java", "gjs", "lua", "php", "mono", "dotnet", "bash",
        "sh",
    ];
    let base = exe.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    RUNTIMES.contains(&base)
}

/// Every process of this user, for the Wayland fallback rule ("an excluded
/// app is running"). Kernel threads and unreadable entries are skipped.
#[must_use]
pub fn running() -> Vec<AppIdentity> {
    let me = rustix::process::getuid().as_raw();
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else { continue };
        if uid_of(&status) != Some(me) {
            continue;
        }
        let app = identity(pid, &[], "");
        if !app.ids.is_empty() {
            out.push(app);
        }
    }
    out
}

/// The real uid from a `/proc/<pid>/status` text.
fn uid_of(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|uid| uid.parse().ok())
}

/// The desktop id in a cgroup v2 path (`0::/user.slice/.../app-gnome-org.gnome.TextEditor-1234.scope`).
#[must_use]
pub fn desktop_id_from_cgroup(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.rsplit('/').next()?;
    let stem = unit.strip_suffix(".scope").or_else(|| unit.strip_suffix(".service"))?;
    let rest = stem.strip_prefix("app-")?;
    // Drop the launcher prefix (gnome-, flatpak-, kde-? none for KDE).
    let rest = ["gnome-", "flatpak-", "dbus\\x2d:1.2-"]
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
        .unwrap_or(rest);
    // `@instance` (service templates) or a trailing `-<random>`.
    let rest = rest.split('@').next().unwrap_or(rest);
    let id = match rest.rsplit_once('-') {
        Some((head, tail))
            if !head.is_empty()
                && tail.chars().all(|c| c.is_ascii_alphanumeric())
                && tail.chars().any(|c| c.is_ascii_digit()) =>
        {
            head
        }
        _ => rest,
    };
    let id = id.replace("\\x2d", "-");
    (!id.is_empty() && id.contains('.')).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::{desktop_id_from_cgroup, identity, is_interpreter, uid_of};

    #[test]
    fn interpreters_are_not_apps() {
        for exe in ["python3", "python3.15", "python", "java", "node", "gjs", "perl5.40", "sh"] {
            assert!(is_interpreter(exe), "{exe}");
        }
        for exe in ["firefox", "gnome-text-editor", "kate", "xterm", "pythonista", "javaws"] {
            assert!(!is_interpreter(exe), "{exe}");
        }
    }

    #[test]
    fn scope_names_give_the_desktop_id() {
        let cases = [
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.TextEditor-4211.scope", Some("org.gnome.TextEditor")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.keepassxc.KeePassXC-91.scope", Some("org.keepassxc.KeePassXC")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole@a1b2c3.service", Some("org.kde.konsole")),
            ("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-firefox-3301.scope", None),
            ("0::/user.slice/user-1000.slice/session-2.scope", None),
            ("garbage", None),
        ];
        for (cgroup, want) in cases {
            assert_eq!(desktop_id_from_cgroup(cgroup).as_deref(), want, "{cgroup}");
        }
    }

    #[test]
    fn this_process_has_an_identity_and_a_uid() {
        let me = identity(std::process::id(), &["Extra".to_owned()], "");
        assert!(me.ids.len() >= 2 && me.ids.contains(&"extra".to_owned()));
        assert_eq!(uid_of("Name:\tx\nUid:\t1000\t1000\t1000\t1000\n"), Some(1000));
    }
}
