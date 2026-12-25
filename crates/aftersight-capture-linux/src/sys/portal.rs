//! Wayland backend: `org.freedesktop.portal.ScreenCast` (ashpd) and one
//! `PipeWire` stream per shared monitor.
//!
//! - The portal session asks for `SourceType::MONITOR` (several allowed),
//!   `CursorMode::HIDDEN` and `PersistMode::ExplicitlyRevoked`, with the
//!   stored restore token. Tokens are single-use: every successful start
//!   stores the new one through [`TokenStore`]. An unusable token makes the
//!   portal show its dialog again (portal spec, version 4+).
//! - The handshake runs on its own thread, so the daemon's start never
//!   blocks on the dialog; grabs fail with "waiting" until it ends.
//! - A refused dialog, or the session ending later (the user stopped
//!   sharing from the desktop's indicator, the shared monitor's node was
//!   removed, or the portal closed the session), is [`GrabError::Denied`]
//!   from then on. The adapter latches it into `Faulted(PermissionRevoked)`;
//!   only the user's action ([`PortalScreen::request_again`], from the grant
//!   request) runs the portal again. Failures (no portal, the backend
//!   restarting) are retried with backoff instead.
//! - Each stream targets its node by `pipewire-serial` through
//!   `target.object` (portal v6; the node id is deprecated for targeting),
//!   else by node id. Streams connect `INACTIVE` and are activated for one
//!   frame per grab, then paused again.
//! - Before the first portal call the process registers as `com.aftersight.app`
//!   (`org.freedesktop.host.portal.Registry`, xdg-desktop-portal 1.19+), so
//!   dialogs name the app from `com.aftersight.app.desktop` instead of "an
//!   unidentifiable application", and the portal keeps its permission under
//!   that id. Older portals lack the interface; a second registration on the
//!   same portal fails. Both are ignored. Each handshake registers again, which
//!   covers a restarted portal.
//! - Formats offered: `BGRx`, `BGRA`, `RGBx`, `RGBA`, `xRGB`, `xBGR` in
//!   shared memory (no DMA-BUF modifiers are offered, so the compositor
//!   sends mappable buffers).

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::PersistMode;
use futures_util::StreamExt as _;
use pipewire as pw;
use pw::spa;

use crate::model::{Backend, Frame, GrabError, OsDisplay, Rect, ScreenOs, TokenStore, WindowInfo};
use crate::pixels::{fit, to_rgba, PixelFormat};

/// How long the first dialog may stay open before the start gives up.
const DIALOG_LIMIT: Duration = Duration::from_secs(600);
/// How long one portal call (other than the dialog) may take.
const CALL_LIMIT: Duration = Duration::from_secs(20);

/// The app id the portal knows us by: the desktop app's identifier and the
/// basename of its `.desktop` file.
pub const HOST_APP_ID: &str = "com.aftersight.app";
/// A stream that was activated for a grab nobody waits for any more is
/// paused again after this.
const ACTIVE_LIMIT: Duration = Duration::from_millis(2_500);

/// What the handshake learned about one shared monitor.
#[derive(Clone, Debug)]
struct Shared {
    display: OsDisplay,
    node_id: u32,
    serial: Option<u64>,
}

