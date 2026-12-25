//! The compositor's own window list, where one is offered to ordinary
//! clients: `zwlr_foreign_toplevel_manager_v1` (wlroots compositors such as
//! Sway, Hyprland, labwc) or `org_kde_plasma_window_management` (KDE
//! Plasma, which offers it only to clients its desktop file allows).
//! GNOME offers neither.
//!
//! It gives every window's app id, title and state (activated, minimized),
//! and on KDE the pid, so the Wayland exclusion rule sees all apps, not just
//! those with accessibility support. Titles are read only to check private
//! markers and are not kept.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};

use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window, org_kde_plasma_window_management,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1, zwlr_foreign_toplevel_manager_v1,
};

use super::procs;
use crate::browsers;
use crate::model::{AppIdentity, AppsView, Coverage, OsEvent};

/// The compositor's activated window: app id, title and pid (0 on wlroots,
/// which sends none).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FocusedWindow {
    /// The window's app id (desktop-file id), possibly empty.
    pub app_id: String,
    /// The window title.
    pub title: String,
    /// The owning process, 0 when unknown.
    pub pid: u32,
}

/// The compositor's activated window, if it says.
pub type FocusHint = Arc<dyn Fn() -> Option<FocusedWindow> + Send + Sync>;

/// Which protocol is in use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protocol {
    /// `zwlr_foreign_toplevel_manager_v1`.
    Wlr,
    /// `org_kde_plasma_window_management`.
    Plasma,
}

#[derive(Clone, Debug, Default)]
struct Window {
    app_id: String,
    title: String,
    pid: u32,
    active: bool,
    minimized: bool,
    done: bool,
}

#[derive(Default)]
struct Shared {
    windows: HashMap<u32, Window>,
    protocol: Option<Protocol>,
}

/// The foreign-toplevel listener.
pub struct Toplevels {
    shared: Arc<Mutex<Shared>>,
    stop: Arc<AtomicBool>,
}

struct Client {
    shared: Arc<Mutex<Shared>>,
    events: Option<Sender<OsEvent>>,
    wlr: Option<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1>,
    plasma: Option<org_kde_plasma_window_management::OrgKdePlasmaWindowManagement>,
    last_active: Option<String>,
}

impl Client {
    fn update(&mut self, id: u32, change: impl FnOnce(&mut Window)) {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let window = shared.windows.entry(id).or_default();
        let was_active = window.active;
        change(window);
        let now_active = window.active && window.done;
        let key = if window.pid != 0 { window.pid.to_string() } else { window.app_id.clone() };
        drop(shared);
        if now_active && (!was_active || self.last_active.as_deref() != Some(key.as_str())) {
            self.last_active = Some(key.clone());
            if let Some(tx) = &self.events {
                let _ = tx.send(OsEvent::Activated { app: key });
            }
        }
    }

    fn remove(&self, id: u32) {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).windows.remove(&id);
    }
}

