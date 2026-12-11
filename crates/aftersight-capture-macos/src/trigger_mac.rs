//! `NSWorkspace`, accessibility focus, and the idle tick on one run-loop thread.
//!
//! The thread is `aftersight-triggers`. Workspace notifications are delivered
//! on an operation queue, because the main run loop is not pumped. The front
//! app is the owner of the frontmost on-screen window: `GetFrontProcess` and
//! `NSWorkspace` both report `loginwindow` from a process that has no
//! window-server connection. Callbacks only set flags. The engine decides,
//! and a bounded queue delivers triggers to tokio, dropping the oldest when
//! it is full. There is no `CGEventTap` and the callbacks do not read window
//! titles, accessibility values, or keystrokes.
//!
//! Keystrokes are out of scope. See `docs/adr/0012-no-keystroke-logging.md`.

use std::ffi::{c_char, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aftersight_capture::{SystemState, Trigger, TriggerKind, TriggerSource};
use aftersight_core::{Clock, SystemClock};
use block2::RcBlock;
use futures_core::Stream;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidWakeNotification,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_application_services::{AXError, AXObserver, AXUIElement};
use objc2_core_foundation::{
    kCFRunLoopDefaultMode, CFDictionary, CFGetTypeID, CFNumber, CFNumberType, CFRetained,
    CFRunLoop, CFRunLoopMode, CFRunLoopSource, CFString, CFType, ConcreteType,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowLayer, kCGWindowOwnerPID, kCGWindowSharingState, CGDisplayIsAsleep,
    CGEventSource, CGEventSourceStateID, CGEventType, CGMainDisplayID, CGWindowListCopyWindowInfo,
    CGWindowListOption,
};
use objc2_foundation::{
    ns_string, NSDistributedNotificationCenter, NSNotification, NSNotificationCenter,
    NSNotificationSuspensionBehavior, NSOperationQueue, NSString,
};

use crate::mac::accessibility_trusted;
use crate::trigger::{
    age_from_seconds, deliver, Decision, Feed, SessionSignal, TriggerEngine, TriggerQueue,
    SESSION_QUEUE_CAPACITY, TRIGGER_QUEUE_CAPACITY,
};

/// How long one run-loop slice waits for the next observer wake.
const LOOP_SLICE_SECONDS: f64 = 0.2;

/// How often Accessibility trust is re-read. The prompt stays off.
const TRUST_INTERVAL: Duration = Duration::from_secs(5);

/// `AXUIElementSetMessagingTimeout`. The same budget as the text walk.
const AX_MESSAGING_TIMEOUT: f32 = 0.25;

/// How long `Drop` waits for the observer thread to park.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

const LOCKED_NOTE: &str = "com.apple.screenIsLocked";
const UNLOCKED_NOTE: &str = "com.apple.screenIsUnlocked";

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut i32) -> u32;
    fn notify_get_state(token: i32, state: *mut u64) -> u32;
    fn notify_cancel(token: i32) -> u32;
}

struct Holds {
    locked: AtomicBool,
    sleeping: AtomicBool,
    displays: AtomicBool,
}

impl Holds {
    fn new(locked: bool, displays: bool) -> Self {
        Self {
            locked: AtomicBool::new(locked),
            sleeping: AtomicBool::new(false),
            displays: AtomicBool::new(displays),
        }
    }

    fn any(&self) -> bool {
        self.locked.load(Ordering::Acquire)
            || self.sleeping.load(Ordering::Acquire)
            || self.displays.load(Ordering::Acquire)
    }
}

struct ShutdownState {
    thread_parked: bool,
    wake_finished: bool,
}

struct Shutdown {
    state: Mutex<ShutdownState>,
    cv: Condvar,
}

impl Shutdown {
    fn new() -> Self {
        Self {
            state: Mutex::new(ShutdownState { thread_parked: false, wake_finished: false }),
            cv: Condvar::new(),
        }
    }
}

struct Bridge {
    desired: Holds,
    published: Holds,
    app: AtomicBool,
    focus: AtomicBool,
    stop: AtomicBool,
    idle_captures: AtomicBool,
    wake: AtomicUsize,
    shutdown: Shutdown,
}

struct NoteIvars {
    bridge: Arc<Bridge>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    #[ivars = NoteIvars]
    struct WorkspaceNotes;

    impl WorkspaceNotes {
        #[unsafe(method(receive:))]
        fn receive(&self, notification: &NSNotification) {
            let bridge = Arc::clone(&self.ivars().bridge);
            if let Some(feed) = feed_for_name(&notification.name()) {
                note_feed(&bridge, feed);
            }
        }
    }

    unsafe impl NSObjectProtocol for WorkspaceNotes {}
);

impl WorkspaceNotes {
    fn new(bridge: Arc<Bridge>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(NoteIvars { bridge });
        // SAFETY: `NSObject`'s `init` is the superclass initializer, and the
        // ivars were installed before it runs.
        unsafe { msg_send![super(this), init] }
    }
}

struct Observers {
    workspace: Retained<NSNotificationCenter>,
    distributed: Retained<NSDistributedNotificationCenter>,
    tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    notes: Retained<WorkspaceNotes>,
    queue: Retained<NSOperationQueue>,
}