#[derive(Debug)]
enum Phase {
    /// The dialog is open (or the token is being tried).
    Waiting,
    /// Streams are up.
    Ready(Vec<Shared>),
    /// Refused or closed. Sticky.
    Denied,
    /// The portal is missing or broken. Fixed text.
    Failed(&'static str),
}

/// One grab request to the `PipeWire` thread.
struct Grab {
    node_index: usize,
    max_edge: u32,
    shown: Rect,
    reply: SyncSender<Result<Frame, GrabError>>,
}

/// A message to the `PipeWire` thread.
enum Msg {
    Grab(Grab),
    /// The session is over: leave the loop.
    Quit,
}

/// How a session ended.
enum Ended {
    /// Refused, stopped from the desktop, or the shared monitor went away.
    Denied,
    /// The portal or `PipeWire` failed; retried with backoff.
    Failed,
    /// The daemon is stopping.
    Stopped,
}

/// The first retry after a failure; doubles up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
/// The longest wait between retries after failures.
const RETRY_MAX: Duration = Duration::from_secs(300);

/// The portal `ScreenOs`.
pub struct PortalScreen {
    phase: Arc<Mutex<Phase>>,
    grabs: Arc<Mutex<Option<pw::channel::Sender<Msg>>>>,
    stop: Arc<AtomicBool>,
    /// Wakes the supervisor: a stop, or the user asked again.
    wake: Arc<tokio::sync::Notify>,
    /// Set by [`Self::request_again`]; consumed by the supervisor.
    again: Arc<AtomicBool>,
}

impl PortalScreen {
    /// Starts the portal supervisor in the background. `tokens` keeps the
    /// restore token (encrypted, in `aftersight-secrets`).
    ///
    /// The supervisor runs one session at a time. A failure (portal missing,
    /// backend restarting) is retried with backoff. A refusal or revocation
    /// is not: it waits for [`Self::request_again`], the user's action.
    #[must_use]
    pub fn start(tokens: Arc<dyn TokenStore>) -> Arc<Self> {
        let screen = Arc::new(Self {
            phase: Arc::new(Mutex::new(Phase::Waiting)),
            grabs: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(tokio::sync::Notify::new()),
            again: Arc::new(AtomicBool::new(false)),
        });
        let (phase, grabs, stop, wake, again) = (
            Arc::clone(&screen.phase),
            Arc::clone(&screen.grabs),
            Arc::clone(&screen.stop),
            Arc::clone(&screen.wake),
            Arc::clone(&screen.again),
        );
        let spawned =
            std::thread::Builder::new().name("aftersight-portal".to_owned()).spawn(move || {
                let Ok(runtime) =
                    tokio::runtime::Builder::new_current_thread().enable_all().build()
                else {
                    return force(&phase, Phase::Failed("could not start the portal runtime"));
                };
                runtime.block_on(async move {
                    let mut backoff = RETRY_FIRST;
                    loop {
                        again.store(false, Ordering::Release);
                        force(&phase, Phase::Waiting);
                        let ended = session(tokens.as_ref(), &phase, &grabs, &stop, &wake).await;
                        if let Some(sender) =
                            grabs.lock().unwrap_or_else(PoisonError::into_inner).take()
                        {
                            let _ = sender.send(Msg::Quit);
                        }
                        let wait = match ended {
                            Ended::Stopped => return,
                            Ended::Denied => {
                                force(&phase, Phase::Denied);
                                backoff = RETRY_FIRST;
                                None
                            }
                            Ended::Failed => {
                                let wait = backoff;
                                backoff = (backoff * 2).min(RETRY_MAX);
                                Some(wait)
                            }
                        };
                        // Wait for the user (Denied) or the backoff (Failed).
                        loop {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            if again.load(Ordering::Acquire) {
                                break;
                            }
                            match wait {
                                Some(wait) => {
                                    let _ = tokio::time::timeout(wait, wake.notified()).await;
                                    if !again.load(Ordering::Acquire)
                                        && !stop.load(Ordering::Acquire)
                                    {
                                        break;
                                    }
                                }
                                None => wake.notified().await,
                            }
                        }
                    }
                });
            });
        if spawned.is_err() {
            force(&screen.phase, Phase::Failed("could not start the portal thread"));
        }
        screen
    }

    /// The user's action after a refusal or revocation (the grant request
    /// in onboarding): run the portal again, which shows its dialog unless
    /// the desktop still holds the permission. Also cuts a failure backoff
    /// short.
    pub fn request_again(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*phase, Phase::Denied | Phase::Failed(_)) {
            *phase = Phase::Waiting;
            drop(phase);
            self.again.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }

    /// True once the portal refused or closed the session.
    #[must_use]
    pub fn denied(&self) -> bool {
        matches!(*self.phase.lock().unwrap_or_else(PoisonError::into_inner), Phase::Denied)
    }