impl Toplevels {
    /// Connects and binds whichever protocol the compositor offers. `None`
    /// when it offers neither (GNOME) or there is no Wayland display.
    /// Activations are also sent to `events` as triggers.
    #[must_use]
    pub fn start(events: Option<Sender<OsEvent>>) -> Option<Self> {
        let conn = Connection::connect_to_env().ok()?;
        let mut queue = conn.new_event_queue::<Client>();
        let handle = queue.handle();
        let _registry = conn.display().get_registry(&handle, ());
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut client = Client {
            shared: Arc::clone(&shared),
            events,
            wlr: None,
            plasma: None,
            last_active: None,
        };
        queue.roundtrip(&mut client).ok()?;
        let protocol = if client.wlr.is_some() {
            Protocol::Wlr
        } else if client.plasma.is_some() {
            Protocol::Plasma
        } else {
            return None;
        };
        shared.lock().unwrap_or_else(PoisonError::into_inner).protocol = Some(protocol);
        let _ = queue.roundtrip(&mut client);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("aftersight-toplevels".to_owned())
            .spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    if queue.blocking_dispatch(&mut client).is_err() {
                        break;
                    }
                }
                // The compositor went away: forget everything, so the view
                // stops claiming knowledge.
                client.shared.lock().unwrap_or_else(PoisonError::into_inner).protocol = None;
            })
            .ok()?;
        Some(Self { shared, stop })
    }

    /// A function giving the window the compositor reports as activated
    /// (KDE sends pids; wlroots does not, so its pid is 0).
    #[must_use]
    pub fn focus_hint(&self) -> FocusHint {
        let shared = Arc::clone(&self.shared);
        Arc::new(move || {
            let shared = shared.lock().unwrap_or_else(PoisonError::into_inner);
            shared.protocol?;
            shared.windows.values().find(|w| w.done && w.active && !w.minimized).map(|w| {
                FocusedWindow { app_id: w.app_id.clone(), title: w.title.clone(), pid: w.pid }
            })
        })
    }

    /// The protocol in use, `None` once the connection died.
    #[must_use]
    pub fn protocol(&self) -> Option<Protocol> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner).protocol
    }

    /// The compositor's part of the Wayland app view. `None` once the
    /// connection died.
    #[must_use]
    pub fn view(&self) -> Option<AppsView> {
        let shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.protocol?;
        let mut view = AppsView { coverage: Coverage::All, ..AppsView::default() };
        for window in shared.windows.values().filter(|w| w.done) {
            let app: AppIdentity =
                procs::identity(window.pid, std::slice::from_ref(&window.app_id), &window.app_id);
            if window.active {
                view.focused = Some(app.clone());
            }
            if !window.minimized {
                view.private_visible |= browsers::private_title(&app, &window.title);
                if !view.visible.iter().any(|known| known.same_app(&app)) {
                    view.visible.push(app);
                }
            }
        }
        Some(view)
    }
}

impl Drop for Toplevels {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "zwlr_foreign_toplevel_manager_v1" if state.wlr.is_none() => {
                    state.wlr = Some(registry.bind(name, version.min(3), queue, ()));
                }
                "org_kde_plasma_window_management" if state.plasma.is_none() => {
                    state.plasma = Some(registry.bind(name, version.min(16), queue, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, ()> for Client {
    fn event(
        _: &mut Self,
        _: &zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
        _: zwlr_foreign_toplevel_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(Client, zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1, ()> for Client {
    fn event(
        state: &mut Self,
        handle: &zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::{Event, State};
        let id = handle.id().protocol_id();
        match event {
            Event::Title { title } => state.update(id, |w| w.title = title),
            Event::AppId { app_id } => state.update(id, |w| w.app_id = app_id),
            Event::State { state: raw } => {
                let states: Vec<u32> =
                    raw.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b)).collect();
                let active = states.contains(&(State::Activated as u32));
                let minimized = states.contains(&(State::Minimized as u32));
                state.update(id, |w| {
                    w.active = active;
                    w.minimized = minimized;
                });
            }
            Event::Done => state.update(id, |w| w.done = true),
            Event::Closed => state.remove(id),
            _ => {}
        }
    }
}

impl Dispatch<org_kde_plasma_window_management::OrgKdePlasmaWindowManagement, ()> for Client {
    fn event(
        state: &mut Self,
        manager: &org_kde_plasma_window_management::OrgKdePlasmaWindowManagement,
        event: org_kde_plasma_window_management::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let org_kde_plasma_window_management::Event::WindowWithUuid { uuid, .. } = event {
            let window = manager.get_window_by_uuid(uuid, queue, ());
            state.update(window.id().protocol_id(), |_| {});
        }
    }
}

impl Dispatch<org_kde_plasma_window::OrgKdePlasmaWindow, ()> for Client {
    fn event(
        state: &mut Self,
        window: &org_kde_plasma_window::OrgKdePlasmaWindow,
        event: org_kde_plasma_window::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use org_kde_plasma_window::Event;
        // org_kde_plasma_window_management_state: active = 1, minimized = 2.
        const ACTIVE: u32 = 1;
        const MINIMIZED: u32 = 2;
        let id = window.id().protocol_id();
        match event {
            Event::TitleChanged { title } => state.update(id, |w| w.title = title),
            Event::AppIdChanged { app_id } => state.update(id, |w| w.app_id = app_id),
            Event::PidChanged { pid } => state.update(id, |w| w.pid = pid),
            Event::StateChanged { flags } => state.update(id, |w| {
                w.active = flags & ACTIVE != 0;
                w.minimized = flags & MINIMIZED != 0;
            }),
            Event::InitialState => state.update(id, |w| w.done = true),
            Event::Unmapped => state.remove(id),
            _ => {}
        }
    }
}
