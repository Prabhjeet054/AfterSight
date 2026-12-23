//! One background D-Bus watcher for session and power state.
//!
//! A thread named `aftersight-dbus` runs a current-thread Tokio runtime (the
//! executor `zbus` uses here) with a system-bus and a session-bus connection.
//! It reads, into one shared [`Facts`] snapshot:
//!
//! - logind (`org.freedesktop.login1`, system bus): this session's
//!   `LockedHint`, `Active`, `Remote`, `RemoteHost` and `Type`;
//! - the screen saver (`org.freedesktop.ScreenSaver`, then
//!   `org.gnome.ScreenSaver`, session bus): `GetActive`, the fallback where
//!   the desktop does not set `LockedHint`;
//! - UPower (`org.freedesktop.UPower`, system bus): `OnBattery` and the
//!   display device's `IsPresent` / `Percentage`;
//! - power-profiles-daemon (`org.freedesktop.UPower.PowerProfiles`, then the
//!   older `net.hadess.PowerProfiles`): `ActiveProfile == "power-saver"`.
//!
//! It re-reads on logind `Lock` / `Unlock` / `PropertiesChanged`, the screen
//! saver's `ActiveChanged`, UPower's `PropertiesChanged`, and at least every
//! [`REFRESH`]; and forwards logind `PrepareForSleep` as power events. A
//! snapshot older than [`STALE_AFTER`] counts as unread: the probes then fail
//! closed (locked, switched away).
//!
//! Which logind session is "ours": `$XDG_SESSION_ID`, else the session of
//! this process (`GetSessionByPID`), else the user's display session
//! (`User.Display`), which is the case for a `systemd --user` service.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use oo7::zbus::{self, Connection};
use oo7::zbus::{OwnedObjectPath, OwnedVariant as OwnedValue};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::power::PowerEvent;

/// Re-read at least this often.
pub(crate) const REFRESH: Duration = Duration::from_secs(2);
/// A snapshot older than this is treated as unread.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(10);
/// Reconnect to a bus that was unreachable after this long.
const RECONNECT: Duration = Duration::from_secs(30);
/// How long a new probe waits for the watcher's first snapshot.
pub(crate) const FIRST_READ: Duration = Duration::from_millis(1500);
/// One D-Bus call never waits longer than this.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";
const LOGIN1_SESSION: &str = "org.freedesktop.login1.Session";
const LOGIN1_USER: &str = "org.freedesktop.login1.User";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const UPOWER_DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE: &str = "org.freedesktop.UPower.Device";
/// (bus name, object path, interface) of the screen savers, in order.
const SCREENSAVERS: [(&str, &str, &str); 3] = [
    ("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver"),
    ("org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver"),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver"),
];
/// (bus name, object path, interface) of power-profiles-daemon, in order.
const POWER_PROFILES: [(&str, &str, &str); 2] = [
    (
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "org.freedesktop.UPower.PowerProfiles",
    ),
    ("net.hadess.PowerProfiles", "/net/hadess/PowerProfiles", "net.hadess.PowerProfiles"),
];

/// What the watcher last read. `None`: could not be read.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Facts {
    /// When this snapshot was taken.
    pub(crate) at: Option<Instant>,
    pub(crate) locked_hint: Option<bool>,
    pub(crate) active: Option<bool>,
    pub(crate) remote: Option<bool>,
    pub(crate) remote_host: Option<String>,
    pub(crate) session_type: Option<String>,
    pub(crate) screensaver_active: Option<bool>,
    pub(crate) on_battery: Option<bool>,
    pub(crate) battery_pct: Option<u8>,
    pub(crate) power_saver: Option<bool>,
}

impl Facts {
    /// `None` when the snapshot is missing or stale.
    pub(crate) fn fresh(self) -> Option<Self> {
        self.at.is_some_and(|at| at.elapsed() < STALE_AFTER).then_some(self)
    }
}

/// The shared watcher.
pub(crate) struct Watcher {
    facts: Mutex<Facts>,
    sleepers: Mutex<Vec<UnboundedSender<PowerEvent>>>,
}

impl Watcher {
    /// The latest snapshot (possibly stale: check with [`Facts::fresh`]).
    pub(crate) fn facts(&self) -> Facts {
        self.facts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Suspend and resume events from now on.
    pub(crate) fn subscribe(&self) -> mpsc::UnboundedReceiver<PowerEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.sleepers.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(tx);
        rx
    }

