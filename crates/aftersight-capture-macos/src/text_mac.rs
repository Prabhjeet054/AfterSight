//! Accessibility text on a dedicated thread.
//!
//! Every `AXUIElement` used here has its messaging timeout set to
//! [`AX_MESSAGING_TIMEOUT_SECONDS`]. The walk itself also stops at the caller's
//! deadline. A hung target costs one messaging timeout, then the pipeline
//! continues. `AXValue` is not read for `AXSecureTextField` or that subrole.

use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::OnceLock;
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use aftersight_capture::{
    hit_nodes, AxSnapshot, CaptureError, LocatedText, ScreenRect, TextSource,
};
use aftersight_config::ScrubLevel;
use aftersight_core::CoreError;
use objc2_app_kit::NSRunningApplication;
use objc2_application_services::{AXError, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    CFBoolean, CFGetTypeID, CFHash, CFRetained, CFString, CFType, CGPoint, CGSize, ConcreteType,
    CFURL,
};
use objc2_foundation::NSString;

use crate::text::{
    capture_located, is_secure, AxNode, TreeCache, WalkLimits, WalkMeta,
    AX_MESSAGING_TIMEOUT_SECONDS,
};
use crate::trigger_mac::front_pid;

/// Reads the focused window on `aftersight-ax`.
///
/// `focused_text` waits until `deadline` and does not call the accessibility
/// API on the caller's thread. Drop joins the worker after the current call
/// returns.
pub struct MacTextSource {
    tx: Mutex<Option<SyncSender<Request>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

struct Request {
    deadline: Instant,
    /// `Some` reads the frames of hit entries at this scrub level.
    level: Option<ScrubLevel>,
    reply: std::sync::mpsc::Sender<Result<LocatedText, CoreError>>,
}

impl MacTextSource {
    /// Start the accessibility worker.
    ///
    /// This does not show a permission prompt and does not read a password.
    #[must_use]
    pub fn start() -> Self {
        let (tx, rx) = sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("aftersight-ax".to_owned())
            .spawn(move || serve(&rx))
            .ok();
        let tx = thread.is_some().then_some(tx);
        Self { tx: Mutex::new(tx), thread: Mutex::new(thread) }
    }
}

impl Drop for MacTextSource {
    fn drop(&mut self) {
        lock(&self.tx).take();
        if let Some(handle) = lock(&self.thread).take() {
            let _ = handle.join();
        }
    }
}

impl TextSource for MacTextSource {
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError> {
        self.request(deadline, None).map(|located| located.snapshot)
    }

    fn located_text(&self, deadline: Instant, level: ScrubLevel) -> Result<LocatedText, CoreError> {
        self.request(deadline, Some(level))
    }
}

impl MacTextSource {
    fn request(
        &self,
        deadline: Instant,
        level: Option<ScrubLevel>,
    ) -> Result<LocatedText, CoreError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CaptureError::deadline_error());
        }
        let tx = lock(&self.tx).clone();
        let Some(tx) = tx else {
            return Err(CaptureError::backend_error());
        };
        let (reply, rx) = std::sync::mpsc::channel();
        match tx.try_send(Request { deadline, level, reply }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(CaptureError::deadline_error()),
            Err(TrySendError::Disconnected(_)) => return Err(CaptureError::backend_error()),
        }
        match rx.recv_timeout(remaining) {
            Ok(result) => result,
            Err(_) => Err(CaptureError::deadline_error()),
        }
    }
}

fn serve(rx: &Receiver<Request>) {
    let mut cache = TreeCache::new();
    let attrs = Rc::new(Attrs::new());
    while let Ok(request) = rx.recv() {
        let result = read_focused(&mut cache, &attrs, request.deadline, request.level);
        let _ = request.reply.send(result);
    }
}

