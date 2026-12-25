//! X11 backend (x11rb): the focused window through XComposite + XShm, the
//! root window in monitor mode, EWMH window state, `PropertyNotify`
//! triggers and the `MIT-SCREEN-SAVER` idle counter.
//!
//! X11 has no isolation: any client can do all of this (and read
//! keystrokes, which we never do). We read window properties, pixels on a
//! trigger, and one idle timestamp. No XInput, no `XRecord`, no
//! `QueryKeymap`, no key or button event masks (ADR 0012).

use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::screensaver::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xproto::{
    self, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat,
    ImageOrder, MapState, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::procs;
use crate::browsers;
use crate::model::{
    Backend, Frame, GrabError, OsDisplay, OsEvent, Rect, ScreenOs, TriggerOs, WindowInfo,
};
use crate::pixels::{fit, to_rgba, PixelFormat};

mod atoms {
    #![allow(clippy::pub_underscore_fields, missing_docs)]
    x11rb::atom_manager! {
    /// The EWMH atoms we read.
    pub Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _GTK_APPLICATION_ID,
        UTF8_STRING,
    }
    }
}
use atoms::Atoms;

/// Why X11 could not start.
#[derive(Debug)]
pub struct X11Error(pub &'static str);

/// The focused X11 window as the AT-SPI hub's compositor hint: it names
/// the app and title while accessibility is off, and settles which of
/// several `active` frames has focus. Window properties only.
#[must_use]
pub fn focus_hint(screen: Arc<X11Screen>) -> super::toplevel::FocusHint {
    use crate::model::ScreenOs as _;
    Arc::new(move || {
        screen.focused().map(|window| super::toplevel::FocusedWindow {
            app_id: window.app.primary().to_owned(),
            title: window.title,
            pid: window.app.pid,
        })
    })
}

/// The X11 `ScreenOs`.
pub struct X11Screen {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    composite: bool,
    shm: bool,
    lsb_first: bool,
}

/// Fixed text for an X11 failure; no ids, no titles.
fn failed<E>(_: E) -> &'static str {
    "an X11 request failed"
}