    /// True while the dialog is open.
    #[must_use]
    pub fn waiting(&self) -> bool {
        matches!(*self.phase.lock().unwrap_or_else(PoisonError::into_inner), Phase::Waiting)
    }

    /// The failure text when the portal is missing or broken.
    #[must_use]
    pub fn failure(&self) -> Option<&'static str> {
        match *self.phase.lock().unwrap_or_else(PoisonError::into_inner) {
            Phase::Failed(why) => Some(why),
            _ => None,
        }
    }
}

impl Drop for PortalScreen {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

fn force(phase: &Mutex<Phase>, next: Phase) {
    *phase.lock().unwrap_or_else(PoisonError::into_inner) = next;
}

/// One portal session, from the handshake until it ends.
async fn session(
    tokens: &dyn TokenStore,
    phase: &Mutex<Phase>,
    grabs: &Mutex<Option<pw::channel::Sender<Msg>>>,
    stop: &AtomicBool,
    wake: &tokio::sync::Notify,
) -> Ended {
    let ((proxy, session), shared, fd) = match handshake(tokens).await {
        Ok(parts) => parts,
        Err(Phase::Denied) => return Ended::Denied,
        Err(failure) => {
            force(phase, failure);
            return Ended::Failed;
        }
    };
    let ended = Arc::new(AtomicBool::new(false));
    match start_pipewire(fd, &shared, Arc::clone(&ended)) {
        Ok(sender) => *grabs.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender),
        Err(why) => {
            let _ = session.close().await;
            force(phase, Phase::Failed(why));
            return Ended::Failed;
        }
    }
    force(phase, Phase::Ready(shared));
    let mut closed = session.receive_closed().await.ok();
    let result = loop {
        if stop.load(Ordering::Acquire) {
            break Ended::Stopped;
        }
        if ended.load(Ordering::Acquire) {
            tracing::warn!("the shared screen went away");
            break Ended::Denied;
        }
        tokio::select! {
            signal = async {
                match closed.as_mut() {
                    Some(closed) => closed.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if signal.is_some() {
                    tracing::warn!("the screen sharing session was closed by the desktop");
                }
                break Ended::Denied;
            }
            () = wake.notified() => {}
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    };
    let _ = session.close().await;
    drop(proxy);
    result
}

fn unavailable<E>(_: E) -> Phase {
    Phase::Failed("the screen sharing portal is not available (install xdg-desktop-portal and your desktop's backend)")
}

fn call<E>(_: E) -> Phase {
    Phase::Failed("a screen sharing portal call failed")
}

type SessionParts = (Screencast, ashpd::desktop::Session<Screencast>);

/// Names this process to the portal. Must run before any other portal call on
/// the connection; failures only cost the friendly name.
async fn register_host_app() {
    let Ok(id) = ashpd::AppID::try_from(HOST_APP_ID) else {
        return;
    };
    match tokio::time::timeout(CALL_LIMIT, ashpd::register_host_app(id)).await {
        Ok(Ok(())) => tracing::debug!(app_id = HOST_APP_ID, "registered with the portal"),
        Ok(Err(err)) => tracing::debug!(%err, "the portal did not take our app id"),
        Err(_) => tracing::debug!("registering with the portal timed out"),
    }
}

async fn handshake(tokens: &dyn TokenStore) -> Result<(SessionParts, Vec<Shared>, OwnedFd), Phase> {
    register_host_app().await;
    let proxy = tokio::time::timeout(CALL_LIMIT, Screencast::new())
        .await
        .map_err(call)?
        .map_err(unavailable)?;
    if proxy.version() < 4 {
        return Err(Phase::Failed(
            "the screen sharing portal is too old (needs version 4 for restore tokens)",
        ));
    }
    let cursors = tokio::time::timeout(CALL_LIMIT, proxy.available_cursor_modes())
        .await
        .map_err(call)?
        .unwrap_or(CursorMode::HIDDEN);
    let sources = tokio::time::timeout(CALL_LIMIT, proxy.available_source_types())
        .await
        .map_err(call)?
        .unwrap_or(SourceType::MONITOR);
    if !sources.contains(SourceType::MONITOR) {
        return Err(Phase::Failed("the screen sharing portal cannot share monitors"));
    }
    let session = tokio::time::timeout(
        CALL_LIMIT,
        proxy.create_session(ashpd::desktop::CreateSessionOptions::default()),
    )
    .await
    .map_err(call)?
    .map_err(call)?;
    let token = tokens.load();
    let options = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR)
        .set_multiple(true)
        // HIDDEN is the default; ask for it only where it is advertised
        // (an unadvertised mode closes the session).
        .set_cursor_mode(cursors.contains(CursorMode::HIDDEN).then_some(CursorMode::HIDDEN))
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref());
    tokio::time::timeout(CALL_LIMIT, proxy.select_sources(&session, options))
        .await
        .map_err(call)?
        .map_err(call)?;
    let started = tokio::time::timeout(
        DIALOG_LIMIT,
        proxy.start(&session, None, ashpd::desktop::screencast::StartCastOptions::default()),
    )
    .await
    .map_err(|_| Phase::Denied)?
    .map_err(call)?;
    let streams = match started.response() {
        Ok(streams) => streams,
        Err(ashpd::Error::Response(_)) => {
            // Cancelled, or ended another way: refused. The old token is
            // spent either way.
            tokens.save(None);
            return Err(Phase::Denied);
        }
        Err(_) => return Err(Phase::Failed("the screen sharing portal answered with an error")),
    };
    tokens.save(streams.restore_token());
    let shared: Vec<Shared> = streams
        .streams()
        .iter()
        .enumerate()
        .map(|(index, stream)| {
            let (x, y) = stream.position().unwrap_or((0, 0));
            let (width, height) = stream.size().unwrap_or((0, 0));
            let key = stream.id().map_or_else(|| format!("stream-{index}"), str::to_owned);
            Shared {
                display: OsDisplay {
                    id: super::x11::stable_id(&format!("portal:{key}")),
                    name: format!("display-{}", index + 1),
                    rect: Rect::at(x, y, width, height),
                    primary: index == 0,
                },
                node_id: stream.pipe_wire_node_id(),
                serial: stream.pipewire_serial(),
            }
        })
        .collect();
    if shared.is_empty() {
        return Err(Phase::Denied);
    }
    let fd = tokio::time::timeout(
        CALL_LIMIT,
        proxy.open_pipe_wire_remote(
            &session,
            ashpd::desktop::screencast::OpenPipeWireRemoteOptions::default(),
        ),
    )
    .await
    .map_err(call)?
    .map_err(|_| Phase::Failed("could not open the PipeWire remote"))?;
    Ok(((proxy, session), shared, fd))
}