impl Observers {
    fn install(bridge: Arc<Bridge>) -> Self {
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(1);
        let watched = Arc::clone(&bridge);
        let block = RcBlock::new(move |note: NonNull<NSNotification>| {
            // SAFETY: the center keeps this notification alive for the call.
            // Only the name is read. The payload is not.
            let note = unsafe { note.as_ref() };
            let name = note.name();
            if let Some(feed) = feed_for_name(&name) {
                note_feed(&watched, feed);
            }
        });
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        let mut tokens = Vec::new();
        // SAFETY: each name is a process-lifetime NSWorkspace constant. A null
        // object filter accepts every poster. The block only sets an atomic
        // and wakes the trigger thread. `queue` is retained for the registration.
        unsafe {
            let names = [
                NSWorkspaceDidActivateApplicationNotification,
                NSWorkspaceActiveSpaceDidChangeNotification,
                NSWorkspaceWillSleepNotification,
                NSWorkspaceDidWakeNotification,
                NSWorkspaceScreensDidSleepNotification,
                NSWorkspaceScreensDidWakeNotification,
            ];
            for name in names {
                tokens.push(workspace.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &block,
                ));
            }
        }
        let notes = WorkspaceNotes::new(bridge);
        let selector = sel!(receive:);
        let distributed = NSDistributedNotificationCenter::defaultCenter();
        let locked = ns_string!(LOCKED_NOTE);
        let unlocked = ns_string!(UNLOCKED_NOTE);
        // SAFETY: `notes` implements `receive:`. DeliverImmediately still
        // arrives while the center is suspended, which is how a lock is posted.
        // No user info is read. The pump also re-reads the lock state.
        unsafe {
            distributed.addObserver_selector_name_object_suspensionBehavior(
                &notes,
                selector,
                Some(locked),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
            distributed.addObserver_selector_name_object_suspensionBehavior(
                &notes,
                selector,
                Some(unlocked),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
        }
        Self { workspace, distributed, tokens, notes, queue }
    }
}

impl Drop for Observers {
    fn drop(&mut self) {
        // SAFETY: `tokens` were registered on `workspace` and `notes` on
        // `distributed`. Both objects are still alive here.
        unsafe {
            for token in &self.tokens {
                self.workspace.removeObserver(token.as_ref());
            }
            self.distributed.removeObserver(&self.notes);
        }
        self.queue.waitUntilAllOperationsAreFinished();
    }
}

struct AxWatch {
    pid: i32,
    observer: CFRetained<AXObserver>,
    element: CFRetained<AXUIElement>,
    source: CFRetained<CFRunLoopSource>,
}

impl AxWatch {
    fn attach(pid: i32, bridge: *mut c_void, mode: Option<&CFRunLoopMode>) -> Option<Self> {
        let observer = create_observer(pid)?;
        let element = app_element(pid)?;
        // SAFETY: `element` is the application element for `pid`. 0.25 s is the
        // messaging budget, so a wedged app cannot hold this thread longer than that.
        let _ = unsafe { element.set_messaging_timeout(AX_MESSAGING_TIMEOUT) };
        let focus = CFString::from_static_str("AXFocusedWindowChanged");
        let title = CFString::from_static_str("AXTitleChanged");
        // SAFETY: `bridge` is the trigger thread's `Arc<Bridge>`, kept alive
        // until this watch is dropped. The callback only sets the focus flag.
        // The strings are the accessibility notification names, not window text.
        let focus_ok = unsafe { observer.add_notification(&element, &focus, bridge) };
        // SAFETY: same as the focus registration: `bridge` outlives the watch and the callback only sets a flag.
        let title_ok = unsafe { observer.add_notification(&element, &title, bridge) };
        if focus_ok != AXError::Success && title_ok != AXError::Success {
            return None;
        }
        let Some(source) = observer_source(&observer) else {
            // SAFETY: these are the notifications just added. Remove ignores a
            // name that was not registered.
            unsafe {
                let _ = observer.remove_notification(&element, &focus);
                let _ = observer.remove_notification(&element, &title);
            }
            return None;
        };
        let loop_ = CFRunLoop::current()?;
        loop_.add_source(Some(&source), mode);
        Some(Self { pid, observer, element, source })
    }
}

impl Drop for AxWatch {
    fn drop(&mut self) {
        let focus = CFString::from_static_str("AXFocusedWindowChanged");
        let title = CFString::from_static_str("AXTitleChanged");
        // SAFETY: the pair and the names are the ones `attach` registered.
        // Removing a notification that failed to register returns an error.
        unsafe {
            let _ = self.observer.remove_notification(&self.element, &focus);
            let _ = self.observer.remove_notification(&self.element, &title);
        }
        if let Some(loop_) = CFRunLoop::current() {
            loop_.remove_source(Some(&self.source), default_mode());
        }
    }
}

unsafe extern "C-unwind" fn on_focus(
    _observer: NonNull<AXObserver>,
    _element: NonNull<AXUIElement>,
    _notification: NonNull<CFString>,
    refcon: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` is the `Arc<Bridge>` pointer `attach` registered.
    // The arc stays alive until the watch is dropped, which is on this same
    // thread and only after the run-loop source is removed. The callback does
    // not read the element or the notification string.
    let bridge = unsafe { &*(refcon.cast::<Bridge>()) };
    bridge.focus.store(true, Ordering::Release);
    wake(&bridge.wake);
}

/// Workspace, accessibility, and idle triggers.
///
/// `triggers` yields capture requests. [`MacTriggerSource::session`] yields
/// pause and resume. Lock, machine sleep, and display sleep set
/// [`SystemState`] before a capture is queued, so the gate takes no pixels
/// while a hold is set. Drop stops the observer thread.
///
/// Capture triggers leave `monitor_id` unset. Idle means every display. A
/// supervisor that wants the focused display for the other kinds should split
/// them with [`crate::MacScreenSource::monitors_for`] before they reach the
/// pipeline, where an unset monitor means every display.
pub struct MacTriggerSource {
    triggers: Arc<TriggerQueue<Trigger>>,
    sessions: Arc<TriggerQueue<SessionSignal>>,
    bridge: Arc<Bridge>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MacTriggerSource {
    /// Start observers on `aftersight-triggers`.
    ///
    /// `idle_interval` is clamped to 5..=600 seconds. This does not show a
    /// permission prompt and does not install an event tap. The lock and
    /// display-sleep flags are sampled before this returns.
    #[must_use]
    pub fn start(idle_interval: Duration) -> Self {
        let locked = screen_is_locked();
        let displays = main_display_asleep();
        let bridge = Arc::new(Bridge {
            desired: Holds::new(locked, displays),
            published: Holds::new(locked, displays),
            app: AtomicBool::new(false),
            focus: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            idle_captures: AtomicBool::new(true),
            wake: AtomicUsize::new(0),
            shutdown: Shutdown::new(),
        });
        let triggers = Arc::new(TriggerQueue::new(TRIGGER_QUEUE_CAPACITY));
        let sessions = Arc::new(TriggerQueue::new(SESSION_QUEUE_CAPACITY));
        let thread = spawn_thread(
            Arc::clone(&bridge),
            clamp_idle(idle_interval),
            Arc::clone(&triggers),
            Arc::clone(&sessions),
        );
        if thread.is_none() {
            bridge.published.locked.store(true, Ordering::Release);
            bridge.desired.locked.store(true, Ordering::Release);
        }
        Self { triggers, sessions, bridge, thread: Mutex::new(thread) }
    }

    /// Turns idle captures on or off. Disk pressure turns them off.
    ///
    /// App, focus, and wake triggers are unchanged. Idle decisions already
    /// queued are left in the queue; later idle ticks are dropped.
    pub fn set_idle_captures(&self, enabled: bool) {
        self.bridge.idle_captures.store(enabled, Ordering::Release);
    }

    /// Whether idle ticks may become capture triggers.
    #[must_use]
    pub fn idle_captures(&self) -> bool {
        self.bridge.idle_captures.load(Ordering::Acquire)
    }

    /// Asks the trigger thread to leave its run loop.
    ///
    /// [`Drop`] joins the thread. Shutdown calls this before draining the
    /// pipeline so new triggers stop while in-flight frames can still finish.
    pub fn request_stop(&self) {
        self.bridge.stop.store(true, Ordering::Release);
        wake(&self.bridge.wake);
    }

    /// A trigger stream that does not borrow this source.
    ///
    /// The supervisor holds the source and the stream at the same time so it
    /// can turn idle captures off while triggers are still arriving.
    pub fn trigger_stream(self: &Arc<Self>) -> impl Stream<Item = Trigger> + Send + use<> {
        queue_stream_triggers(&self.triggers)
    }

    /// Pause and resume as the holds change.
    pub fn session(&self) -> impl Stream<Item = SessionSignal> + Send + '_ {
        queue_stream_sessions(&self.sessions)
    }
}

impl Drop for MacTriggerSource {
    fn drop(&mut self) {
        self.triggers.close();
        self.sessions.close();
        self.bridge.stop.store(true, Ordering::Release);
        wake(&self.bridge.wake);
        let current = std::thread::current().id();
        let handle = lock(&self.thread).take();
        if let Some(handle) = handle {
            if handle.thread().id() != current {
                wait_parked(&self.bridge.shutdown);
                {
                    let mut state = lock(&self.bridge.shutdown.state);
                    state.wake_finished = true;
                    self.bridge.shutdown.cv.notify_one();
                }
                let _ = handle.join();
            }
        }
    }
}

impl TriggerSource for MacTriggerSource {
    fn triggers(&self) -> impl Stream<Item = Trigger> + Send {
        queue_stream_triggers(&self.triggers)
    }
}

impl SystemState for MacTriggerSource {
    fn is_screen_locked(&self) -> bool {
        self.bridge.desired.locked.load(Ordering::Acquire)
            || self.bridge.published.locked.load(Ordering::Acquire)
    }

    fn is_paused(&self) -> bool {
        self.bridge.desired.any() || self.bridge.published.any()
    }

    fn is_sleeping(&self) -> bool {
        self.bridge.desired.sleeping.load(Ordering::Acquire)
            || self.bridge.published.sleeping.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for MacTriggerSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MacTriggerSource")
            .field("locked", &self.is_screen_locked())
            .field("paused", &self.is_paused())
            .field("sleeping", &self.is_sleeping())
            .finish()
    }
}

fn queue_stream_triggers(queue: &Arc<TriggerQueue<Trigger>>) -> impl Stream<Item = Trigger> + Send {
    crate::trigger::queue_stream(queue)
}

fn queue_stream_sessions(
    queue: &Arc<TriggerQueue<SessionSignal>>,
) -> impl Stream<Item = SessionSignal> + Send {
    crate::trigger::queue_stream(queue)
}

fn spawn_thread(
    bridge: Arc<Bridge>,
    idle: Duration,
    triggers: Arc<TriggerQueue<Trigger>>,
    sessions: Arc<TriggerQueue<SessionSignal>>,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("aftersight-triggers".to_owned())
        .spawn(move || run(&bridge, idle, &triggers, &sessions))
        .ok()
}

fn run(
    bridge: &Arc<Bridge>,
    idle: Duration,
    triggers: &Arc<TriggerQueue<Trigger>>,
    sessions: &Arc<TriggerQueue<SessionSignal>>,
) {
    let mode = default_mode();
    let notes = Observers::install(Arc::clone(bridge));
    let loop_ = CFRunLoop::current();
    if let Some(loop_) = loop_.as_ref() {
        bridge.wake.store(CFRetained::as_ptr(loop_).as_ptr() as usize, Ordering::Release);
    }
    if loop_.is_some() {
        let mut engine = TriggerEngine::new(
            SystemClock.now_ms(),
            idle,
            bridge.desired.locked.load(Ordering::Acquire),
            bridge.desired.displays.load(Ordering::Acquire),
        );
        publish(bridge, &engine);
        let mut ax: Option<AxWatch> = None;
        let mut trusted = false;
        let mut last_trust =
            Instant::now().checked_sub(TRUST_INTERVAL).unwrap_or_else(Instant::now);
        let bridge_ptr = Arc::as_ptr(bridge).cast::<c_void>().cast_mut();
        let mut front = front_pid();
        while !bridge.stop.load(Ordering::Acquire) {
            if last_trust.elapsed() >= TRUST_INTERVAL {
                trusted = accessibility_trusted();
                last_trust = Instant::now();
            }
            if trusted {
                sync_ax(&mut ax, bridge_ptr, mode);
            } else {
                ax = None;
            }
            pump(bridge, &mut engine, triggers, sessions, &mut front);
            if bridge.stop.load(Ordering::Acquire) {
                break;
            }
            let _ = CFRunLoop::run_in_mode(mode, LOOP_SLICE_SECONDS, false);
        }
        drop(ax);
    } else {
        bridge.published.locked.store(true, Ordering::Release);
        bridge.desired.locked.store(true, Ordering::Release);
    }
    drop(notes);
    park_until_drop_finished(&bridge.shutdown);
    bridge.wake.store(0, Ordering::Release);
    drop(loop_);
}

fn pump(
    bridge: &Bridge,
    engine: &mut TriggerEngine,
    triggers: &TriggerQueue<Trigger>,
    sessions: &TriggerQueue<SessionSignal>,
    front: &mut Option<i32>,
) {
    // The lock and display-sleep notifications can sit on the main run loop.
    // Re-read both so a missed callback still stops capture. The front app is
    // sampled the same way: a process that does not pump the main run loop
    // still sees an activation.
    bridge.desired.locked.store(screen_is_locked(), Ordering::Release);
    bridge.desired.displays.store(main_display_asleep(), Ordering::Release);
    let now = SystemClock.now_ms();
    let mut decisions = Vec::new();
    let noted = bridge.app.swap(false, Ordering::AcqRel);
    let current = front_pid();
    let changed = current != *front;
    *front = current;
    if noted || changed {
        decisions.extend(engine.push(now, Feed::AppActivated));
    }
    if bridge.focus.swap(false, Ordering::AcqRel) {
        decisions.extend(engine.push(now, Feed::FocusOrTitle));
    }
    decisions.extend(reconcile(
        engine,
        now,
        bridge.desired.locked.load(Ordering::Acquire),
        engine.is_locked(),
        Feed::Locked,
        Feed::Unlocked,
    ));
    decisions.extend(reconcile(
        engine,
        now,
        bridge.desired.sleeping.load(Ordering::Acquire),
        engine.is_machine_asleep(),
        Feed::WillSleep,
        Feed::DidWake,
    ));
    decisions.extend(reconcile(
        engine,
        now,
        bridge.desired.displays.load(Ordering::Acquire),
        engine.is_displays_asleep(),
        Feed::ScreensSleep,
        Feed::ScreensWake,
    ));
    publish(bridge, engine);
    deliver_suppressed(bridge, engine, &decisions, now, triggers, sessions);
    let mut polled = engine.poll(now, input_age_ms());
    if !bridge.idle_captures.load(Ordering::Acquire) {
        polled.retain(|decision| keep_when_idle_captures_are_off(*decision));
    }
    publish(bridge, engine);
    deliver_suppressed(bridge, engine, &polled, now, triggers, sessions);
}

/// Disk pressure drops idle captures and keeps every other decision.
fn keep_when_idle_captures_are_off(decision: Decision) -> bool {
    !matches!(decision, Decision::Capture(TriggerKind::Idle))
}

fn deliver_suppressed(
    bridge: &Bridge,
    engine: &TriggerEngine,
    decisions: &[Decision],
    now_ms: i64,
    triggers: &TriggerQueue<Trigger>,
    sessions: &TriggerQueue<SessionSignal>,
) {
    let suppressed = bridge.desired.any() || engine.is_holding();
    deliver(decisions, suppressed, now_ms, triggers, sessions);
}

fn reconcile(
    engine: &mut TriggerEngine,
    now_ms: i64,
    want: bool,
    have: bool,
    on: Feed,
    off: Feed,
) -> Vec<Decision> {
    match (want, have) {
        (true, false) => engine.push(now_ms, on),
        (false, true) => engine.push(now_ms, off),
        _ => Vec::new(),
    }
}

fn publish(bridge: &Bridge, engine: &TriggerEngine) {
    bridge.published.locked.store(engine.is_locked(), Ordering::Release);
    bridge.published.sleeping.store(engine.is_machine_asleep(), Ordering::Release);
    bridge.published.displays.store(engine.is_displays_asleep(), Ordering::Release);
}

fn sync_ax(slot: &mut Option<AxWatch>, bridge: *mut c_void, mode: Option<&CFRunLoopMode>) {
    let pid = front_pid();
    if slot.as_ref().is_some_and(|watch| Some(watch.pid) == pid) {
        return;
    }
    *slot = None;
    if let Some(pid) = pid {
        *slot = AxWatch::attach(pid, bridge, mode);
    }
}

pub(crate) fn front_pid() -> Option<i32> {
    // The window list is ordered front to back and works without a
    // window-server connection. `GetFrontProcess` is deprecated and, like
    // `NSWorkspace`, returns `loginwindow` from this kind of process. The
    // lock screen is not a layer-0 window, and its pid is rejected so a
    // password field there is not walked.
    front_pid_from_windows()
        .or_else(front_pid_from_process_manager)
        .or_else(front_pid_from_workspace)
        .filter(|pid| !is_loginwindow(*pid))
}

/// First layer-0 owner. `windows` is `(pid, layer)` from front to back.
fn front_owner(windows: impl IntoIterator<Item = (i32, i32)>) -> Option<i32> {
    windows.into_iter().find_map(|(pid, layer)| (layer == 0 && pid > 0).then_some(pid))
}

/// True when the front layer-0 window has `kCGWindowSharingNone`.
///
/// `ScreenCaptureKit`'s `SCWindow` has no DRM property. A sharing state of none
/// is the window-server flag for content that must not be copied, including
/// protected video and secure UI. The list is front to back.
pub(crate) fn front_window_refuses_capture() -> bool {
    let windows = sharing_windows();
    front_layer_refuses_capture(&windows)
}

fn front_layer_refuses_capture(windows: &[(i32, i32)]) -> bool {
    windows.iter().find(|(layer, _)| *layer == 0).is_some_and(|(_, sharing)| *sharing == 0)
}

fn sharing_windows() -> Vec<(i32, i32)> {
    // SAFETY: the keys are process-lifetime Core Graphics constants.
    // `CGWindowListCopyWindowInfo` copies the list. Only the layer and the
    // sharing state are read. Titles are not read and nothing is logged.
    let (layer_key, sharing_key) = unsafe { (kCGWindowLayer, kCGWindowSharingState) };
    let Some(info) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    let count = info.count();
    for index in 0..count {
        // SAFETY: `index` is inside `0..count`. The pointer is borrowed from
        // `info` for this iteration. A matching type id is a dictionary.
        let raw = unsafe { info.value_at_index(index) };
        let Some(ptr) = NonNull::new(raw.cast_mut()) else {
            continue;
        };
        // SAFETY: `ptr` is a non-null CF object borrowed from `info`, which is alive for this loop.
        let cf = unsafe { ptr.cast::<CFType>().as_ref() };
        if CFGetTypeID(Some(cf)) != CFDictionary::type_id() {
            continue;
        }
        // SAFETY: the type id check above proved this object is a `CFDictionary`.
        let dict = unsafe { ptr.cast::<CFDictionary>().as_ref() };
        let Some(layer) = dict_i32(dict, layer_key) else {
            continue;
        };
        let Some(sharing) = dict_i32(dict, sharing_key) else {
            continue;
        };
        windows.push((layer, sharing));
    }
    windows
}

fn front_pid_from_windows() -> Option<i32> {
    // SAFETY: the two keys are process-lifetime Core Graphics constants.
    // `CGWindowListCopyWindowInfo` copies the list. Only the owner pid and
    // the layer are read. Window names are not read and nothing is logged.
    let (layer_key, pid_key) = unsafe { (kCGWindowLayer, kCGWindowOwnerPID) };
    let info = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let mut windows = Vec::new();
    let count = info.count();
    for index in 0..count {
        // SAFETY: `index` is inside `0..count`. The pointer is borrowed from
        // `info` for this iteration. A matching type id is a dictionary, and
        // the two values read from it are numbers.
        let raw = unsafe { info.value_at_index(index) };
        let Some(ptr) = NonNull::new(raw.cast_mut()) else {
            continue;
        };
        // SAFETY: `ptr` is a non-null CF object borrowed from `info`, which is alive for this loop.
        let cf = unsafe { ptr.cast::<CFType>().as_ref() };
        if CFGetTypeID(Some(cf)) != CFDictionary::type_id() {
            continue;
        }
        // SAFETY: the type id check above proved this object is a `CFDictionary`.
        let dict = unsafe { ptr.cast::<CFDictionary>().as_ref() };
        let Some(pid) = dict_i32(dict, pid_key) else {
            continue;
        };
        let Some(layer) = dict_i32(dict, layer_key) else {
            continue;
        };
        windows.push((pid, layer));
    }
    front_owner(windows)
}

fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    // SAFETY: `key` is a live `CFString`. The returned pointer is borrowed
    // from `dict` for this call.
    let raw = unsafe { dict.value(std::ptr::from_ref(key).cast()) };
    let ptr = NonNull::new(raw.cast_mut())?;
    // SAFETY: `ptr` is a non-null CF object borrowed from `dict`, which is alive for this call.
    let cf = unsafe { ptr.cast::<CFType>().as_ref() };
    if CFGetTypeID(Some(cf)) != CFNumber::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFNumber`.
    let number = unsafe { ptr.cast::<CFNumber>().as_ref() };
    let mut value = 0_i32;
    // SAFETY: `value` is a writable `i32`. `SInt32Type` matches that layout.
    // The call only writes `value` when it returns true.
    let ok =
        unsafe { number.value(CFNumberType::SInt32Type, std::ptr::from_mut(&mut value).cast()) };
    ok.then_some(value)
}

fn is_loginwindow(pid: i32) -> bool {
    let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
        return false;
    };
    let Some(bundle) = app.bundleIdentifier() else {
        return false;
    };
    let ptr = bundle.UTF8String();
    if ptr.is_null() {
        return false;
    }
    // SAFETY: `UTF8String` is a NUL-terminated view of `bundle` for this call.
    // The bytes are compared before `bundle` is released.
    let text = unsafe { CStr::from_ptr(ptr) };
    text.to_bytes() == b"com.apple.loginwindow"
}