impl X11Screen {
    /// Connects to `$DISPLAY` and turns on automatic compositing of the
    /// root's children (offscreen storage only: nothing changes on screen),
    /// so a covered window can still be read by id.
    pub fn connect() -> Result<Self, X11Error> {
        let (conn, screen) = x11rb::connect(None)
            .map_err(|_| X11Error("could not connect to the X server ($DISPLAY)"))?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .map(|s| s.root)
            .ok_or(X11Error("the X server has no such screen"))?;
        let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
        let atoms = Atoms::new(&conn)
            .map_err(|_| X11Error("could not intern atoms"))?
            .reply()
            .map_err(|_| X11Error("could not intern atoms"))?;
        let composite = conn
            .extension_information(x11rb::protocol::composite::X11_EXTENSION_NAME)
            .ok()
            .flatten()
            .is_some()
            && conn.composite_query_version(0, 4).ok().and_then(|c| c.reply().ok()).is_some()
            && conn
                .composite_redirect_subwindows(
                    root,
                    x11rb::protocol::composite::Redirect::AUTOMATIC,
                )
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
        let shm = conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 2));
        Ok(Self { conn, root, atoms, composite, shm, lsb_first })
    }

    fn property(
        &self,
        window: Window,
        atom: u32,
        kind: impl Into<u32>,
        words: u32,
    ) -> Option<xproto::GetPropertyReply> {
        self.conn.get_property(false, window, atom, kind, 0, words).ok()?.reply().ok()
    }

    fn cardinal(&self, window: Window, atom: u32) -> Option<u32> {
        self.property(window, atom, AtomEnum::CARDINAL, 1)?.value32()?.next()
    }

    fn string(&self, window: Window, atom: u32, kind: impl Into<u32>) -> Option<String> {
        let reply = self.property(window, atom, kind, 1024)?;
        (reply.format == 8 && !reply.value.is_empty())
            .then(|| String::from_utf8_lossy(&reply.value).into_owned())
    }

    fn title(&self, window: Window) -> String {
        self.string(window, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)
            .or_else(|| self.string(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING))
            .unwrap_or_default()
    }

    fn active(&self) -> Option<Window> {
        let window = self
            .property(self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 1)?
            .value32()?
            .next()?;
        (window != 0).then_some(window)
    }

    fn info(&self, window: Window, keep_title: bool) -> Option<WindowInfo> {
        let attrs = self.conn.get_window_attributes(window).ok()?.reply().ok()?;
        let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
        let origin = self.conn.translate_coordinates(window, self.root, 0, 0).ok()?.reply().ok()?;
        let pid = self.cardinal(window, self.atoms._NET_WM_PID).unwrap_or(0);
        let mut extra = Vec::new();
        if let Some(gtk) =
            self.string(window, self.atoms._GTK_APPLICATION_ID, self.atoms.UTF8_STRING)
        {
            extra.push(gtk);
        }
        let class =
            self.string(window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING).unwrap_or_default();
        let parts: Vec<String> =
            class.split('\0').filter(|part| !part.is_empty()).map(str::to_owned).collect();
        extra.extend(parts.iter().cloned());
        let app = procs::identity(pid, &extra, parts.last().map_or("", String::as_str));
        let states: Vec<u32> = self
            .property(window, self.atoms._NET_WM_STATE, AtomEnum::ATOM, 64)
            .and_then(|reply| reply.value32().map(Iterator::collect))
            .unwrap_or_default();
        let current = self.cardinal(self.root, self.atoms._NET_CURRENT_DESKTOP);
        let desktop = self.cardinal(window, self.atoms._NET_WM_DESKTOP);
        let elsewhere = matches!((desktop, current), (Some(d), Some(c)) if d != c && d != u32::MAX);
        let title = self.title(window);
        let private = browsers::private_title(&app, &title);
        Some(WindowInfo {
            id: u64::from(window),
            app,
            title: if keep_title { title } else { String::new() },
            rect: Rect::at(
                i32::from(origin.dst_x),
                i32::from(origin.dst_y),
                i32::from(geometry.width),
                i32::from(geometry.height),
            ),
            viewable: attrs.map_state == MapState::VIEWABLE,
            hidden: states.contains(&self.atoms._NET_WM_STATE_HIDDEN) || elsewhere,
            private,
        })
    }

    /// The top-level child of the root holding `window` (the WM frame).
    fn frame_of(&self, window: Window) -> Option<Window> {
        let mut current = window;
        for _ in 0..16 {
            let tree = self.conn.query_tree(current).ok()?.reply().ok()?;
            if tree.parent == self.root || tree.parent == 0 {
                return Some(current);
            }
            current = tree.parent;
        }
        None
    }

    /// Reads `(x, y, width, height)` of `drawable` as packed 32-bit pixels.
    fn read(
        &self,
        drawable: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<(Vec<u8>, u8), GrabError> {
        if self.shm {
            if let Ok(pixels) = self.read_shm(drawable, x, y, width, height) {
                return Ok(pixels);
            }
        }
        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, drawable, x, y, width, height, u32::MAX)
            .map_err(|_| GrabError::Failed("the X11 image request failed"))?
            .reply()
            .map_err(|_| GrabError::Gone)?;
        Ok((reply.data, reply.depth))
    }

    /// `MIT-SHM` `GetImage` into a server-created segment (version 1.2).
    fn read_shm(
        &self,
        drawable: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<(Vec<u8>, u8), &'static str> {
        let size = usize::from(width) * usize::from(height) * 4;
        let segment = self.conn.generate_id().map_err(failed)?;
        let reply = self
            .conn
            .shm_create_segment(segment, u32::try_from(size).map_err(failed)?, false)
            .map_err(failed)?
            .reply()
            .map_err(failed)?;
        let fd = reply.shm_fd;
        let result = (|| {
            let image = self
                .conn
                .shm_get_image(
                    drawable,
                    x,
                    y,
                    width,
                    height,
                    u32::MAX,
                    ImageFormat::Z_PIXMAP.into(),
                    segment,
                    0,
                )
                .map_err(failed)?
                .reply()
                .map_err(failed)?;
            let len = usize::try_from(image.size).map_err(failed)?.min(size);
            // SAFETY: `fd` is the shared-memory file the server just created
            // for this segment, at least `size` bytes long. The mapping is
            // read-only and private to this call; it is unmapped before the
            // function returns and nothing else holds a reference into it.
            let map = unsafe {
                rustix::mm::mmap(
                    std::ptr::null_mut(),
                    size,
                    rustix::mm::ProtFlags::READ,
                    rustix::mm::MapFlags::SHARED,
                    fd.as_fd(),
                    0,
                )
            }
            .map_err(failed)?;
            // SAFETY: `map` points to `size` readable bytes (mapped above)
            // and `len <= size`. The server finished writing before it sent
            // the reply we waited for.
            let data = unsafe { std::slice::from_raw_parts(map.cast::<u8>(), len) }.to_vec();
            // SAFETY: `map` and `size` are exactly what mmap returned and
            // took; `data` is an owned copy, so no reference outlives this.
            let _ = unsafe { rustix::mm::munmap(map, size) };
            Ok((data, image.depth))
        })();
        let _ = self.conn.shm_detach(segment);
        result
    }

    fn frame(
        &self,
        data: &[u8],
        depth: u8,
        width: u16,
        height: u16,
        shown: Rect,
        max_edge: u32,
    ) -> Result<Frame, GrabError> {
        if !matches!(depth, 24 | 32) || !self.lsb_first {
            return Err(GrabError::Failed(
                "unsupported X11 pixel layout (needs 24/32-bit, LSB first)",
            ));
        }
        let (w, h) = (u32::from(width), u32::from(height));
        let (out_w, out_h) = fit(w, h, max_edge);
        let rgba = to_rgba(data, w, h, usize::from(width) * 4, PixelFormat::Bgrx, out_w, out_h)
            .ok_or(GrabError::Failed("the X11 image is shorter than its size"))?;
        Ok(Frame { width: out_w, height: out_h, rgba, shown })
    }

    /// Whether XComposite and XShm are in use (for logs and the run sheet).
    #[must_use]
    pub const fn extensions(&self) -> (bool, bool) {
        (self.composite, self.shm)
    }
}

