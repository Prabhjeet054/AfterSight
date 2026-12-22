//! Item 7 of `docs/testing/windows-capture.md`: triggers come from WinEvent
//! hooks (`SetWinEventHook`, out of context), never from a keyboard or
//! mouse hook or from reading keys. Checked on the source, so it runs on
//! every CI leg; the live run adds a check of the running process.

use std::path::{Path, PathBuf};

/// Calls and constants that would let the process see keystrokes or input.
/// `GetLastInputInfo` (the idle clock: a timestamp, no keys) is allowed.
const FORBIDDEN: &[&str] = &[
    "SetWindowsHookEx",
    "WH_KEYBOARD",
    "WH_MOUSE",
    "WH_GETMESSAGE",
    "WH_CALLWNDPROC",
    "WH_JOURNALRECORD",
    "RegisterRawInputDevices",
    "GetRawInputData",
    "GetAsyncKeyState",
    "GetKeyboardState",
    "GetKeyState",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read the source dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The crate's library source and the daemon's Windows wiring.
fn shipped_sources() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    files.push(root.join("../aftersight-daemon/src/os_win.rs"));
    files
}

#[test]
fn no_keyboard_or_mouse_hook_is_installed_or_read() {
    let mut hits = Vec::new();
    for file in shipped_sources() {
        let source = std::fs::read_to_string(&file).expect("read a source file");
        for (number, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for name in FORBIDDEN {
                if code.contains(name) {
                    hits.push(format!("{}:{}: {name}", file.display(), number + 1));
                }
            }
        }
    }
    assert!(hits.is_empty(), "input hooks or key reads in shipped code:\n{}", hits.join("\n"));
}

#[test]
fn triggers_come_from_win_event_hooks() {
    let hooks = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/win/hooks.rs");
    let source = std::fs::read_to_string(hooks).expect("read hooks.rs");
    assert!(
        source.contains("SetWinEventHook"),
        "the trigger source no longer uses SetWinEventHook"
    );
    assert!(
        source.contains("WINEVENT_OUTOFCONTEXT"),
        "WinEvent hooks must stay out of context (no DLL injected into other processes)"
    );
}