/// Per-stream state on the `PipeWire` thread.
#[derive(Default)]
struct StreamState {
    format: Option<(PixelFormat, u32, u32)>,
    pending: Option<(Grab, Instant)>,
    /// Blank buffers skipped for the pending grab.
    blanks: u8,
}

/// Blank (all-zero) buffers skipped per grab before one is accepted.
/// xdg-desktop-portal-wlr 0.9 sends one right after re-activation; a truly
/// black `BGRx` screen is all zero too, so the skip is bounded.
const MAX_BLANKS: u8 = 2;

/// What one dequeued buffer is good for.
enum BufferUse {
    Frame(Result<Frame, GrabError>),
    /// Corrupted, empty or blank: wait for the next one.
    Skip(&'static str),
}

fn pixel_format(format: spa::param::video::VideoFormat) -> Option<PixelFormat> {
    use spa::param::video::VideoFormat as F;
    Some(match format {
        F::BGRx => PixelFormat::Bgrx,
        F::BGRA => PixelFormat::Bgra,
        F::RGBx => PixelFormat::Rgbx,
        F::RGBA => PixelFormat::Rgba,
        F::xRGB => PixelFormat::Xrgb,
        F::xBGR => PixelFormat::Xbgr,
        _ => return None,
    })
}

/// The `EnumFormat` pod: raw video in the layouts we convert.
fn format_pod() -> Result<Vec<u8>, &'static str> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat;
    let object = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
            VideoFormat::xRGB,
            VideoFormat::xBGR
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 16384, height: 16384 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 5, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 60, denom: 1 }
        ),
    );
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|_| "could not build the PipeWire format")
}