/// A stable id for a monitor name.
pub(crate) fn stable_id(name: &str) -> i64 {
    // FNV-1a, folded to a positive i64.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    i64::try_from(hash >> 1).unwrap_or(i64::MAX)
}

impl ScreenOs for X11Screen {
    fn backend(&self) -> Backend {
        Backend::X11
    }

    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        let monitors =
            self.conn.randr_get_monitors(self.root, true).ok().and_then(|c| c.reply().ok());
        let mut out = Vec::new();
        for (index, monitor) in
            monitors.map_or_else(Vec::new, |m| m.monitors).into_iter().enumerate()
        {
            let name = self
                .conn
                .get_atom_name(monitor.name)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or_else(
                    || format!("display-{}", index + 1),
                    |reply| String::from_utf8_lossy(&reply.name).into_owned(),
                );
            out.push(OsDisplay {
                id: stable_id(&name),
                name,
                rect: Rect::at(
                    i32::from(monitor.x),
                    i32::from(monitor.y),
                    i32::from(monitor.width),
                    i32::from(monitor.height),
                ),
                primary: monitor.primary,
            });
        }
        if out.is_empty() {
            let screen = self.conn.setup().roots.first().ok_or("the X server has no screen")?;
            out.push(OsDisplay {
                id: stable_id("screen-0"),
                name: "display-1".to_owned(),
                rect: Rect::at(
                    0,
                    0,
                    i32::from(screen.width_in_pixels),
                    i32::from(screen.height_in_pixels),
                ),
                primary: true,
            });
        }
        Ok(out)
    }

    fn focused(&self) -> Option<WindowInfo> {
        self.info(self.active()?, true)
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        let list = self
            .property(self.root, self.atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW, 4096)
            .ok_or("the window manager does not publish _NET_CLIENT_LIST_STACKING")?;
        let ids: Vec<u32> = list.value32().map_or_else(Vec::new, Iterator::collect);
        // Bottom to top in the property; top first here.
        Ok(ids.into_iter().rev().filter_map(|window| self.info(window, false)).collect())
    }

    fn grab_window(&self, id: u64, max_edge: u32) -> Result<Frame, GrabError> {
        let window = Window::try_from(id).map_err(|_| GrabError::Gone)?;
        let info = self.info(window, false).ok_or(GrabError::Gone)?;
        let (width, height) = (
            u16::try_from(info.rect.width()).unwrap_or(0),
            u16::try_from(info.rect.height()).unwrap_or(0),
        );
        if width == 0 || height == 0 {
            return Err(GrabError::Gone);
        }
        if self.composite {
            let frame = self.frame_of(window).ok_or(GrabError::Gone)?;
            let inside = self
                .conn
                .translate_coordinates(window, frame, 0, 0)
                .map_err(|_| GrabError::Gone)?
                .reply()
                .map_err(|_| GrabError::Gone)?;
            let pixmap =
                self.conn.generate_id().map_err(|_| GrabError::Failed("out of X11 ids"))?;
            if self
                .conn
                .composite_name_window_pixmap(frame, pixmap)
                .ok()
                .and_then(|c| c.check().ok())
                .is_some()
            {
                let read = self.read(pixmap, inside.dst_x, inside.dst_y, width, height);
                let _ = self.conn.free_pixmap(pixmap);
                let (data, depth) = read?;
                return self.frame(&data, depth, width, height, info.rect, max_edge);
            }
        }
        // No compositing: only the window's visible parts are valid, but it
        // is still this window's area and no other's.
        let (data, depth) = self.read(window, 0, 0, width, height)?;
        self.frame(&data, depth, width, height, info.rect, max_edge)
    }

    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        let display = self
            .displays()
            .map_err(GrabError::Failed)?
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or(GrabError::Gone)?;
        let r = display.rect;
        let (width, height) =
            (u16::try_from(r.width()).unwrap_or(0), u16::try_from(r.height()).unwrap_or(0));
        let (x, y) = (i16::try_from(r.left).unwrap_or(0), i16::try_from(r.top).unwrap_or(0));
        let (data, depth) = self.read(self.root, x, y, width, height)?;
        self.frame(&data, depth, width, height, r, max_edge)
    }
}