    /// Waits up to `limit` for the first snapshot, so the first reads after
    /// start are real values rather than the fail-closed defaults.
    pub(crate) fn wait_first(&self, limit: Duration) {
        let started = Instant::now();
        while self.facts().at.is_none() && started.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn publish(&self, facts: Facts) {
        *self.facts.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = facts;
    }

    fn sleep_event(&self, event: PowerEvent) {
        self.sleepers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|tx| tx.send(event).is_ok());
    }
}

/// The process-wide watcher, started on first use.
pub(crate) fn watcher() -> Arc<Watcher> {
    static WATCHER: OnceLock<Arc<Watcher>> = OnceLock::new();
    Arc::clone(WATCHER.get_or_init(|| {
        let watcher = Arc::new(Watcher {
            facts: Mutex::new(Facts::default()),
            sleepers: Mutex::new(Vec::new()),
        });
        let shared = Arc::clone(&watcher);
        let spawned =
            std::thread::Builder::new().name("aftersight-dbus".to_owned()).spawn(move || {
                match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime.block_on(watch(shared)),
                    Err(_) => tracing::warn!("the D-Bus watcher runtime could not start"),
                }
            });
        if spawned.is_err() {
            tracing::warn!("the D-Bus watcher thread could not be started");
        }
        watcher
    }))
}

/// Reads one property, `None` on any failure.
async fn property<T>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    name: &str,
) -> Option<T>
where
    T: TryFrom<OwnedValue>,
{
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(Some(dest), path, Some(PROPERTIES), "Get", &(iface, name)),
    )
    .await
    .ok()?
    .ok()?;
    let value: OwnedValue = reply.body().deserialize().ok()?;
    T::try_from(value).ok()
}

/// Calls a method and deserializes its reply, `None` on any failure.
async fn call<B, R>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> Option<R>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
{
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(Some(dest), path, Some(iface), method, body),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<R>().ok()
}

/// This process's logind session object.
async fn session_path(system: &Connection) -> Option<OwnedObjectPath> {
    if let Some(id) = std::env::var("XDG_SESSION_ID").ok().filter(|id| !id.is_empty()) {
        if let Some(path) = call::<_, OwnedObjectPath>(
            system,
            LOGIN1,
            LOGIN1_PATH,
            LOGIN1_MANAGER,
            "GetSession",
            &(id.as_str(),),
        )
        .await
        {
            return Some(path);
        }
    }
    if let Some(path) = call::<_, OwnedObjectPath>(
        system,
        LOGIN1,
        LOGIN1_PATH,
        LOGIN1_MANAGER,
        "GetSessionByPID",
        &(std::process::id(),),
    )
    .await
    {
        return Some(path);
    }
    let uid = rustix::process::getuid().as_raw();
    let user: OwnedObjectPath =
        call(system, LOGIN1, LOGIN1_PATH, LOGIN1_MANAGER, "GetUser", &(uid,)).await?;
    let (_, display): (String, OwnedObjectPath) =
        property(system, LOGIN1, user.as_str(), LOGIN1_USER, "Display").await?;
    (display.as_str() != "/").then_some(display)
}

/// One full read.
async fn read(
    system: Option<&Connection>,
    session: Option<&Connection>,
    login: Option<&OwnedObjectPath>,
) -> Facts {
    let mut facts = Facts { at: Some(Instant::now()), ..Facts::default() };
    if let (Some(system), Some(path)) = (system, login) {
        let path = path.as_str();
        facts.locked_hint = property(system, LOGIN1, path, LOGIN1_SESSION, "LockedHint").await;
        facts.active = property(system, LOGIN1, path, LOGIN1_SESSION, "Active").await;
        facts.remote = property(system, LOGIN1, path, LOGIN1_SESSION, "Remote").await;
        facts.remote_host = property(system, LOGIN1, path, LOGIN1_SESSION, "RemoteHost").await;
        facts.session_type = property(system, LOGIN1, path, LOGIN1_SESSION, "Type").await;
    }
    if let Some(session) = session {
        for (dest, path, iface) in SCREENSAVERS {
            if let Some((active,)) =
                call::<_, (bool,)>(session, dest, path, iface, "GetActive", &()).await
            {
                facts.screensaver_active = Some(active);
                break;
            }
        }
    }
    if let Some(system) = system {
        facts.on_battery = property(system, UPOWER, UPOWER_PATH, UPOWER, "OnBattery").await;
        let present: Option<bool> =
            property(system, UPOWER, UPOWER_DISPLAY, UPOWER_DEVICE, "IsPresent").await;
        if present == Some(true) {
            let percent: Option<f64> =
                property(system, UPOWER, UPOWER_DISPLAY, UPOWER_DEVICE, "Percentage").await;
            facts.battery_pct = percent.and_then(percent_u8);
        }
        for (dest, path, iface) in POWER_PROFILES {
            if let Some(profile) =
                property::<String>(system, dest, path, iface, "ActiveProfile").await
            {
                facts.power_saver = Some(profile == "power-saver");
                break;
            }
        }
    }
    facts
}