/// Starts the `PipeWire` thread; returns the channel grabs go through.
fn start_pipewire(
    fd: OwnedFd,
    shared: &[Shared],
    ended: Arc<AtomicBool>,
) -> Result<pw::channel::Sender<Msg>, &'static str> {
    let (sender, receiver) = pw::channel::channel::<Msg>();
    let targets: Vec<(u32, Option<u64>)> = shared.iter().map(|s| (s.node_id, s.serial)).collect();
    let (ready_tx, ready_rx) = sync_channel::<Result<(), &'static str>>(1);
    std::thread::Builder::new()
        .name("aftersight-pipewire".to_owned())
        .spawn(move || {
            if let Err(why) = run_pipewire(fd, &targets, receiver, &ready_tx, &ended) {
                let _ = ready_tx.try_send(Err(why));
            }
            // Either way the session cannot grab any more.
            ended.store(true, Ordering::Release);
        })
        .map_err(|_| "could not start the PipeWire thread")?;
    match ready_rx.recv_timeout(CALL_LIMIT) {
        Ok(Ok(())) => Ok(sender),
        Ok(Err(why)) => Err(why),
        Err(_) => Err("PipeWire did not connect in time"),
    }
}

#[allow(clippy::too_many_lines)]
fn run_pipewire(
    fd: OwnedFd,
    targets: &[(u32, Option<u64>)],
    receiver: pw::channel::Receiver<Msg>,
    ready: &SyncSender<Result<(), &'static str>>,
    ended: &Arc<AtomicBool>,
) -> Result<(), &'static str> {
    use std::cell::RefCell;
    use std::rc::Rc;

    pw::init();
    let mainloop =
        pw::main_loop::MainLoopRc::new(None).map_err(|_| "could not create the PipeWire loop")?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|_| "could not create the PipeWire context")?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|_| "could not connect to the portal's PipeWire remote")?;
    let format = format_pod()?;
    let states: Rc<RefCell<Vec<StreamState>>> =
        Rc::new(RefCell::new(targets.iter().map(|_| StreamState::default()).collect()));
    let mut streams = Vec::new();
    let mut listeners = Vec::new();
    for (index, (node_id, serial)) in targets.iter().enumerate() {
        let mut props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        };
        if let Some(serial) = serial {
            // PW_KEY_TARGET_OBJECT
            props.insert("target.object", serial.to_string());
        }
        let stream = pw::stream::StreamRc::new(core.clone(), "aftersight-capture", props)
            .map_err(|_| "could not create a PipeWire stream")?;
        let on_format = Rc::clone(&states);
        let on_process = Rc::clone(&states);
        let failed = Arc::clone(ended);
        let listener = stream
            .add_local_listener_with_user_data(())
            .state_changed(move |_, (), old, new| {
                use pw::stream::StreamState;
                tracing::debug!(?old, ?new, "screen sharing stream state");
                match (&old, &new) {
                    (_, StreamState::Error(_)) => {
                        tracing::warn!("a screen sharing stream failed");
                        failed.store(true, Ordering::Release);
                    }
                    // The compositor removed the node: the user stopped
                    // sharing, or the portal backend went away. Either way
                    // this session is over.
                    (StreamState::Paused | StreamState::Streaming, StreamState::Unconnected) => {
                        tracing::warn!("a screen sharing stream was disconnected by the desktop");
                        failed.store(true, Ordering::Release);
                    }
                    _ => {}
                }
            })
            .param_changed(move |_, (), id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let mut info = spa::param::video::VideoInfoRaw::new();
                if info.parse(param).is_ok() {
                    let size = info.size();
                    on_format.borrow_mut()[index].format =
                        pixel_format(info.format()).map(|f| (f, size.width, size.height));
                }
            })
            .process(move |stream, ()| {
                let mut states = on_process.borrow_mut();
                let state = &mut states[index];
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let Some((grab, at)) = state.pending.take() else {
                    drop(buffer);
                    let _ = stream.set_active(false);
                    return;
                };
                let may_skip_blank = state.blanks < MAX_BLANKS;
                let used = (|| {
                    let Some((format, width, height)) = state.format else {
                        return BufferUse::Frame(Err(GrabError::Failed(
                            "the stream has no format yet",
                        )));
                    };
                    let datas = buffer.datas_mut();
                    let Some(data) = datas.first_mut() else {
                        return BufferUse::Skip("no data");
                    };
                    let chunk = data.chunk();
                    if chunk.size() == 0
                        || chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED)
                    {
                        return BufferUse::Skip("empty or corrupted chunk");
                    }
                    let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
                    let stride = usize::try_from(chunk.stride())
                        .ok()
                        .filter(|s| *s > 0)
                        .unwrap_or(width as usize * 4);
                    let Some(bytes) = data.data() else {
                        return BufferUse::Frame(Err(GrabError::Failed(
                            "the PipeWire buffer is not mappable",
                        )));
                    };
                    let Some(end) = offset.checked_add(size).filter(|end| *end <= bytes.len())
                    else {
                        return BufferUse::Frame(Err(GrabError::Failed("a short PipeWire buffer")));
                    };
                    let pixels = &bytes[offset..end];
                    if may_skip_blank && pixels.iter().all(|b| *b == 0) {
                        return BufferUse::Skip("blank buffer");
                    }
                    let (out_w, out_h) = fit(width, height, grab.max_edge);
                    BufferUse::Frame(
                        to_rgba(pixels, width, height, stride, format, out_w, out_h)
                            .map(|rgba| Frame {
                                width: out_w,
                                height: out_h,
                                rgba,
                                shown: grab.shown,
                            })
                            .ok_or(GrabError::Failed(
                                "the PipeWire frame is shorter than its size",
                            )),
                    )
                })();
                drop(buffer);
                match used {
                    BufferUse::Skip(why) => {
                        // Stay active for the next buffer; the sweep still
                        // gives up after ACTIVE_LIMIT.
                        tracing::debug!(why, "skipped a screen sharing buffer");
                        if why == "blank buffer" {
                            state.blanks += 1;
                        }
                        state.pending = Some((grab, at));
                    }
                    BufferUse::Frame(result) => {
                        state.blanks = 0;
                        let _ = stream.set_active(false);
                        let _ = grab.reply.try_send(result);
                    }
                }
            })
            .register()
            .map_err(|_| "could not listen to a PipeWire stream")?;
        let bytes = format.clone();
        let pod = spa::pod::Pod::from_bytes(&bytes).ok_or("could not build the PipeWire format")?;
        // DONT_RECONNECT: when the shared node goes, do not relink to
        // another source.
        let flags = pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::INACTIVE
            | pw::stream::StreamFlags::DONT_RECONNECT;
        let target = if serial.is_some() { None } else { Some(*node_id) };
        stream
            .connect(spa::utils::Direction::Input, target, flags, &mut [pod])
            .map_err(|_| "could not connect a PipeWire stream")?;
        streams.push(stream);
        listeners.push(listener);
    }
    // The portal's remote shows only the shared nodes. When one is removed
    // (the user pressed stop, or the portal backend went away), the stream
    // just idles; the registry is what says the session is over (seen on
    // GNOME 51).
    let registry = core.get_registry_rc().map_err(|_| "could not read the PipeWire registry")?;
    let shared: Vec<u32> = targets.iter().map(|(id, _)| *id).collect();
    let gone = Arc::clone(ended);
    let _registry_listener = registry
        .add_listener_local()
        .global_remove(move |id| {
            if shared.contains(&id) {
                tracing::warn!("the shared screen was removed by the desktop");
                gone.store(true, Ordering::Release);
            }
        })
        .register();
    let streams = Rc::new(streams);
    let on_grab = Rc::clone(&states);
    let grab_streams = Rc::clone(&streams);
    let quit_loop = mainloop.clone();
    let _attached = receiver.attach(mainloop.loop_(), move |msg: Msg| {
        let grab = match msg {
            Msg::Grab(grab) => grab,
            Msg::Quit => {
                quit_loop.quit();
                return;
            }
        };
        let index = grab.node_index;
        let Some(stream) = grab_streams.get(index) else {
            let _ = grab.reply.try_send(Err(GrabError::Gone));
            return;
        };
        // A newer grab replaces an abandoned one (its reply is dropped).
        let mut states = on_grab.borrow_mut();
        states[index].pending = Some((grab, Instant::now()));
        states[index].blanks = 0;
        drop(states);
        let _ = stream.set_active(true);
    });
    // Pause streams whose grab was abandoned.
    let sweep_states = Rc::clone(&states);
    let sweep_streams = Rc::clone(&streams);
    let timer = mainloop.loop_().add_timer(move |_| {
        for (index, state) in sweep_states.borrow_mut().iter_mut().enumerate() {
            if state.pending.as_ref().is_some_and(|(_, at)| at.elapsed() > ACTIVE_LIMIT) {
                state.pending = None;
                if let Some(stream) = sweep_streams.get(index) {
                    let _ = stream.set_active(false);
                }
            }
        }
    });
    let _ = timer.update_timer(Some(Duration::from_millis(500)), Some(Duration::from_millis(500)));
    let _ = ready.try_send(Ok(()));
    mainloop.run();
    drop(listeners);
    Ok(())
}

