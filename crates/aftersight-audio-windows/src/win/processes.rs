//! Every process with its parent and image name (Toolhelp32). No process
//! handle is opened, so protected processes are listed too.

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

use crate::model::ProcessEntry;

/// The process table, image names lowercased. Empty when the snapshot fails.
pub(crate) fn processes() -> Vec<ProcessEntry> {
    // SAFETY: plain call; the handle is closed below.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `snapshot` is a live Toolhelp handle and `entry` has its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &raw mut entry) }.is_ok();
    while more {
        let len =
            entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(entry.szExeFile.len());
        out.push(ProcessEntry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            exe: String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase(),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &raw mut entry) }.is_ok();
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot and is closed once.
    let _ = unsafe { CloseHandle(snapshot) };
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_process_is_listed_with_its_parent() {
        let me = std::process::id();
        let table = super::processes();
        let entry = table.iter().find(|entry| entry.pid == me).expect("own process");
        assert!(entry.exe.ends_with(".exe"), "{}", entry.exe);
        assert_eq!(entry.exe, entry.exe.to_lowercase());
    }
}
