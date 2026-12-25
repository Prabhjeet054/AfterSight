//! AT-SPI2 over D-Bus (the `atspi` crate on zbus): which app is focused,
//! which apps have a showing window, focus triggers, and the focused
//! window's text.
//!
//! - [`AtspiHub`] runs on its own thread: it listens for `window:activate`
//!   and `object:state-changed:focused` (never keyboard or mouse events: no
//!   device-event listeners are registered), and every
//!   [`SCAN_EVERY`] scans the registry's applications for showing,
//!   non-iconified top-level windows. It answers [`AppsOs::view`] from that
//!   state without blocking.
//! - [`AtspiReader`] reads the focused frame's subtree breadth-first with
//!   concurrent calls per level, within the deadline. It asks for an
//!   accessible's text only when [`wants_text`] is true for its role, which
//!   it never is for `PASSWORD_TEXT`.
//! - Accessibility off (`org.a11y.Status.IsEnabled` false) is reported as
//!   [`NO_AX`]; reads and the app view then say nothing, and the Wayland
//!   exclusion rule falls back to running processes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use atspi::connection::AccessibilityConnection;
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt as _};
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::text::TextProxy;
use atspi::{CoordType, Event, ObjectRefOwned, State};
use futures_util::StreamExt as _;

use super::procs;
use crate::atspi_walk::{
    walk, wants_text, AxNode, AxTree, HitPicker, WalkLimits, WalkMeta, Walked,
};
use crate::browsers;
use crate::model::{AppIdentity, AppsView, Coverage, FocusedRead, OsEvent, Rect, TextOs};

/// The error for "accessibility is off" (as `adapters::NO_AX`).
pub const NO_AX: &str = "accessibility is off";
/// How often the showing windows are rescanned.
pub const SCAN_EVERY: Duration = Duration::from_secs(2);
/// A scan older than this no longer counts as knowing visibility.
const SCAN_STALE: Duration = Duration::from_secs(10);
/// Concurrent D-Bus calls per level of the text fetch.
const FETCH_WIDTH: usize = 48;
/// One D-Bus call's limit inside a scan.
const CALL_LIMIT: Duration = Duration::from_millis(800);
/// How often a batch of node reads checks the read's deadline.
const EXPIRY_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Debug)]
struct Focus {
    app: AppIdentity,
    frame: ObjectRefOwned,
}

#[derive(Default)]
struct State_ {
    enabled: bool,
    focus: Option<Focus>,
    visible: Vec<AppIdentity>,
    /// Every app registered on the bus at the last scan.
    observed: Vec<AppIdentity>,
    /// Claimants when focus is ambiguous.
    maybe_focused: Vec<AppIdentity>,
    private_visible: bool,
    scanned: Option<Instant>,
    identities: HashMap<String, AppIdentity>,
}

/// The AT-SPI state the screen and trigger sources share.
pub struct AtspiHub {
    state: Mutex<State_>,
    /// The compositor's focused pid, where it says (KDE).
    hint: Mutex<Option<super::toplevel::FocusHint>>,
    events: Mutex<Option<Sender<OsEvent>>>,
    stop: AtomicBool,
}