fn front_pid_from_process_manager() -> Option<i32> {
    #[repr(C)]
    struct ProcessSerialNumber {
        high: u32,
        low: u32,
    }
    unsafe extern "C" {
        fn GetFrontProcess(psn: *mut ProcessSerialNumber) -> i16;
        fn GetProcessPID(psn: *const ProcessSerialNumber, pid: *mut i32) -> i32;
    }
    let mut psn = ProcessSerialNumber { high: 0, low: 0 };
    let mut pid = 0;
    // SAFETY: `psn` is a writable process-serial-number and `pid` is a writable
    // i32. Both calls only fill those outputs. They do not install an event tap.
    let found = unsafe { GetFrontProcess(&raw mut psn) };
    if found != 0 {
        return None;
    }
    // SAFETY: `psn` was filled by the successful `GetFrontProcess`; `pid` is a writable i32.
    let read = unsafe { GetProcessPID(&raw const psn, &raw mut pid) };
    if read != 0 || pid <= 0 {
        None
    } else {
        Some(pid)
    }
}

fn front_pid_from_workspace() -> Option<i32> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = app.processIdentifier();
    if pid <= 0 {
        None
    } else {
        Some(pid)
    }
}

fn note_feed(bridge: &Bridge, feed: Feed) {
    match feed {
        Feed::AppActivated | Feed::SpaceChanged => bridge.app.store(true, Ordering::Release),
        Feed::FocusOrTitle => bridge.focus.store(true, Ordering::Release),
        Feed::Locked => bridge.desired.locked.store(true, Ordering::Release),
        Feed::Unlocked => bridge.desired.locked.store(false, Ordering::Release),
        Feed::WillSleep => bridge.desired.sleeping.store(true, Ordering::Release),
        Feed::DidWake => bridge.desired.sleeping.store(false, Ordering::Release),
        Feed::ScreensSleep => bridge.desired.displays.store(true, Ordering::Release),
        Feed::ScreensWake => bridge.desired.displays.store(false, Ordering::Release),
    }
    wake(&bridge.wake);
}