fn read_focused(
    cache: &mut TreeCache,
    attrs: &Rc<Attrs>,
    deadline: Instant,
    level: Option<ScrubLevel>,
) -> Result<LocatedText, CoreError> {
    let unlocated = |snapshot| LocatedText { snapshot, frames: Vec::new() };
    if Instant::now() >= deadline {
        return Err(CaptureError::deadline_error());
    }
    let Some((pid, bundle, name)) = front_application() else {
        return Ok(unlocated(blank("", "")));
    };
    let Some(app) = application(pid) else {
        return Ok(unlocated(blank(&bundle, &name)));
    };
    // SAFETY: `app` is the +1 application element just created. The timeout is
    // the documented per-element messaging budget.
    unsafe {
        let _ = app.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
    }
    if let Some(focused) = element_attr(&app, &attrs.focused) {
        let focused = El::open(focused, Rc::clone(attrs));
        if is_secure(focused.role(), focused.subrole()) {
            let title = window_title(&app, attrs);
            let private_window = title
                .as_deref()
                .is_some_and(|title| crate::text::private_signal(&bundle, title, "", 0));
            return Ok(unlocated(secure_snapshot(&bundle, &name, title, private_window)));
        }
    }
    let Some(window) = window_element(&app, attrs) else {
        return Ok(unlocated(blank(&bundle, &name)));
    };
    let token = window_token(&window);
    let root = El::open(window, Rc::clone(attrs));
    let meta = WalkMeta {
        bundle_id: &bundle,
        app_name: &name,
        pid,
        window_token: token,
        limits: WalkLimits::production(),
    };
    let expired = || Instant::now() >= deadline;
    Ok(match level {
        Some(level) => {
            capture_located(&root, &meta, expired, cache, &|nodes| hit_nodes(nodes, level))
        }
        None => capture_located(&root, &meta, expired, cache, &|_| Vec::new()),
    })
}

fn secure_snapshot(
    bundle: &str,
    name: &str,
    title: Option<String>,
    private_window: bool,
) -> AxSnapshot {
    AxSnapshot {
        bundle_id: bundle.to_owned(),
        app_name: name.to_owned(),
        window_title: title,
        url: None,
        text_nodes: Vec::new(),
        contains_secure_field: true,
        is_private_window: private_window,
        truncated: false,
    }
}

fn blank(bundle: &str, name: &str) -> AxSnapshot {
    AxSnapshot {
        bundle_id: bundle.to_owned(),
        app_name: name.to_owned(),
        window_title: None,
        url: None,
        text_nodes: Vec::new(),
        contains_secure_field: false,
        is_private_window: false,
        truncated: false,
    }
}

/// `AXFocusedWindow` is the application element itself when that app has no
/// key window. Walking it reads the menu bar and no document text. A real
/// window from `AXWindows` is used instead.
fn window_element(app: &AXUIElement, attrs: &Rc<Attrs>) -> Option<CFRetained<AXUIElement>> {
    let focused = element_attr(app, &attrs.focused_window)
        .or_else(|| element_attr(app, &attrs.main_window))
        .filter(|element| document_root(element, attrs));
    if focused.is_some() {
        return focused;
    }
    let Read::Value(value) = read_attr(app, &attrs.windows) else {
        return None;
    };
    array_elements(&value).into_iter().find(|element| document_root(element, attrs))
}

fn document_root(element: &AXUIElement, attrs: &Attrs) -> bool {
    let failed = Cell::new(false);
    let role = string_attr(element, &attrs.role, &failed);
    !failed.get() && !role.is_empty() && role != "AXApplication" && role != "AXMenuBar"
}

fn window_title(app: &AXUIElement, attrs: &Attrs) -> Option<String> {
    let window = element_attr(app, &attrs.focused_window)?;
    let opened = El::open(window, Rc::new(Attrs::new()));
    let title = opened.title().to_owned();
    (!title.is_empty()).then_some(title)
}

fn front_application() -> Option<(i32, String, String)> {
    let pid = front_pid()?;
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let bundle = app.bundleIdentifier().map_or(String::new(), |value| ns_owned(&value));
    let name = app.localizedName().map_or(String::new(), |value| ns_owned(&value));
    Some((pid, bundle, name))
}

fn application(pid: i32) -> Option<CFRetained<AXUIElement>> {
    extern "C-unwind" {
        fn AXUIElementCreateApplication(pid: i32) -> Option<NonNull<AXUIElement>>;
    }
    // SAFETY: a non-null return is a +1 application element for `pid`.
    let ptr = unsafe { AXUIElementCreateApplication(pid) }?;
    // SAFETY: `ptr` is the +1 element `AXUIElementCreateApplication` returned; `from_raw` takes over that reference once.
    Some(unsafe { CFRetained::from_raw(ptr) })
}