impl AtspiHub {
    /// Starts the listener thread. It keeps retrying the accessibility bus,
    /// so turning accessibility on later is picked up.
    #[must_use]
    pub fn start() -> (Arc<Self>, Receiver<OsEvent>) {
        let (tx, rx) = channel();
        let hub = Arc::new(Self {
            state: Mutex::new(State_::default()),
            hint: Mutex::new(None),
            events: Mutex::new(Some(tx)),
            stop: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&hub);
        let spawned =
            std::thread::Builder::new().name("aftersight-atspi-hub".to_owned()).spawn(move || {
                let Ok(runtime) =
                    tokio::runtime::Builder::new_current_thread().enable_all().build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    loop {
                        let Some(hub) = weak.upgrade() else { return };
                        if hub.stop.load(Ordering::Acquire) {
                            return;
                        }
                        let enabled = accessibility_on().await;
                        hub.lock().enabled = enabled;
                        if enabled {
                            if let Ok(Ok(conn)) = tokio::time::timeout(
                                Duration::from_secs(5),
                                AccessibilityConnection::new(),
                            )
                            .await
                            {
                                hub.serve(&conn).await;
                            }
                            hub.lock().enabled = false;
                        }
                        drop(hub);
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                });
            });
        if spawned.is_err() {
            tracing::warn!("the AT-SPI listener could not start");
        }
        (hub, rx)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State_> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, event: OsEvent) {
        if let Some(tx) = self.events.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = tx.send(event);
        }
    }

    /// Lets the compositor's focused pid settle which of several `active`
    /// frames has focus.
    pub fn set_focus_hint(&self, hint: super::toplevel::FocusHint) {
        *self.hint.lock().unwrap_or_else(PoisonError::into_inner) = Some(hint);
    }

    fn compositor_focus(&self) -> Option<super::toplevel::FocusedWindow> {
        let hint = self.hint.lock().unwrap_or_else(PoisonError::into_inner).clone();
        hint.and_then(|hint| hint())
    }

    fn hinted_pid(&self) -> Option<u32> {
        self.compositor_focus().map(|window| window.pid).filter(|&pid| pid != 0)
    }

    /// A sender for other trigger sources (the compositor's window list).
    #[must_use]
    pub fn sender(&self) -> Option<Sender<OsEvent>> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// True while accessibility is on and the bus is connected.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// The focused frame, for the reader.
    fn focus(&self) -> Option<Focus> {
        self.lock().focus.clone()
    }

    async fn serve(&self, conn: &AccessibilityConnection) {
        // Window activation and focus only. No keyboard or mouse listeners.
        let _ = conn.register_event::<atspi::events::WindowEvents>().await;
        let _ = conn.register_event::<atspi::events::object::StateChangedEvent>().await;
        let mut events = std::pin::pin!(conn.event_stream());
        let mut scan = tokio::time::interval(SCAN_EVERY);
        let mut status = tokio::time::interval(Duration::from_secs(10));
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            tokio::select! {
                event = events.next() => {
                    let Some(Ok(event)) = event else {
                        if event.is_none() { return; }
                        continue;
                    };
                    self.on_event(conn, event).await;
                }
                _ = scan.tick() => self.scan(conn).await,
                _ = status.tick() => {
                    if !accessibility_on().await {
                        return;
                    }
                }
            }
        }
    }

    async fn on_event(&self, conn: &AccessibilityConnection, event: Event) {
        if let Event::Window(atspi::events::WindowEvents::Activate(activated)) = event {
            let frame = activated.item.clone();
            // KDE sends `window:activate` for both windows of a switch, in
            // either order; only the one that holds `active` now has focus.
            if !still_active(conn, &frame).await {
                return;
            }
            let bus = frame.name_as_str().unwrap_or_default().to_owned();
            let app = self.identity(conn, &frame).await;
            // The same key as the compositor's window list and X11 (the
            // pid), so one switch reported by both is one app switch.
            let key = if app.pid != 0 { app.pid.to_string() } else { bus };
            let mut state = self.lock();
            // GNOME's shell stage (the Alt+Tab popup, the overview): no app
            // has focus until the next app's own activation, which follows
            // within milliseconds on a switch. Not a switch by itself.
            if app.is_desktop_shell() {
                state.focus = None;
                state.maybe_focused.clear();
                return;
            }
            // An X11 window under GNOME's frame helper: an app not on the bus
            // has focus, which is "unknown", not the helper.
            state.focus = if app.is_frame_helper() { None } else { Some(Focus { app, frame }) };
            state.maybe_focused.clear();
            drop(state);
            self.emit(OsEvent::Activated { app: key });
        } else if let Event::Object(atspi::events::ObjectEvents::StateChanged(changed)) = event {
            if changed.state == State::Focused && changed.enabled {
                // Focus moving inside the focused app only: the shell's
                // Alt+Tab popup and background apps also move theirs.
                let inside = self.lock().focus.as_ref().is_some_and(|focus| {
                    focus.frame.name_as_str().is_some()
                        && focus.frame.name_as_str() == changed.item.name_as_str()
                });
                if inside {
                    self.emit(OsEvent::Focus);
                }
            } else if changed.state == State::Active && !changed.enabled {
                // The focused frame lost `active`: focus went to another
                // frame (its own event follows) or to an app not on the bus.
                // Until we know which, nothing covered is focused.
                let mut state = self.lock();
                if state.focus.as_ref().is_some_and(|focus| focus.frame == changed.item) {
                    state.focus = None;
                }
            }
        }
    }

    /// The identity of the app owning `object`: the process behind its bus
    /// name, plus the app's accessible name. Cached per bus name once both
    /// are known.
    async fn identity(
        &self,
        conn: &AccessibilityConnection,
        object: &ObjectRefOwned,
    ) -> AppIdentity {
        let bus = object.name_as_str().unwrap_or_default().to_owned();
        if let Some(known) = self.lock().identities.get(&bus) {
            return known.clone();
        }
        let pid = match zbus5::fdo::DBusProxy::new(conn.connection()).await {
            Ok(proxy) => match zbus5::names::BusName::try_from(bus.as_str()) {
                Ok(name) => {
                    tokio::time::timeout(CALL_LIMIT, proxy.get_connection_unix_process_id(name))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(0)
                }
                Err(_) => 0,
            },
            Err(_) => 0,
        };
        let name = app_name(conn, &bus).await.unwrap_or_default();
        let app = procs::identity(pid, std::slice::from_ref(&name), &name);
        // A lookup that timed out (a busy app, the bus at start-up) is
        // asked again next time rather than kept as an unknown app.
        if pid != 0 && !name.is_empty() {
            self.lock().identities.insert(bus, app.clone());
        }
        app
    }

    /// Showing, non-iconified top-level windows of every registered app,
    /// and the active one.
    async fn scan(&self, conn: &AccessibilityConnection) {
        let Ok(Ok(root)) =
            tokio::time::timeout(CALL_LIMIT, conn.root_accessible_on_registry()).await
        else {
            return;
        };
        let Ok(Ok(apps)) = tokio::time::timeout(CALL_LIMIT, root.get_children()).await else {
            return;
        };
        let mut visible = Vec::new();
        let mut observed = Vec::new();
        let mut private_visible = false;
        let mut active: Vec<Focus> = Vec::new();
        for app_ref in apps {
            let Ok(app_proxy) = app_ref.as_accessible_proxy(conn.connection()).await else {
                continue;
            };
            let Ok(Ok(windows)) = tokio::time::timeout(CALL_LIMIT, app_proxy.get_children()).await
            else {
                continue;
            };
            let app_identity = self.identity(conn, &app_ref).await;
            // Its frames are other (X11) apps' windows, which stay unseen.
            // The shell's stage is `active` beside the focused window.
            if app_identity.is_frame_helper() || app_identity.is_desktop_shell() {
                continue;
            }
            if !observed.contains(&app_identity) {
                observed.push(app_identity.clone());
            }
            let mut identity: Option<AppIdentity> = Some(app_identity);
            for window in windows {
                let Ok(proxy) = window.as_accessible_proxy(conn.connection()).await else {
                    continue;
                };
                let Ok(Ok(states)) = tokio::time::timeout(CALL_LIMIT, proxy.get_state()).await
                else {
                    continue;
                };
                if !states.contains(State::Showing) || states.contains(State::Iconified) {
                    continue;
                }
                let app = if let Some(app) = &identity {
                    app.clone()
                } else {
                    let app = self.identity(conn, &window).await;
                    identity = Some(app.clone());
                    app
                };
                let title = tokio::time::timeout(CALL_LIMIT, proxy.name())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                private_visible |= browsers::private_title(&app, &title);
                if states.contains(State::Active) {
                    active.push(Focus { app: app.clone(), frame: window.clone() });
                }
                if !visible.iter().any(|known: &AppIdentity| known.same_app(&app)) {
                    visible.push(app);
                }
            }
        }
        let hinted = self.hinted_pid();
        let mut state = self.lock();
        state.visible = visible;
        state.observed = observed;
        state.private_visible = private_visible;
        state.scanned = Some(Instant::now());
        // One active frame: focus. Several (KDE's on-screen keyboard keeps
        // `active`): the last `window:activate` among them wins, else focus
        // is ambiguous. None: an app not on the bus, or the desktop, has
        // focus; say so rather than keep the last one.
        let last = state.focus.take();
        state.maybe_focused.clear();
        state.focus = match active.len() {
            0 => None,
            1 => active.pop(),
            _ => {
                let by_hint = hinted
                    .and_then(|pid| active.iter().position(|a| a.app.pid == pid))
                    .map(|index| active.swap_remove(index));
                let kept = by_hint
                    .or_else(|| last.filter(|last| active.iter().any(|a| a.frame == last.frame)));
                if kept.is_none() {
                    state.maybe_focused = active.into_iter().map(|a| a.app).collect();
                }
                kept
            }
        };
    }

    /// The Wayland app view's AT-SPI part.
    #[must_use]
    pub fn view(&self) -> AppsView {
        let state = self.lock();
        let fresh = state.enabled && state.scanned.is_some_and(|at| at.elapsed() < SCAN_STALE);
        AppsView {
            focused: if fresh { state.focus.as_ref().map(|f| f.app.clone()) } else { None },
            maybe_focused: if fresh { state.maybe_focused.clone() } else { Vec::new() },
            visible: if fresh { state.visible.clone() } else { Vec::new() },
            coverage: if fresh {
                Coverage::Observed(state.observed.clone())
            } else {
                Coverage::None
            },
            running: Vec::new(),
            private_visible: fresh && state.private_visible,
        }
    }
}