/// X11 triggers: `PropertyNotify` on the root (`_NET_ACTIVE_WINDOW`) and on
/// the active window (`_NET_WM_NAME`, `WM_NAME`), on their own connection
/// and thread. Only `PROPERTY_CHANGE` is ever selected.
pub struct X11Events {
    events: Mutex<Receiver<OsEvent>>,
    idle: Mutex<Option<(RustConnection, Window)>>,
    stop: Arc<AtomicBool>,
}

impl X11Events {
    /// Starts the listener thread.
    pub fn start() -> Result<Self, X11Error> {
        let (conn, screen) = x11rb::connect(None)
            .map_err(|_| X11Error("could not connect to the X server ($DISPLAY)"))?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .map(|s| s.root)
            .ok_or(X11Error("the X server has no such screen"))?;
        let atoms = Atoms::new(&conn)
            .map_err(|_| X11Error("could not intern atoms"))?
            .reply()
            .map_err(|_| X11Error("could not intern atoms"))?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|_| X11Error("could not watch the root window"))?;
        conn.flush().map_err(|_| X11Error("could not watch the root window"))?;
        let idle = x11rb::connect(None)
            .ok()
            .filter(|(c, _)| {
                c.screensaver_query_version(1, 1).ok().and_then(|v| v.reply().ok()).is_some()
            })
            .map(|(c, s)| {
                let root = c.setup().roots.get(s).map_or(0, |screen| screen.root);
                (c, root)
            });
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("aftersight-x11-events".to_owned())
            .spawn(move || listen(&conn, root, &atoms, &tx, &stopping))
            .map_err(|_| X11Error("could not start the X11 event thread"))?;
        Ok(Self { events: Mutex::new(rx), idle: Mutex::new(idle), stop })
    }
}

impl Drop for X11Events {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn listen(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    tx: &Sender<OsEvent>,
    stop: &AtomicBool,
) {
    let active_of = |conn: &RustConnection| -> Option<Window> {
        conn.get_property(false, root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|w| *w != 0)
    };
    let pid_of = |conn: &RustConnection, window: Window| -> String {
        conn.get_property(false, window, atoms._NET_WM_PID, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .map_or_else(|| format!("w{window}"), |pid| pid.to_string())
    };
    let watch = |conn: &RustConnection, window: Window, mask: EventMask| {
        let _ = conn
            .change_window_attributes(window, &ChangeWindowAttributesAux::new().event_mask(mask));
        let _ = conn.flush();
    };
    let mut active = active_of(conn);
    if let Some(window) = active {
        watch(conn, window, EventMask::PROPERTY_CHANGE);
    }
    while !stop.load(Ordering::Acquire) {
        let event = match conn.poll_for_event() {
            Ok(Some(event)) => event,
            Ok(None) => {
                let stream = conn.stream();
                let fd = stream.as_fd();
                let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
                let _ = rustix::event::poll(
                    &mut fds,
                    Some(&rustix::time::Timespec { tv_sec: 0, tv_nsec: 100_000_000 }),
                );
                continue;
            }
            Err(_) => return,
        };
        let Event::PropertyNotify(notify) = event else { continue };
        if notify.window == root && notify.atom == atoms._NET_ACTIVE_WINDOW {
            let next = active_of(conn);
            if next != active {
                if let Some(old) = active {
                    watch(conn, old, EventMask::NO_EVENT);
                }
                if let Some(window) = next {
                    watch(conn, window, EventMask::PROPERTY_CHANGE);
                    let _ = tx.send(OsEvent::Activated { app: pid_of(conn, window) });
                }
                active = next;
            }
        } else if Some(notify.window) == active
            && (notify.atom == atoms._NET_WM_NAME || notify.atom == u32::from(AtomEnum::WM_NAME))
        {
            let _ = tx.send(OsEvent::Title);
        }
    }
}

impl TriggerOs for X11Events {
    fn next_event(&self, timeout: Duration) -> Option<OsEvent> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner).recv_timeout(timeout).ok()
    }

    /// `MIT-SCREEN-SAVER` `QueryInfo.ms_since_user_input`: the server's idle
    /// counter, a timestamp only.
    fn input_age_ms(&self) -> i64 {
        let guard = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .as_ref()
            .and_then(|(conn, root)| conn.screensaver_query_info(*root).ok()?.reply().ok())
            .map_or(0, |info| i64::from(info.ms_since_user_input))
    }
}