fn feed_for_name(name: &NSString) -> Option<Feed> {
    // SAFETY: each `NSWorkspace` symbol is a process-lifetime constant.
    // Comparison uses the string; the notification payload is not read.
    unsafe {
        if name.isEqualToString(NSWorkspaceDidActivateApplicationNotification) {
            return Some(Feed::AppActivated);
        }
        if name.isEqualToString(NSWorkspaceActiveSpaceDidChangeNotification) {
            return Some(Feed::SpaceChanged);
        }
        if name.isEqualToString(NSWorkspaceWillSleepNotification) {
            return Some(Feed::WillSleep);
        }
        if name.isEqualToString(NSWorkspaceDidWakeNotification) {
            return Some(Feed::DidWake);
        }
        if name.isEqualToString(NSWorkspaceScreensDidSleepNotification) {
            return Some(Feed::ScreensSleep);
        }
        if name.isEqualToString(NSWorkspaceScreensDidWakeNotification) {
            return Some(Feed::ScreensWake);
        }
    }
    if name.isEqualToString(ns_string!(LOCKED_NOTE)) {
        return Some(Feed::Locked);
    }
    if name.isEqualToString(ns_string!(UNLOCKED_NOTE)) {
        return Some(Feed::Unlocked);
    }
    None
}

fn wake(slot: &AtomicUsize) {
    let raw = slot.load(Ordering::Acquire);
    let Some(ptr) = NonNull::new(raw as *mut CFRunLoop) else {
        return;
    };
    // SAFETY: the trigger thread published this pointer from `CFRunLoop::current`
    // and does not drop that run loop until `Drop` has finished waking it and
    // the thread has been released. `CFRunLoopWakeUp` may run on any thread.
    unsafe {
        CFRunLoop::wake_up(ptr.as_ref());
    }
}