impl Drop for AtspiHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Accessibility is on when `org.a11y.Status.IsEnabled` is true (set by
/// assistive tools and KDE's setting) or GNOME's `toolkit-accessibility`
/// key is, read through the Settings portal. at-spi2-core 2.62 does not
/// mirror the key into `IsEnabled`, so both are read.
async fn accessibility_on() -> bool {
    if matches!(
        tokio::time::timeout(CALL_LIMIT, atspi::connection::read_session_accessibility()).await,
        Ok(Ok(true))
    ) {
        return true;
    }
    let read = async {
        let conn = zbus5::Connection::session().await.ok()?;
        let reply = conn
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Settings"),
                "ReadOne",
                &("org.gnome.desktop.interface", "toolkit-accessibility"),
            )
            .await
            .ok()?;
        let value: zbus5::zvariant::OwnedValue = reply.body().deserialize().ok()?;
        bool::try_from(&*value).ok()
    };
    matches!(tokio::time::timeout(CALL_LIMIT, read).await, Ok(Some(true)))
}

async fn app_name(conn: &AccessibilityConnection, bus: &str) -> Option<String> {
    let proxy = AccessibleProxy::builder(conn.connection())
        .destination(bus.to_owned())
        .ok()?
        .path("/org/a11y/atspi/accessible/root")
        .ok()?
        .cache_properties(zbus5::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?;
    tokio::time::timeout(CALL_LIMIT, proxy.name()).await.ok()?.ok().filter(|name| !name.is_empty())
}

/// The text half on Linux: reads the focused frame through AT-SPI.
pub struct AtspiReader {
    hub: Arc<AtspiHub>,
    runtime: tokio::runtime::Runtime,
    conn: Option<AccessibilityConnection>,
    /// Screen extents are trusted (X11). On Wayland they are not.
    coords_reliable: bool,
}

impl AtspiReader {
    /// A reader sharing `hub`'s focus state. Call on the text worker.
    pub fn new(hub: Arc<AtspiHub>, coords_reliable: bool) -> Result<Self, &'static str> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "could not start the AT-SPI runtime")?;
        Ok(Self { hub, runtime, conn: None, coords_reliable })
    }
}

