//! [`TriggerOs`] on `SetWinEventHook` and `GetLastInputInfo`.
//!
//! A dedicated thread installs three out-of-context hooks (no DLL is
//! injected; our own process is skipped) for `EVENT_SYSTEM_FOREGROUND`,
//! `EVENT_SYSTEM_MINIMIZEEND` and `EVENT_OBJECT_NAMECHANGE`, and pumps
//! messages, which out-of-context hooks need. The callback keeps only a
//! process id or a marker and pushes it into a bounded channel; when the
//! channel is full the event is dropped (the trigger engine debounces
//! anyway). Name changes count only for the foreground window itself
//! (`OBJID_WINDOW`, `CHILDID_SELF`), never for a control, and the name is
//! never read here.
//!
//! There is no keyboard or mouse hook and no raw input (ADR 0012): idle is
//! `GetLastInputInfo`, a timestamp.

use std::cell::RefCell;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
    PostThreadMessageW, CHILDID_SELF, EVENT_OBJECT_NAMECHANGE, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, MSG, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_QUIT,
};

use crate::model::{HookEvent, TriggerOs};
use crate::text_logic::input_age_ms;

/// Events held between the hook thread and the trigger engine.
pub const HOOK_QUEUE: usize = 64;

thread_local! {
    static SINK: RefCell<Option<SyncSender<HookEvent>>> = const { RefCell::new(None) };
}

/// The hook thread and its channel. Dropping it posts `WM_QUIT`, which
/// unhooks and ends the thread.
pub struct WinHooks {
    events: Mutex<Receiver<HookEvent>>,
    thread_id: u32,
    dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl WinHooks {
    /// Starts the hook thread.
    ///
    /// # Errors
    ///
    /// The thread could not start or no hook could be installed.
    pub fn start() -> Result<Self, &'static str> {
        let (tx, rx) = sync_channel(HOOK_QUEUE);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, &'static str>>();
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = std::sync::Arc::clone(&dropped);
        std::thread::Builder::new()
            .name("aftersight-winevent".to_owned())
            .spawn(move || run(tx, counter, &ready_tx))
            .map_err(|_| "the hook thread could not start")?;
        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "the hook thread did not start")??;
        Ok(Self { events: Mutex::new(rx), thread_id, dropped })
    }

    /// Events dropped because the queue was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for WinHooks {
    fn drop(&mut self) {
        // SAFETY: posts to the hook thread's queue; harmless if it is gone.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

impl TriggerOs for WinHooks {
    fn next_hook(&self, timeout: Duration) -> Option<HookEvent> {
        let events = self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        events.recv_timeout(timeout).ok()
    }

    fn input_age_ms(&self) -> i64 {
        let mut info = LASTINPUTINFO {
            cbSize: u32::try_from(std::mem::size_of::<LASTINPUTINFO>()).unwrap_or(8),
            dwTime: 0,
        };
        // SAFETY: `info` has cbSize set; Windows writes the tick of the last
        // input event in this session. No input itself is read.
        if !unsafe { GetLastInputInfo(&raw mut info) }.as_bool() {
            return 0;
        }
        // SAFETY: plain query.
        let now = unsafe { GetTickCount() };
        input_age_ms(now, info.dwTime)
    }
}

fn run(
    tx: SyncSender<HookEvent>,
    dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ready: &std::sync::mpsc::Sender<Result<u32, &'static str>>,
) {
    SINK.with(|sink| *sink.borrow_mut() = Some(tx));
    DROPPED.with(|slot| *slot.borrow_mut() = Some(dropped));
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let hooks: Vec<HWINEVENTHOOK> = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
    ]
    .into_iter()
    // SAFETY: out-of-context hooks need no module; `on_event` is a plain
    // extern "system" function valid for the process lifetime; events of
    // every process and thread are delivered to this thread's queue.
    .map(|(min, max)| unsafe { SetWinEventHook(min, max, None, Some(on_event), 0, 0, flags) })
    .filter(|hook| !hook.is_invalid())
    .collect();
    if hooks.is_empty() {
        let _ = ready.send(Err("no WinEvent hook could be installed"));
        return;
    }
    // SAFETY: plain query.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    let mut message = MSG::default();
    // SAFETY: `message` is a valid out pointer; GetMessageW returns 0 on
    // WM_QUIT and -1 on error, both of which end the loop.
    while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: dispatches the message just retrieved.
        unsafe { DispatchMessageW(&raw const message) };
    }
    for hook in hooks {
        // SAFETY: each hook was installed on this thread above.
        let _ = unsafe { UnhookWinEvent(hook) };
    }
    SINK.with(|sink| *sink.borrow_mut() = None);
}

thread_local! {
    static DROPPED: RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicU64>>> = const { RefCell::new(None) };
}

/// Classifies one event without reading any text.
fn classify(event: u32, hwnd: HWND, id_object: i32, id_child: i32) -> Option<HookEvent> {
    match event {
        EVENT_SYSTEM_FOREGROUND => {
            let mut pid = 0_u32;
            // SAFETY: valid out pointer; a stale handle gives 0.
            unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
            Some(HookEvent::Foreground { pid })
        }
        EVENT_SYSTEM_MINIMIZEEND => Some(HookEvent::Restored),
        EVENT_OBJECT_NAMECHANGE => {
            let is_window =
                id_object == OBJID_WINDOW.0 && u32::try_from(id_child).ok() == Some(CHILDID_SELF);
            // SAFETY: plain query.
            (is_window && !hwnd.is_invalid() && hwnd == unsafe { GetForegroundWindow() })
                .then_some(HookEvent::ForegroundTitle)
        }
        _ => None,
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let Some(kind) = classify(event, hwnd, id_object, id_child) else { return };
    SINK.with(|sink| {
        if let Some(tx) = sink.borrow().as_ref() {
            if let Err(TrySendError::Full(_)) = tx.try_send(kind) {
                DROPPED.with(|slot| {
                    if let Some(counter) = slot.borrow().as_ref() {
                        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{classify, WinHooks};
    use crate::model::{HookEvent, TriggerOs};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_OBJECT_NAMECHANGE, EVENT_SYSTEM_MINIMIZEEND,
    };

    #[test]
    fn hooks_start_stop_and_idle_reads_a_timestamp() {
        let hooks = WinHooks::start().expect("hooks");
        let _ = hooks.next_hook(Duration::from_millis(50));
        assert!(hooks.input_age_ms() >= 0);
        drop(hooks);
    }

    #[test]
    fn a_name_change_on_a_control_or_a_background_window_is_ignored() {
        assert_eq!(
            classify(EVENT_SYSTEM_MINIMIZEEND, HWND::default(), 0, 0),
            Some(HookEvent::Restored)
        );
        // A control inside a window (idObject OBJID_CLIENT = -4).
        assert_eq!(classify(EVENT_OBJECT_NAMECHANGE, HWND::default(), -4, 0), None);
        // A null window is never the foreground window.
        assert_eq!(classify(EVENT_OBJECT_NAMECHANGE, HWND::default(), 0, 0), None);
        assert_eq!(classify(0x7fff_ffff, HWND::default(), 0, 0), None);
    }
}
