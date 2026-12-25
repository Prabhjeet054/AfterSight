//! The Linux OS layer. Everything here calls the system; the decisions it
//! feeds are in the portable modules.

pub mod atspi;
pub mod governor;
pub mod idle;
pub mod portal;
pub mod procs;
pub mod tesseract;
pub mod toplevel;
pub mod x11;

use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::model::{AppsOs, AppsView, OsEvent, TriggerOs};

/// The Wayland app view: the compositor's window list where offered
/// (wlroots, KDE), merged with AT-SPI's view and `/proc`.
pub struct WaylandApps {
    hub: Arc<atspi::AtspiHub>,
    toplevels: Option<toplevel::Toplevels>,
}

impl WaylandApps {
    /// Over a running hub and, when the compositor offers one, its list.
    #[must_use]
    pub fn new(hub: Arc<atspi::AtspiHub>, toplevels: Option<toplevel::Toplevels>) -> Self {
        if let Some(toplevels) = &toplevels {
            hub.set_focus_hint(toplevels.focus_hint());
        }
        Self { hub, toplevels }
    }

    /// Which compositor protocol is in use, for logs and the run sheet.
    #[must_use]
    pub fn protocol(&self) -> Option<toplevel::Protocol> {
        self.toplevels.as_ref().and_then(toplevel::Toplevels::protocol)
    }
}

impl AppsOs for WaylandApps {
    fn view(&self) -> AppsView {
        let atspi = self.hub.view();
        let mut view = match self.toplevels.as_ref().and_then(toplevel::Toplevels::view) {
            Some(mut compositor) => {
                // The compositor knows every window; AT-SPI may add an app
                // whose window it names differently. Union, and the
                // compositor's focus wins.
                if compositor.focused.is_none() {
                    compositor.focused = atspi.focused;
                    compositor.maybe_focused = atspi.maybe_focused;
                }
                for app in atspi.visible {
                    if !compositor.visible.iter().any(|known| known.same_app(&app)) {
                        compositor.visible.push(app);
                    }
                }
                compositor.private_visible |= atspi.private_visible;
                compositor
            }
            None => atspi,
        };
        view.running = procs::running();
        view
    }
}

/// Wayland triggers: AT-SPI activate and focus events, compositor
/// activations, and the compositor's idle counter.
pub struct WaylandEvents {
    events: Mutex<Receiver<OsEvent>>,
    idle: idle::WaylandIdle,
}

impl WaylandEvents {
    /// Over the hub's event channel.
    #[must_use]
    pub fn new(events: Receiver<OsEvent>, idle: idle::WaylandIdle) -> Self {
        Self { events: Mutex::new(events), idle }
    }
}

impl TriggerOs for WaylandEvents {
    fn next_event(&self, timeout: Duration) -> Option<OsEvent> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner).recv_timeout(timeout).ok()
    }

    fn input_age_ms(&self) -> i64 {
        self.idle.age_ms()
    }
}