impl TextOs for AtspiReader {
    fn without_accessibility(&self) -> Option<FocusedRead> {
        self.hub.compositor_focus().map(|window| {
            let app =
                procs::identity(window.pid, std::slice::from_ref(&window.app_id), &window.app_id);
            let private_window = browsers::private_title(&app, &window.title);
            FocusedRead {
                app,
                title: window.title,
                walked: Walked { private_window, ..Walked::default() },
            }
        })
    }

    fn read(
        &mut self,
        expired: &dyn Fn() -> bool,
        hits: Option<HitPicker<'_>>,
    ) -> Result<Option<FocusedRead>, &'static str> {
        if !self.hub.enabled() {
            self.conn = None;
            return Err(NO_AX);
        }
        let Some(focus) = self.hub.focus() else {
            // No focused frame on the bus (an X11 window, an app without
            // accessibility): the compositor may still name the window. No
            // text is read; OCR reads the picture.
            return Ok(self.without_accessibility());
        };
        if self.conn.is_none() {
            let conn = self.runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(2), AccessibilityConnection::new()).await
            });
            self.conn = Some(
                conn.map_err(|_| "the accessibility bus did not answer")?
                    .map_err(|_| "could not connect to the accessibility bus")?,
            );
        }
        let conn = self.conn.as_ref().ok_or("could not connect to the accessibility bus")?;
        let coords = self.coords_reliable;
        let tree = self.runtime.block_on(fetch(
            conn,
            &focus.frame,
            WalkLimits::production(),
            expired,
            coords,
        ));
        let tree = match tree {
            Ok(tree) => tree,
            Err(why) => {
                // A dead connection is rebuilt on the next read.
                self.conn = None;
                return Err(why);
            }
        };
        let title = tree.nodes.first().map_or_else(String::new, |frame| frame.name.clone());
        let walked = walk(
            &tree,
            &WalkMeta { app: &focus.app, title: &title, limits: WalkLimits::production() },
            hits,
        );
        Ok(Some(FocusedRead { app: focus.app, title, walked }))
    }
}