fn default_mode() -> Option<&'static CFRunLoopMode> {
    // SAFETY: `kCFRunLoopDefaultMode` is a process-lifetime Core Foundation
    // constant. It is already a reference, so this does not reborrow it.
    unsafe { kCFRunLoopDefaultMode }
}

fn input_age_ms() -> i64 {
    // `kCGAnyInputEventType` is not in the bindings. The header defines it as
    // `~0`. This returns a duration. It does not install an event tap.
    let seconds = CGEventSource::seconds_since_last_event_type(
        CGEventSourceStateID::HIDSystemState,
        CGEventType(u32::MAX),
    );
    age_from_seconds(seconds)
}

fn screen_is_locked() -> bool {
    let mut token = 0;
    let mut state = 0_u64;
    let name = c"com.apple.screenIsLocked";
    // SAFETY: `name` is a NUL-terminated literal. `token` and `state` are
    // writable outputs. A non-zero status is reported as locked so a failed
    // read does not capture.
    let registered = unsafe { notify_register_check(name.as_ptr(), &raw mut token) };
    if registered != 0 {
        return true;
    }
    // SAFETY: `token` was returned by the successful register above; `state` is a writable u64.
    let read = unsafe { notify_get_state(token, &raw mut state) };
    // SAFETY: `token` is the value just returned by a successful register.
    unsafe {
        notify_cancel(token);
    }
    read != 0 || state != 0
}

