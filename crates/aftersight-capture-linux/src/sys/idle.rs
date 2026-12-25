//! Session idle time on Wayland, from the first source that answers:
//!
//! 1. `org.gnome.Mutter.IdleMonitor.GetIdletime` (GNOME), milliseconds.
//! 2. `org.freedesktop.ScreenSaver.GetSessionIdleTime` (KDE and others),
//!    seconds.
//! 3. `ext-idle-notify-v1` (wlroots compositors, KDE): a notification after
//!    [`AWAY`] without input; idle then reads as [`AWAY`], 0 after resume.
//!
//! Each is the compositor's own idle counter. None of them reads input
//! events, and nothing here opens an input device (ADR 0012). The value is
//! refreshed once a second on a background thread; reads never block.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1, ext_idle_notifier_v1,
};

/// The away threshold (`aftersight_capture::engine::trigger::AWAY_AFTER`).
pub const AWAY: Duration = Duration::from_secs(60);

/// Which source answered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleSourceKind {
    /// Nothing answered: idle reads 0 (present).
    None = 0,
    /// Mutter's idle monitor.
    Mutter = 1,
    /// `org.freedesktop.ScreenSaver`.
    ScreenSaver = 2,
    /// `ext-idle-notify-v1`.
    IdleNotify = 3,
}

/// The idle age, kept current by a background thread.
pub struct WaylandIdle {
    age_ms: Arc<AtomicI64>,
    kind: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
}

impl WaylandIdle {
    /// Starts the refresh thread.
    #[must_use]
    pub fn start() -> Self {
        let age_ms = Arc::new(AtomicI64::new(0));
        let kind = Arc::new(AtomicU8::new(IdleSourceKind::None as u8));
        let stop = Arc::new(AtomicBool::new(false));
        let (age, which, stopping) = (Arc::clone(&age_ms), Arc::clone(&kind), Arc::clone(&stop));
        let spawned =
            std::thread::Builder::new().name("aftersight-idle".to_owned()).spawn(move || {
                let Ok(runtime) =
                    tokio::runtime::Builder::new_current_thread().enable_all().build()
                else {
                    return;
                };
                let source = runtime.block_on(probe());
                which.store(source as u8, Ordering::Release);
                match source {
                    IdleSourceKind::Mutter | IdleSourceKind::ScreenSaver => {
                        runtime.block_on(async {
                            while !stopping.load(Ordering::Acquire) {
                                if let Some(ms) = read(source).await {
                                    age.store(ms, Ordering::Release);
                                }
                                tokio::time::sleep(Duration::from_secs(1)).await;
                            }
                        });
                    }
                    IdleSourceKind::IdleNotify | IdleSourceKind::None => {
                        if idle_notify(&age, &stopping).is_ok() {
                            which.store(IdleSourceKind::IdleNotify as u8, Ordering::Release);
                        } else {
                            which.store(IdleSourceKind::None as u8, Ordering::Release);
                        }
                    }
                }
            });
        if spawned.is_err() {
            tracing::warn!(
                "the idle source could not start; idle captures treat the user as present"
            );
        }
        Self { age_ms, kind, stop }
    }

    /// Milliseconds since the last input (0 when unknown).
    #[must_use]
    pub fn age_ms(&self) -> i64 {
        self.age_ms.load(Ordering::Acquire)
    }

    /// Which source is in use.
    #[must_use]
    pub fn kind(&self) -> IdleSourceKind {
        match self.kind.load(Ordering::Acquire) {
            1 => IdleSourceKind::Mutter,
            2 => IdleSourceKind::ScreenSaver,
            3 => IdleSourceKind::IdleNotify,
            _ => IdleSourceKind::None,
        }
    }
}

impl Drop for WaylandIdle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

async fn probe() -> IdleSourceKind {
    for kind in [IdleSourceKind::Mutter, IdleSourceKind::ScreenSaver] {
        if read(kind).await.is_some() {
            return kind;
        }
    }
    IdleSourceKind::IdleNotify
}

async fn read(kind: IdleSourceKind) -> Option<i64> {
    let conn = tokio::time::timeout(Duration::from_secs(2), zbus5::Connection::session())
        .await
        .ok()?
        .ok()?;
    let call = async {
        match kind {
            IdleSourceKind::Mutter => conn
                .call_method(
                    Some("org.gnome.Mutter.IdleMonitor"),
                    "/org/gnome/Mutter/IdleMonitor/Core",
                    Some("org.gnome.Mutter.IdleMonitor"),
                    "GetIdletime",
                    &(),
                )
                .await
                .ok()?
                .body()
                .deserialize::<u64>()
                .ok()
                .and_then(|ms| i64::try_from(ms).ok()),
            IdleSourceKind::ScreenSaver => conn
                .call_method(
                    Some("org.freedesktop.ScreenSaver"),
                    "/org/freedesktop/ScreenSaver",
                    Some("org.freedesktop.ScreenSaver"),
                    "GetSessionIdleTime",
                    &(),
                )
                .await
                .ok()?
                .body()
                .deserialize::<u32>()
                .ok()
                .map(|seconds| i64::from(seconds) * 1000),
            IdleSourceKind::IdleNotify | IdleSourceKind::None => None,
        }
    };
    tokio::time::timeout(Duration::from_secs(1), call).await.ok().flatten()
}

#[derive(Default)]
struct Notify {
    seat: Option<wl_seat::WlSeat>,
    notifier: Option<ext_idle_notifier_v1::ExtIdleNotifierV1>,
    idle: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Notify {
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
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), queue, ()));
                }
                "ext_idle_notifier_v1" => {
                    state.notifier = Some(registry.bind(name, version.min(1), queue, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Notify {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_idle_notifier_v1::ExtIdleNotifierV1, ()> for Notify {
    fn event(
        _: &mut Self,
        _: &ext_idle_notifier_v1::ExtIdleNotifierV1,
        _: ext_idle_notifier_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_idle_notification_v1::ExtIdleNotificationV1, ()> for Notify {
    fn event(
        state: &mut Self,
        _: &ext_idle_notification_v1::ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => state.idle = true,
            ext_idle_notification_v1::Event::Resumed => state.idle = false,
            _ => {}
        }
    }
}

/// Runs the `ext-idle-notify-v1` listener until `stop`. `Err` when the
/// compositor does not offer it.
fn idle_notify(age: &AtomicI64, stop: &AtomicBool) -> Result<(), ()> {
    let conn = Connection::connect_to_env().map_err(|_| ())?;
    let mut queue = conn.new_event_queue::<Notify>();
    let handle = queue.handle();
    let _registry = conn.display().get_registry(&handle, ());
    let mut state = Notify::default();
    queue.roundtrip(&mut state).map_err(|_| ())?;
    let (Some(notifier), Some(seat)) = (state.notifier.clone(), state.seat.clone()) else {
        return Err(());
    };
    let timeout = u32::try_from(AWAY.as_millis()).unwrap_or(u32::MAX);
    let _notification = notifier.get_idle_notification(timeout, &seat, &handle, ());
    let away = i64::try_from(AWAY.as_millis()).unwrap_or(i64::MAX);
    while !stop.load(Ordering::Acquire) {
        conn.flush().map_err(|_| ())?;
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
            if rustix::event::poll(
                &mut fds,
                Some(&rustix::time::Timespec { tv_sec: 1, tv_nsec: 0 }),
            )
            .unwrap_or(0)
                > 0
            {
                let _ = guard.read();
            }
        }
        queue.dispatch_pending(&mut state).map_err(|_| ())?;
        age.store(if state.idle { away } else { 0 }, Ordering::Release);
    }
    Ok(())
}