/// Fetches `frame`'s subtree breadth-first.
async fn fetch(
    conn: &AccessibilityConnection,
    frame: &ObjectRefOwned,
    limits: WalkLimits,
    expired: &dyn Fn() -> bool,
    coords: bool,
) -> Result<AxTree, &'static str> {
    let mut tree = AxTree::default();
    let mut level: Vec<(ObjectRefOwned, Option<usize>)> = vec![(frame.clone(), None)];
    let mut depth = 0_u32;
    while !level.is_empty() {
        if expired() {
            tree.truncated = true;
            break;
        }
        let room = limits.nodes.saturating_sub(tree.nodes.len());
        if room == 0 {
            tree.truncated = true;
            break;
        }
        if level.len() > room {
            level.truncate(room);
            tree.truncated = true;
        }
        let mut next = Vec::new();
        for chunk in level.chunks(FETCH_WIDTH) {
            if expired() {
                tree.truncated = true;
                break;
            }
            // A slow app must not hold the read past its deadline: the
            // batch is abandoned when it expires and the tree so far is kept.
            let batch = futures_util::future::join_all(
                chunk.iter().map(|(object, _)| fetch_node(conn, object, coords)),
            );
            let mut batch = std::pin::pin!(batch);
            let fetched = loop {
                tokio::select! {
                    fetched = &mut batch => break Some(fetched),
                    () = tokio::time::sleep(EXPIRY_POLL) => {
                        if expired() {
                            break None;
                        }
                    }
                }
            };
            let Some(fetched) = fetched else {
                if depth == 0 {
                    return Err("the focused window did not answer in time");
                }
                // Nothing deeper is read: the walk ends with this level.
                tree.truncated = true;
                next.clear();
                break;
            };
            for ((_, parent), result) in chunk.iter().zip(fetched) {
                let Some((mut node, children)) = result else {
                    if depth == 0 {
                        return Err("the focused window did not answer");
                    }
                    continue;
                };
                node.depth = depth;
                let index = tree.nodes.len();
                tree.nodes.push(node);
                if let Some(parent) = parent {
                    tree.nodes[*parent].children.push(index);
                }
                if depth < limits.depth {
                    next.extend(children.into_iter().map(|child| (child, Some(index))));
                } else if !children.is_empty() {
                    tree.truncated = true;
                }
            }
        }
        level = next;
        depth += 1;
    }
    Ok(tree)
}