fn window_token(element: &AXUIElement) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    // `AXUIElement` is a Core Foundation type. The hash identifies the window
    // for the cache and is not logged.
    CFHash(Some(element.as_ref())).hash(&mut hasher);
    hasher.finish()
}

struct Attrs {
    role: CFRetained<CFString>,
    subrole: CFRetained<CFString>,
    title: CFRetained<CFString>,
    description: CFRetained<CFString>,
    identifier: CFRetained<CFString>,
    value: CFRetained<CFString>,
    children: CFRetained<CFString>,
    focused: CFRetained<CFString>,
    hidden: CFRetained<CFString>,
    url: CFRetained<CFString>,
    position: CFRetained<CFString>,
    size: CFRetained<CFString>,
    focused_window: CFRetained<CFString>,
    main_window: CFRetained<CFString>,
    windows: CFRetained<CFString>,
}

impl Attrs {
    fn new() -> Self {
        Self {
            role: CFString::from_static_str("AXRole"),
            subrole: CFString::from_static_str("AXSubrole"),
            title: CFString::from_static_str("AXTitle"),
            description: CFString::from_static_str("AXDescription"),
            identifier: CFString::from_static_str("AXIdentifier"),
            value: CFString::from_static_str("AXValue"),
            children: CFString::from_static_str("AXChildren"),
            focused: CFString::from_static_str("AXFocused"),
            hidden: CFString::from_static_str("AXHidden"),
            url: CFString::from_static_str("AXURL"),
            position: CFString::from_static_str("AXPosition"),
            size: CFString::from_static_str("AXSize"),
            focused_window: CFString::from_static_str("AXFocusedWindow"),
            main_window: CFString::from_static_str("AXMainWindow"),
            windows: CFString::from_static_str("AXWindows"),
        }
    }
}

struct El {
    element: CFRetained<AXUIElement>,
    attrs: Rc<Attrs>,
    role: String,
    subrole: String,
    title: String,
    description: String,
    identifier: String,
    url_value: Option<String>,
    focused: bool,
    hidden: bool,
    failed: Cell<bool>,
    kids: RefCell<Option<Vec<CFRetained<AXUIElement>>>>,
    value_slot: OnceLock<String>,
}

impl Clone for El {
    fn clone(&self) -> Self {
        Self {
            element: self.element.clone(),
            attrs: Rc::clone(&self.attrs),
            role: self.role.clone(),
            subrole: self.subrole.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            identifier: self.identifier.clone(),
            url_value: self.url_value.clone(),
            focused: self.focused,
            hidden: self.hidden,
            failed: Cell::new(self.failed.get()),
            kids: RefCell::new(None),
            value_slot: OnceLock::new(),
        }
    }
}

impl El {
    fn open(element: CFRetained<AXUIElement>, attrs: Rc<Attrs>) -> Self {
        // SAFETY: `element` is a live accessibility element. 0.25 s is the
        // budget that keeps one wedged call inside the 300 ms walk deadline.
        unsafe {
            let _ = element.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
        }
        let failed = Cell::new(false);
        let role = string_attr(&element, &attrs.role, &failed);
        let subrole = string_attr(&element, &attrs.subrole, &failed);
        let title = string_attr(&element, &attrs.title, &failed);
        let description = string_attr(&element, &attrs.description, &failed);
        let identifier = string_attr(&element, &attrs.identifier, &failed);
        let url_value = string_attr_optional(&element, &attrs.url, &failed);
        let focused = bool_attr(&element, &attrs.focused, &failed);
        let hidden = bool_attr(&element, &attrs.hidden, &failed);
        Self {
            element,
            attrs,
            role,
            subrole,
            title,
            description,
            identifier,
            url_value,
            focused,
            hidden,
            failed,
            kids: RefCell::new(None),
            value_slot: OnceLock::new(),
        }
    }
}

