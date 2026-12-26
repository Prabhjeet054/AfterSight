//! This user's processes from `/proc`, as app ids: the desktop id of the
//! process's systemd scope, then the executable name. Read on the calling
//! thread (a control thread or the meeting poller), never on the data
//! thread.

use std::fs;

use crate::model::ProcessEntry;
use crate::rules;

/// Most `/proc` entries looked at in one scan.
const MAX_PROCESSES: usize = 8_192;

/// This user's processes with at least one app id.
#[must_use]
pub fn scan() -> Vec<ProcessEntry> {
    let Some(me) = fs::read_to_string("/proc/self/status").ok().as_deref().and_then(uid_of) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten().take(MAX_PROCESSES) {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else { continue };
        if uid_of(&status) != Some(me) {
            continue;
        }
        let ids = rules::process_ids(desktop_cgroup(pid).as_deref(), exe_name(pid).as_deref());
        if !ids.is_empty() {
            out.push(ProcessEntry { pid, ids });
        }
    }
    out
}

/// `/proc/<pid>/cgroup`, for the scope's desktop id.
pub fn desktop_cgroup(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
}

/// The executable's file name: the `exe` link, else `argv[0]` (the
/// daemon's sandbox may refuse the link for other processes).
fn exe_name(pid: u32) -> Option<String> {
    if let Ok(path) = fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            return Some(name.trim_end_matches(" (deleted)").to_owned());
        }
    }
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv0 = cmdline.split(|byte| *byte == 0).next()?;
    let argv0 = std::str::from_utf8(argv0).ok()?;
    let name = argv0.rsplit('/').next()?.split_whitespace().next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// The real uid from a `/proc/<pid>/status` text.
fn uid_of(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|uid| uid.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::{exe_name, scan, uid_of};

    #[test]
    fn the_uid_comes_from_the_status_text() {
        assert_eq!(uid_of("Name:\tbash\nUid:\t1000\t1000\t1000\t1000\n"), Some(1000));
        assert_eq!(uid_of("Name:\tbash\n"), None);
    }

    #[test]
    fn this_process_is_found_by_its_executable() {
        let me = std::process::id();
        let name = exe_name(me).expect("our own executable");
        let found = scan();
        let ours = found.iter().find(|entry| entry.pid == me).expect("we are listed");
        assert!(ours.ids.contains(&name.to_ascii_lowercase()), "{:?} {name}", ours.ids);
    }
}