/// 0-100, rounded; `None` for NaN or out of range.
pub(crate) fn percent_u8(percent: f64) -> Option<u8> {
    (0.0..=100.0).contains(&percent).then(|| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rounded = percent.round() as u8;
        rounded
    })
}

/// Forwards every `signal` from (`dest`, `path`, `iface`) as a nudge, and
/// `PrepareForSleep` as a power event.
async fn forward(
    conn: Connection,
    dest: &'static str,
    path: String,
    iface: &'static str,
    signal: &'static str,
    nudge: UnboundedSender<()>,
    watcher: Arc<Watcher>,
) {
    let Ok(proxy) = zbus::Proxy::new(&conn, dest, path, iface).await else {
        return;
    };
    let Ok(mut stream) = proxy.receive_signal(signal).await else {
        return;
    };
    while let Some(message) = next(&mut stream).await {
        if signal == "PrepareForSleep" {
            if let Ok((sleeping,)) = message.body().deserialize::<(bool,)>() {
                watcher.sleep_event(if sleeping {
                    PowerEvent::Suspending
                } else {
                    PowerEvent::Resumed
                });
            }
        }
        if nudge.send(()).is_err() {
            return;
        }
    }
}

async fn next<S: futures_core::Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
}

async fn watch(watcher: Arc<Watcher>) {
    loop {
        let system = Connection::system().await.ok();
        let session = Connection::session().await.ok();
        let (nudge, mut nudged) = mpsc::unbounded_channel::<()>();
        let mut tasks = Vec::new();
        let mut login = None;
        let mut spawn = |conn: &Connection,
                         dest: &'static str,
                         path: String,
                         iface: &'static str,
                         signal: &'static str| {
            tasks.push(tokio::spawn(forward(
                conn.clone(),
                dest,
                path,
                iface,
                signal,
                nudge.clone(),
                Arc::clone(&watcher),
            )));
        };
        if let Some(system) = &system {
            spawn(system, LOGIN1, LOGIN1_PATH.to_owned(), LOGIN1_MANAGER, "PrepareForSleep");
            spawn(system, UPOWER, UPOWER_PATH.to_owned(), PROPERTIES, "PropertiesChanged");
            spawn(system, UPOWER, UPOWER_DISPLAY.to_owned(), PROPERTIES, "PropertiesChanged");
            login = session_path(system).await;
            if let Some(path) = &login {
                for (iface, signal) in [
                    (LOGIN1_SESSION, "Lock"),
                    (LOGIN1_SESSION, "Unlock"),
                    (PROPERTIES, "PropertiesChanged"),
                ] {
                    spawn(system, LOGIN1, path.as_str().to_owned(), iface, signal);
                }
            }
        }
        if let Some(session) = &session {
            for (dest, path, iface) in SCREENSAVERS {
                spawn(session, dest, path.to_owned(), iface, "ActiveChanged");
            }
        }
        if system.is_none() && session.is_none() {
            tracing::debug!("no D-Bus connection; session and power read as unknown");
        }
        let started = Instant::now();
        let mut logind_ok = Instant::now();
        loop {
            let facts = read(system.as_ref(), session.as_ref(), login.as_ref()).await;
            if facts.active.is_some() {
                logind_ok = Instant::now();
            }
            watcher.publish(facts);
            // Coalesce bursts of signals into one re-read.
            if tokio::time::timeout(REFRESH, nudged.recv()).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                while nudged.try_recv().is_ok() {}
            }
            // Reconnect (and find the session again) when something was
            // missing at connect time, or logind stopped answering (the
            // system bus or logind restarted).
            let incomplete = system.is_none() || session.is_none() || login.is_none();
            let logind_lost = login.is_some() && logind_ok.elapsed() > RECONNECT;
            if logind_lost || (incomplete && started.elapsed() > RECONNECT) {
                break;
            }
        }
        for task in tasks {
            task.abort();
        }
    }
}