impl AxNode for El {
    fn role(&self) -> &str {
        &self.role
    }
    fn subrole(&self) -> &str {
        &self.subrole
    }
    fn focused(&self) -> bool {
        self.focused
    }
    fn hidden(&self) -> bool {
        self.hidden
    }
    fn title(&self) -> &str {
        &self.title
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn identifier(&self) -> &str {
        &self.identifier
    }
    fn value(&self) -> &str {
        if is_secure(&self.role, &self.subrole) {
            return "";
        }
        self.value_slot.get_or_init(|| string_attr(&self.element, &self.attrs.value, &self.failed))
    }
    fn url(&self) -> Option<&str> {
        self.url_value.as_deref()
    }
    fn failed(&self) -> bool {
        self.failed.get()
    }
    fn child_count(&self) -> usize {
        self.ensure_children();
        self.kids.borrow().as_ref().map_or(0, Vec::len)
    }
    fn child(&self, index: usize) -> Option<Self> {
        self.ensure_children();
        let element = self.kids.borrow().as_ref().and_then(|kids| kids.get(index).cloned())?;
        Some(Self::open(element, Rc::clone(&self.attrs)))
    }
    fn frame(&self) -> Option<ScreenRect> {
        let origin: CGPoint = ax_value(&self.element, &self.attrs.position, AXValueType::CGPoint)?;
        let size: CGSize = ax_value(&self.element, &self.attrs.size, AXValueType::CGSize)?;
        Some(ScreenRect { x: origin.x, y: origin.y, width: size.width, height: size.height })
    }
}

/// An `AXValue` attribute decoded as `T`, which must be the C struct for
/// `kind`: `CGPoint` for `CGPoint`, `CGSize` for `CGSize`.
fn ax_value<T: Copy + Default>(
    element: &AXUIElement,
    name: &CFString,
    kind: AXValueType,
) -> Option<T> {
    let Read::Value(value) = read_attr(element, name) else {
        return None;
    };
    let value = value.downcast_ref::<AXValue>()?;
    // SAFETY: `value` is a live AXValue. Its type is checked before decoding.
    if unsafe { value.r#type() } != kind {
        return None;
    }
    let mut out = T::default();
    // SAFETY: `out` is a `T`, the struct `kind` names, and is writable for
    // its size. `value` reports `kind`, so the copy writes exactly one `T`.
    let ok = unsafe { value.value(kind, NonNull::from(&mut out).cast()) };
    ok.then_some(out)
}

impl El {
    fn ensure_children(&self) {
        if self.kids.borrow().is_some() {
            return;
        }
        let loaded = match read_attr(&self.element, &self.attrs.children) {
            Read::TimedOut => {
                self.failed.set(true);
                Vec::new()
            }
            Read::None => Vec::new(),
            Read::Value(value) => array_elements(&value),
        };
        *self.kids.borrow_mut() = Some(loaded);
    }
}

enum Read {
    None,
    TimedOut,
    Value(CFRetained<CFType>),
}

fn read_attr(element: &AXUIElement, name: &CFString) -> Read {
    let mut slot: *const CFType = ptr::null();
    let out = NonNull::from(&mut slot);
    // SAFETY: `out` points at `slot`. On success the copy is +1 and `slot`
    // owns it. The attribute name is one of the static `AX*` strings. The
    // value's contents are not logged.
    let err = unsafe { element.copy_attribute_value(name, out) };
    if err == AXError::CannotComplete {
        return Read::TimedOut;
    }
    if err != AXError::Success {
        return Read::None;
    }
    let Some(ptr) = NonNull::new(slot.cast_mut()) else {
        return Read::None;
    };
    // SAFETY: `slot` holds the +1 value the successful copy wrote; `from_raw` takes over that reference once.
    Read::Value(unsafe { CFRetained::from_raw(ptr) })
}

fn string_attr(element: &AXUIElement, name: &CFString, failed: &Cell<bool>) -> String {
    match read_attr(element, name) {
        Read::Value(value) => cf_to_string(&value).unwrap_or_default(),
        Read::TimedOut => {
            failed.set(true);
            String::new()
        }
        Read::None => String::new(),
    }
}

fn string_attr_optional(
    element: &AXUIElement,
    name: &CFString,
    failed: &Cell<bool>,
) -> Option<String> {
    match read_attr(element, name) {
        Read::Value(value) => cf_to_string(&value).filter(|text| !text.is_empty()),
        Read::TimedOut => {
            failed.set(true);
            None
        }
        Read::None => None,
    }
}

fn bool_attr(element: &AXUIElement, name: &CFString, failed: &Cell<bool>) -> bool {
    match read_attr(element, name) {
        Read::Value(value) => cf_bool(&value).unwrap_or(false),
        Read::TimedOut => {
            failed.set(true);
            false
        }
        Read::None => false,
    }
}

fn cf_to_string(value: &CFType) -> Option<String> {
    if let Some(text) = value.downcast_ref::<CFString>() {
        return Some(text.to_string());
    }
    value.downcast_ref::<CFURL>().map(|url| url.string().to_string())
}

fn cf_bool(value: &CFType) -> Option<bool> {
    value.downcast_ref::<CFBoolean>().map(CFBoolean::value)
}

fn element_attr(element: &AXUIElement, name: &CFString) -> Option<CFRetained<AXUIElement>> {
    match read_attr(element, name) {
        Read::Value(value) => value.downcast().ok(),
        Read::None | Read::TimedOut => None,
    }
}

fn array_elements(value: &CFType) -> Vec<CFRetained<AXUIElement>> {
    let Some(array) = value.downcast_ref::<objc2_core_foundation::CFArray>() else {
        return Vec::new();
    };
    let mut elements = Vec::new();
    let count = usize::try_from(array.count()).unwrap_or(0);
    for index in 0..count {
        let Ok(position) = isize::try_from(index) else {
            break;
        };
        // SAFETY: `position` is inside `0..count`. The pointer is borrowed from
        // the array, which is alive for this loop.
        let raw = unsafe { array.value_at_index(position) };
        let Some(any) = NonNull::new(raw.cast_mut().cast::<CFType>()) else {
            continue;
        };
        // SAFETY: `any` is a non-null CF object borrowed from the live array.
        // It is viewed as a plain `CFType` until its type id is checked.
        let object = unsafe { any.as_ref() };
        if CFGetTypeID(Some(object)) != AXUIElement::type_id() {
            continue;
        }
        // SAFETY: the type id says this is an accessibility element; `retain`
        // takes a +1 so it outlives the array.
        elements.push(unsafe { CFRetained::retain(any.cast::<AXUIElement>()) });
    }
    elements
}

fn ns_owned(value: &NSString) -> String {
    let ptr = value.UTF8String();
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: `UTF8String` is a NUL-terminated view of `value` for this call.
    // The bytes are copied before `value` is released.
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use objc2_core_foundation::{kCFBooleanFalse, kCFBooleanTrue};

    use aftersight_capture::TextSource;

    use super::{cf_bool, MacTextSource};
    use crate::text::AX_MESSAGING_TIMEOUT_SECONDS;

    #[test]
    fn boolean_attributes_match_the_constants() {
        // SAFETY: `kCFBooleanTrue` is an immutable Core Foundation constant that lives for the process.
        let yes = unsafe { kCFBooleanTrue }.expect("true");
        // SAFETY: `kCFBooleanFalse` is an immutable Core Foundation constant that lives for the process.
        let no = unsafe { kCFBooleanFalse }.expect("false");
        assert_eq!(cf_bool(yes), Some(true));
        assert_eq!(cf_bool(no), Some(false));
        assert!((AX_MESSAGING_TIMEOUT_SECONDS - 0.25).abs() < f32::EPSILON);
    }

    #[test]
    fn source_reads_on_the_worker_and_stops() {
        let source = MacTextSource::start();
        let started = Instant::now();
        let snapshot = source.focused_text(Instant::now() + Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "walk exceeded the deadline budget"
        );
        if let Ok(snapshot) = snapshot {
            let chars: usize = snapshot.text_nodes.iter().map(|node| node.chars().count()).sum();
            assert!(chars <= crate::text::MAX_CHARS);
            if snapshot.contains_secure_field {
                assert_eq!(snapshot.text_nodes, Vec::<String>::new());
                assert!(snapshot.url.is_none());
            }
        }
        drop(source);
    }
}
