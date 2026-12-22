//! Session state on Windows.
//!
//! Flags are read on demand: lock state from `WTSQuerySessionInformationW`
//! (`WTSSessionInfoEx`, `SessionFlags`), a remote session from
//! `GetSystemMetrics(SM_REMOTESESSION)`, a session switched away from the
//! console from its connect state (`WTSConnectState` not `WTSActive`).
//! An unknown lock state reads as locked (fail closed).
//!
//! Events come from `WTSRegisterSessionNotification` on one hidden
//! message-only window, on one thread for the whole process, started by the
//! first `events()` call: lock and unlock, remote connect and disconnect,
//! console disconnect (switched away) and connect (switched back).

use std::sync::{Mutex, OnceLock};

use tokio::sync::mpsc;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
    WTSRegisterSessionNotification, WTSSessionInfoEx, NOTIFY_FOR_THIS_SESSION, WTSINFOEXW,
    WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SESSION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics,
    RegisterClassW, TranslateMessage, HWND_MESSAGE, MSG, SM_REMOTESESSION, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT,
    WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::session::{stream_of, SessionEvent, SessionEvents, SessionState};

/// `SessionFlags` values (Windows 8 and later; Windows 7 had them swapped,
/// and Windows 7 is not supported).
const LOCKED: i32 = 0;
const UNLOCKED: i32 = 1;

/// The Windows session state.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsSession;

/// Reads one `WTS_INFO_CLASS` value for this session as raw bytes.
fn query<T: Copy>(class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS) -> Option<T> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0_u32;
    // SAFETY: the current server (None) and session; Windows allocates the
    // buffer, which is freed below after one copy.
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            class,
            &raw mut buffer,
            &raw mut bytes,
        )
    }
    .ok()?;
    let value = if buffer.0.is_null() || (bytes as usize) < std::mem::size_of::<T>() {
        None
    } else {
        // SAFETY: Windows returned at least `size_of::<T>()` bytes of the
        // documented type for this class; read_unaligned copes with any
        // alignment.
        Some(unsafe { std::ptr::read_unaligned(buffer.0.cast::<T>()) })
    };
    // SAFETY: frees the buffer WTSQuerySessionInformationW allocated.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    value
}

/// `Some(true)` locked, `Some(false)` unlocked, `None` unknown.
fn lock_state() -> Option<bool> {
    let info: WTSINFOEXW = query(WTSSessionInfoEx)?;
    if info.Level != 1 {
        return None;
    }
    // SAFETY: level 1 means the union holds WTSINFOEX_LEVEL1_W.
    match unsafe { info.Data.WTSInfoExLevel1 }.SessionFlags {
        LOCKED => Some(true),
        UNLOCKED => Some(false),
        _ => None,
    }
}

impl SessionState for WindowsSession {
    fn is_locked(&self) -> bool {
        lock_state().unwrap_or(true)
    }

    fn is_remote_session(&self) -> bool {
        // SAFETY: plain call with a documented index.
        unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
    }

    fn is_fast_user_switched_away(&self) -> bool {
        query::<WTS_CONNECTSTATE_CLASS>(WTSConnectState).is_none_or(|state| state != WTSActive)
    }

    fn events(&self) -> SessionEvents {
        let (tx, rx) = mpsc::unbounded_channel();
        subscribers().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(tx);
        start_window_thread();
        stream_of(rx)
    }
}

type Subscribers = Mutex<Vec<mpsc::UnboundedSender<SessionEvent>>>;

fn subscribers() -> &'static Subscribers {
    static SUBSCRIBERS: OnceLock<Subscribers> = OnceLock::new();
    SUBSCRIBERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// The event for a `WM_WTSSESSION_CHANGE` code.
fn event_for(code: u32) -> Option<SessionEvent> {
    match code {
        WTS_SESSION_LOCK => Some(SessionEvent::Locked),
        WTS_SESSION_UNLOCK => Some(SessionEvent::Unlocked),
        WTS_REMOTE_CONNECT => Some(SessionEvent::RemoteConnected),
        WTS_REMOTE_DISCONNECT => Some(SessionEvent::RemoteDisconnected),
        WTS_CONSOLE_DISCONNECT => Some(SessionEvent::SwitchedAway),
        WTS_CONSOLE_CONNECT => Some(SessionEvent::SwitchedBack),
        _ => None,
    }
}

fn publish(event: SessionEvent) {
    let mut subscribers = subscribers().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    subscribers.retain(|tx| tx.send(event).is_ok());
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_WTSSESSION_CHANGE {
        if let Some(event) = u32::try_from(wparam.0).ok().and_then(event_for) {
            publish(event);
        }
        return LRESULT(0);
    }
    // SAFETY: forwards every other message unchanged to the default handler,
    // with the arguments Windows passed to this window procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// Starts the notification thread once per process.
fn start_window_thread() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let spawned =
            std::thread::Builder::new().name("aftersight-session".to_owned()).spawn(|| {
                if let Err(why) = run_window() {
                    tracing::warn!(
                        why,
                        "session notifications are unavailable; lock state is still polled"
                    );
                }
            });
        if spawned.is_err() {
            tracing::warn!("the session notification thread could not be started");
        }
    });
}

/// Creates the message-only window, registers for session notifications and
/// pumps messages until the process exits.
fn run_window() -> Result<(), &'static str> {
    let class_name = w!("AftersightSessionWatcher");
    // SAFETY: a null module name means this executable; the handle needs no close.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|_| "no module handle")?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: class_name,
        ..WNDCLASSW::default()
    };
    // SAFETY: `class` is fully initialized and its strings are static.
    if unsafe { RegisterClassW(&raw const class) } == 0 {
        return Err("the window class could not be registered");
    }
    // SAFETY: a message-only window (parent HWND_MESSAGE) of the class just
    // registered; it is never shown and lives as long as this thread.
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("Aftersight session"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|_| "the session window could not be created")?;
    // SAFETY: `window` is the live window created above, owned by this thread.
    unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) }
        .map_err(|_| "session notifications could not be registered")?;
    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is a valid out buffer; messages for this thread's
        // window are dispatched to `window_proc`.
        let got = unsafe { GetMessageW(&raw mut message, None, 0, 0) };
        if got.0 <= 0 {
            return Ok(());
        }
        // SAFETY: `message` was filled by GetMessageW just above.
        unsafe {
            let _ = TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{event_for, lock_state, WindowsSession};
    use crate::session::{SessionEvent, SessionState};

    #[test]
    fn session_change_codes_map_to_events() {
        assert_eq!(event_for(7), Some(SessionEvent::Locked));
        assert_eq!(event_for(8), Some(SessionEvent::Unlocked));
        assert_eq!(event_for(3), Some(SessionEvent::RemoteConnected));
        assert_eq!(event_for(4), Some(SessionEvent::RemoteDisconnected));
        assert_eq!(event_for(2), Some(SessionEvent::SwitchedAway));
        assert_eq!(event_for(1), Some(SessionEvent::SwitchedBack));
        assert_eq!(event_for(5), None, "logon is not a session event here");
    }

    #[tokio::test]
    async fn the_live_session_answers_without_blocking() {
        // A test run from an interactive desktop is unlocked and active.
        let session = WindowsSession;
        let _ = session.is_remote_session();
        if lock_state().is_some() {
            assert!(!session.is_locked(), "the test desktop reads as locked");
        }
        drop(session.events());
    }
}