fn main_display_asleep() -> bool {
    CGDisplayIsAsleep(CGMainDisplayID())
}

fn create_observer(pid: i32) -> Option<CFRetained<AXObserver>> {
    let mut raw: *mut AXObserver = std::ptr::null_mut();
    // `out` points at `raw`. `AXObserverCreate` writes the +1 observer there.
    let out = NonNull::new(&raw mut raw)?;
    // SAFETY: `on_focus` only sets a flag. `out` points at the live `raw` slot.
    let err = unsafe { AXObserver::create(pid, Some(on_focus), out) };
    if err != AXError::Success {
        return None;
    }
    let ptr = NonNull::new(raw)?;
    // SAFETY: on success, `AXObserverCreate` returns a +1 observer.
    Some(unsafe { CFRetained::from_raw(ptr) })
}

fn app_element(pid: i32) -> Option<CFRetained<AXUIElement>> {
    extern "C-unwind" {
        fn AXUIElementCreateApplication(pid: i32) -> Option<NonNull<AXUIElement>>;
    }
    // SAFETY: a non-null return is a +1 application element for `pid`.
    let ptr = unsafe { AXUIElementCreateApplication(pid) }?;
    // SAFETY: `ptr` is the +1 element `AXUIElementCreateApplication` returned; `from_raw` takes over that reference once.
    Some(unsafe { CFRetained::from_raw(ptr) })
}