impl ScreenOs for PortalScreen {
    fn backend(&self) -> Backend {
        Backend::Portal
    }

    fn displays(&self) -> Result<Vec<OsDisplay>, &'static str> {
        match &*self.phase.lock().unwrap_or_else(PoisonError::into_inner) {
            Phase::Ready(shared) => Ok(shared.iter().map(|s| s.display.clone()).collect()),
            Phase::Waiting => Err("waiting for screen sharing to be approved"),
            Phase::Denied => Err("screen sharing was refused or stopped"),
            Phase::Failed(why) => Err(why),
        }
    }

    fn focused(&self) -> Option<WindowInfo> {
        None
    }

    fn windows(&self) -> Result<Vec<WindowInfo>, &'static str> {
        Ok(Vec::new())
    }

    fn grab_window(&self, _id: u64, _max_edge: u32) -> Result<Frame, GrabError> {
        Err(GrabError::Failed("the portal shares monitors, not windows"))
    }

    fn denied(&self) -> bool {
        PortalScreen::denied(self)
    }

    fn grab_display(&self, display_id: i64, max_edge: u32) -> Result<Frame, GrabError> {
        let (node_index, shown) = match &*self.phase.lock().unwrap_or_else(PoisonError::into_inner)
        {
            Phase::Ready(shared) => shared
                .iter()
                .position(|s| s.display.id == display_id)
                .map(|index| (index, shared[index].display.rect))
                .ok_or(GrabError::Gone)?,
            Phase::Denied => return Err(GrabError::Denied),
            Phase::Waiting => {
                return Err(GrabError::Failed("waiting for screen sharing to be approved"))
            }
            Phase::Failed(why) => return Err(GrabError::Failed(why)),
        };
        let sender = self
            .grabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(GrabError::Failed("PipeWire is not connected"))?;
        let (reply, rx) = sync_channel(1);
        sender
            .send(Msg::Grab(Grab { node_index, max_edge, shown, reply }))
            .map_err(|_| GrabError::Failed("PipeWire stopped"))?;
        // The screen engine bounds the call too; this keeps the thread from
        // waiting forever if the engine's own deadline is longer.
        let result = rx
            .recv_timeout(ACTIVE_LIMIT)
            .unwrap_or(Err(GrabError::Failed("no frame from the screen sharing stream")));
        if self.denied() {
            return Err(GrabError::Denied);
        }
        result
    }
}