/// One node: role, name, id, states and children together; then its text
/// (only when `wants_text(role)`, so never for `PASSWORD_TEXT`) and, when
/// trusted, its extents.
async fn fetch_node(
    conn: &AccessibilityConnection,
    object: &ObjectRefOwned,
    coords: bool,
) -> Option<(AxNode, Vec<ObjectRefOwned>)> {
    if object.is_null() {
        return None;
    }
    let proxy = object.as_accessible_proxy(conn.connection()).await.ok()?;
    let (role, name, states, children, id) = tokio::time::timeout(CALL_LIMIT, async {
        futures_util::join!(
            proxy.get_role(),
            proxy.name(),
            proxy.get_state(),
            proxy.get_children(),
            proxy.accessible_id()
        )
    })
    .await
    .ok()?;
    let role = role.ok()? as u32;
    let states = states.unwrap_or_default();
    let mut node = AxNode {
        role,
        name: name.unwrap_or_default(),
        accessible_id: id.unwrap_or_default(),
        focused: states.contains(State::Focused),
        showing: states.contains(State::Showing),
        ..AxNode::default()
    };
    if wants_text(role) {
        let dest = object.name_as_str()?.to_owned();
        if let Ok(text) = TextProxy::builder(conn.connection())
            .destination(dest.clone())
            .ok()?
            .path(object.path_as_str().to_owned())
            .ok()?
            .cache_properties(zbus5::proxy::CacheProperties::No)
            .build()
            .await
        {
            if let Ok(Ok(count)) = tokio::time::timeout(CALL_LIMIT, text.character_count()).await {
                let end =
                    count.clamp(0, i32::try_from(crate::atspi_walk::MAX_CHARS).unwrap_or(i32::MAX));
                if end > 0 {
                    node.text = tokio::time::timeout(CALL_LIMIT, text.get_text(0, end))
                        .await
                        .ok()
                        .and_then(Result::ok);
                }
            }
        }
        if coords && node.text.is_some() {
            if let Ok(component) = ComponentProxy::builder(conn.connection())
                .destination(dest)
                .ok()?
                .path(object.path_as_str().to_owned())
                .ok()?
                .cache_properties(zbus5::proxy::CacheProperties::No)
                .build()
                .await
            {
                if let Ok(Ok((x, y, w, h))) =
                    tokio::time::timeout(CALL_LIMIT, component.get_extents(CoordType::Screen)).await
                {
                    node.rect = (w > 0 && h > 0).then(|| Rect::at(x, y, w, h));
                }
            }
        }
    }
    Some((node, children.unwrap_or_default()))
}

/// Whether `frame` holds the `active` state now. A frame that cannot be
/// asked counts as active (the event is then believed).
async fn still_active(conn: &AccessibilityConnection, frame: &ObjectRefOwned) -> bool {
    let Ok(proxy) = frame.as_accessible_proxy(conn.connection()).await else { return true };
    match tokio::time::timeout(CALL_LIMIT, proxy.get_state()).await {
        Ok(Ok(states)) => states.contains(State::Active),
        _ => true,
    }
}