fn observer_source(observer: &AXObserver) -> Option<CFRetained<CFRunLoopSource>> {
    extern "C-unwind" {
        fn AXObserverGetRunLoopSource(observer: &AXObserver) -> Option<NonNull<CFRunLoopSource>>;
    }
    // SAFETY: `observer` is live. A non-null source is owned by the observer;
    // `retain` takes a +1 so this thread can remove it later.
    let ptr = unsafe { AXObserverGetRunLoopSource(observer) }?;
    // SAFETY: the observer owns the source; `retain` adds the +1 this thread releases when it removes the source.
    Some(unsafe { CFRetained::retain(ptr) })
}

fn park_until_drop_finished(shutdown: &Shutdown) {
    let mut state = lock(&shutdown.state);
    state.thread_parked = true;
    shutdown.cv.notify_one();
    while !state.wake_finished {
        state = shutdown.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
}

fn wait_parked(shutdown: &Shutdown) {
    let mut state = lock(&shutdown.state);
    let deadline = Instant::now() + STOP_TIMEOUT;
    while !state.thread_parked {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let (guard, _) = shutdown
            .cv
            .wait_timeout(state, deadline.saturating_duration_since(now))
            .unwrap_or_else(PoisonError::into_inner);
        state = guard;
    }
}

fn clamp_idle(interval: Duration) -> Duration {
    Duration::from_secs(interval.as_secs().clamp(5, 600))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::pin::Pin;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    use aftersight_capture::{SystemState, Trigger, TriggerKind, TriggerSource};
    use futures_core::Stream;
    use objc2_foundation::ns_string;

    use super::{
        default_mode, feed_for_name, front_layer_refuses_capture, front_owner, front_pid,
        input_age_ms, main_display_asleep, screen_is_locked, AxWatch, Bridge, Holds,
        MacTriggerSource, Shutdown, LOCKED_NOTE, UNLOCKED_NOTE,
    };
    use crate::trigger::Feed;

    #[test]
    fn disk_pressure_keeps_every_decision_except_idle() {
        use crate::trigger::Decision;
        let idle = Decision::Capture(TriggerKind::Idle);
        let switched = Decision::Capture(TriggerKind::AppSwitch);
        assert!(!super::keep_when_idle_captures_are_off(idle));
        assert!(super::keep_when_idle_captures_are_off(switched));
        assert!(super::keep_when_idle_captures_are_off(Decision::Pause));
        assert!(super::keep_when_idle_captures_are_off(Decision::Resume));
    }

    #[test]
    fn a_front_layer_zero_window_with_sharing_none_is_protected() {
        assert!(front_layer_refuses_capture(&[(25, 0), (0, 0), (0, 1)]));
        assert!(!front_layer_refuses_capture(&[(0, 1)]));
        assert!(!front_layer_refuses_capture(&[(3, 0), (0, 1)]));
        assert!(!front_layer_refuses_capture(&[]));
    }

    #[test]
    fn front_window_is_the_first_layer_zero_owner() {
        assert_eq!(front_owner([(7, 25), (9, 0), (3, 0)]), Some(9));
        assert_eq!(front_owner([(417, 2000), (417, 1999)]), None);
        assert_eq!(front_owner([(0, 0), (4, 0)]), Some(4));
    }

    #[test]
    fn workspace_and_lock_names_map_to_feeds() {
        use objc2_app_kit::{
            NSWorkspaceActiveSpaceDidChangeNotification,
            NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidWakeNotification,
            NSWorkspaceScreensDidSleepNotification, NSWorkspaceScreensDidWakeNotification,
            NSWorkspaceWillSleepNotification,
        };
        // SAFETY: the names are process-lifetime constants. The test only compares them.
        unsafe {
            assert_eq!(
                feed_for_name(NSWorkspaceDidActivateApplicationNotification),
                Some(Feed::AppActivated)
            );
            assert_eq!(
                feed_for_name(NSWorkspaceActiveSpaceDidChangeNotification),
                Some(Feed::SpaceChanged)
            );
            assert_eq!(feed_for_name(NSWorkspaceWillSleepNotification), Some(Feed::WillSleep));
            assert_eq!(feed_for_name(NSWorkspaceDidWakeNotification), Some(Feed::DidWake));
            assert_eq!(
                feed_for_name(NSWorkspaceScreensDidSleepNotification),
                Some(Feed::ScreensSleep)
            );
            assert_eq!(
                feed_for_name(NSWorkspaceScreensDidWakeNotification),
                Some(Feed::ScreensWake)
            );
        }
        assert_eq!(feed_for_name(ns_string!(LOCKED_NOTE)), Some(Feed::Locked));
        assert_eq!(feed_for_name(ns_string!(UNLOCKED_NOTE)), Some(Feed::Unlocked));
        assert_eq!(feed_for_name(ns_string!("com.apple.something-else")), None);
    }

    #[test]
    fn input_age_and_lock_queries_return() {
        assert!(input_age_ms() >= 0);
        assert!(front_pid().is_some_and(|pid| pid > 0));
        let _ = screen_is_locked();
        let _ = main_display_asleep();
        assert!(default_mode().is_some());
    }

    #[test]
    fn source_starts_and_stops() {
        let locked = screen_is_locked();
        let asleep = main_display_asleep();
        let source = MacTriggerSource::start(Duration::from_secs(30));
        assert_eq!(source.is_screen_locked(), locked);
        assert!(!source.is_sleeping());
        assert_eq!(source.is_paused(), locked || asleep);
        let mut triggers = source.triggers();
        let mut session = source.session();
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let _ = Pin::new(&mut triggers).poll_next(&mut context);
        let _ = Pin::new(&mut session).poll_next(&mut context);
        drop(session);
        drop(triggers);
        drop(source);
    }

    #[test]
    fn focus_watch_on_this_process_detaches() {
        let bridge = Arc::new(Bridge {
            desired: Holds::new(false, false),
            published: Holds::new(false, false),
            app: AtomicBool::new(false),
            focus: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            idle_captures: AtomicBool::new(true),
            wake: AtomicUsize::new(0),
            shutdown: Shutdown::new(),
        });
        let pid = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
        let watch =
            AxWatch::attach(pid, Arc::as_ptr(&bridge).cast::<c_void>().cast_mut(), default_mode());
        drop(watch);
    }

    /// Switches three apps ten times and, when Safari has a window, two tabs.
    ///
    /// Idle-after-60s is not observable here: this process cannot age the HID
    /// clock without an event tap. The scripted feed covers that case.
    #[test]
    #[ignore = "activates other apps and may change the Safari tab"]
    fn live_app_switch_and_safari_tabs() {
        let front = front_app_name();
        let _restore = RestoreFront(front.clone());
        let source = MacTriggerSource::start(Duration::from_secs(600));
        let _ = drain(&source, Duration::from_millis(400));
        let apps = ["TextEdit", "Calculator", "Preview"];
        for step in 0..10 {
            let status = Command::new("open").args(["-a", apps[step % apps.len()]]).status();
            assert!(status.expect("open").success(), "open failed");
            std::thread::sleep(Duration::from_millis(450));
        }
        let switches = drain(&source, Duration::from_millis(800));
        let app_switches =
            switches.iter().filter(|trigger| trigger.kind == TriggerKind::AppSwitch).count();
        eprintln!("app_switches={app_switches} total={}", switches.len());
        assert!(
            (7..=15).contains(&app_switches),
            "expected about 10 AppSwitch triggers, got {app_switches}"
        );

        let trusted = crate::accessibility_trusted();
        let tabs = safari_tab_switch();
        std::thread::sleep(Duration::from_millis(800));
        let focus = drain(&source, Duration::from_millis(800));
        let window_focus =
            focus.iter().filter(|trigger| trigger.kind == TriggerKind::WindowFocus).count();
        eprintln!("accessibility_trusted={trusted} safari={tabs} window_focus={window_focus}");
        if trusted && tabs == "switched" {
            assert!(window_focus >= 1, "tab switch produced no WindowFocus trigger");
        }

        drop(source);
    }

    struct RestoreFront(String);

    impl Drop for RestoreFront {
        fn drop(&mut self) {
            if !self.0.is_empty() {
                let _ = Command::new("open").args(["-a", &self.0]).status();
            }
        }
    }

    fn drain(source: &MacTriggerSource, budget: Duration) -> Vec<Trigger> {
        let mut stream = source.triggers();
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let start = Instant::now();
        let mut triggers = Vec::new();
        while start.elapsed() < budget {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(trigger)) => triggers.push(trigger),
                Poll::Ready(None) => break,
                Poll::Pending => std::thread::sleep(Duration::from_millis(40)),
            }
        }
        triggers
    }

    fn front_app_name() -> String {
        let output = Command::new("osascript")
            .args([
                "-e",
                "tell application \"System Events\" to get name of first application process whose frontmost is true",
            ])
            .output();
        let Ok(output) = output else {
            return String::new();
        };
        String::from_utf8(output.stdout).unwrap_or_default().trim().to_owned()
    }

    fn safari_tab_switch() -> &'static str {
        let script = r#"
            tell application "System Events"
                if not (exists process "Safari") then return "absent"
            end tell
            tell application "Safari"
                if (count of windows) is 0 then return "no-window"
                tell front window
                    if (count of tabs) < 2 then
                        make new tab with properties {URL:"about:blank"}
                        set made to true
                    else
                        set made to false
                    end if
                    set current tab to tab 2
                    delay 0.3
                    set current tab to tab 1
                    if made then close tab 2
                end tell
            end tell
            return "switched"
        "#;
        let output = Command::new("osascript").args(["-e", script]).output();
        let Ok(output) = output else {
            return "error";
        };
        let text = String::from_utf8(output.stdout).unwrap_or_default();
        if text.contains("switched") {
            "switched"
        } else if text.contains("absent") {
            "absent"
        } else if text.contains("no-window") {
            "no-window"
        } else {
            "error"
        }
    }
}
