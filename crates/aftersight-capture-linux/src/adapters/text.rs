//! `TextSource` on a dedicated AT-SPI thread.
//!
//! The reader (its D-Bus connection and runtime) is built on the worker by
//! a factory. One request at a time: a second
//! request while one is running fails with the deadline error (as on
//! macOS), so a hung provider cannot queue up work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aftersight_capture::{
    hit_nodes, AxSnapshot, CaptureError, DegradeReason, LocatedText, NodeFrame, TextSource,
};
use aftersight_config::ScrubLevel;
use aftersight_core::CoreError;

use super::screen_rect;
use crate::model::{FocusedRead, TextOs};

/// The error a [`TextOs`] returns when accessibility is off
/// (`org.a11y.Status.IsEnabled` false): the source degrades to `NoAx`.
pub const NO_AX: &str = "accessibility is off";

/// The app id of a frame whose app is not known.
pub const UNKNOWN_APP_ID: &str = "unknown";
/// The display name stored with [`UNKNOWN_APP_ID`].
pub const UNKNOWN_APP_NAME: &str = "Unknown app";

type Reply = Sender<Result<LocatedText, CoreError>>;

struct Request {
    deadline: Instant,
    level: Option<ScrubLevel>,
    reply: Reply,
}

/// `TextSource` for Linux.
pub struct LinuxText {
    tx: Mutex<Option<SyncSender<Request>>>,
    unavailable: Arc<AtomicBool>,
}

impl LinuxText {
    /// Starts the worker; `make` builds the reader on it (for example
    /// `AtspiReader::new`). When `make` fails, or a read reports
    /// [`NO_AX`] (accessibility is off), the source reports
    /// `Degraded(NoAx)` and reads return no text (no app, no title), so the
    /// pipeline reads the picture with OCR instead of dropping the frame. A
    /// later successful read clears it.
    pub fn start<T, F>(make: F) -> Self
    where
        T: TextOs + 'static,
        F: FnOnce() -> Result<T, &'static str> + Send + 'static,
    {
        let (tx, rx) = sync_channel::<Request>(1);
        let unavailable = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&unavailable);
        let spawned =
            std::thread::Builder::new().name("aftersight-atspi".to_owned()).spawn(move || {
                let Ok(mut reader) = make() else {
                    flag.store(true, Ordering::Relaxed);
                    return;
                };
                while let Ok(request) = rx.recv() {
                    let result = serve(&mut reader, &request, &flag);
                    let _ = request.reply.send(result);
                }
            });
        if spawned.is_err() {
            unavailable.store(true, Ordering::Relaxed);
        }
        Self { tx: Mutex::new(Some(tx)), unavailable }
    }

    /// `NoAx` when AT-SPI could not start or accessibility is off.
    #[must_use]
    pub fn degrade_reason(&self) -> Option<DegradeReason> {
        self.unavailable.load(Ordering::Relaxed).then_some(DegradeReason::NoAx)
    }

    fn request(
        &self,
        deadline: Instant,
        level: Option<ScrubLevel>,
    ) -> Result<LocatedText, CoreError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CaptureError::deadline_error());
        }
        let tx = self.tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let Some(tx) = tx else { return Err(CaptureError::backend_error()) };
        let (reply, rx) = std::sync::mpsc::channel();
        match tx.try_send(Request { deadline, level, reply }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(CaptureError::deadline_error()),
            // AT-SPI never started: OCR only, as with accessibility off.
            Err(TrySendError::Disconnected(_)) if self.unavailable.load(Ordering::Relaxed) => {
                return Ok(located(FocusedRead::default()));
            }
            Err(TrySendError::Disconnected(_)) => return Err(CaptureError::backend_error()),
        }
        rx.recv_timeout(remaining).unwrap_or_else(|_| Err(CaptureError::deadline_error()))
    }
}

impl Drop for LinuxText {
    fn drop(&mut self) {
        // Closing the channel ends the worker after its current read.
        self.tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }
}

fn serve<T: TextOs>(
    reader: &mut T,
    request: &Request,
    unavailable: &AtomicBool,
) -> Result<LocatedText, CoreError> {
    let deadline = request.deadline;
    if Instant::now() >= deadline {
        return Err(CaptureError::deadline_error());
    }
    // The reply must reach the waiting gate before its deadline, so the
    // reader stops a little earlier and returns what it has (truncated).
    let margin = deadline.saturating_duration_since(Instant::now()) / 8;
    let expired = move || Instant::now() + margin >= deadline;
    let read = match request.level {
        Some(level) => {
            let picker = move |nodes: &[String]| hit_nodes(nodes, level);
            reader.read(&expired, Some(&picker))
        }
        None => reader.read(&expired, None),
    };
    let read = match read {
        Ok(read) => {
            unavailable.store(false, Ordering::Relaxed);
            read
        }
        Err(why) if why == NO_AX => {
            // Accessibility is off: no text from it, and the pipeline reads
            // the picture with OCR. Not an error, which would drop the frame.
            unavailable.store(true, Ordering::Relaxed);
            return Ok(located(reader.without_accessibility().unwrap_or_default()));
        }
        Err(why) => {
            tracing::debug!(why, "accessibility read failed");
            return Err(CoreError::capture(why));
        }
    };
    Ok(located(read.unwrap_or_default()))
}

/// The pipeline's view of one read. A focused password field gives no
/// text and no URL (the walk already emptied them).
fn located(read: FocusedRead) -> LocatedText {
    let walked = read.walked;
    let frames = walked
        .frames
        .iter()
        .map(|(node, rect)| NodeFrame { node: *node, rect: screen_rect(*rect) })
        .collect();
    // No app is known (an X11 window under Xwayland, an app without
    // accessibility, accessibility off): the frame is still stored, under a
    // placeholder, since the database needs an app. Exclusion on Wayland does
    // not depend on this id (see `screen.rs`).
    let (bundle_id, app_name) = if read.app.primary().is_empty() {
        (UNKNOWN_APP_ID.to_owned(), UNKNOWN_APP_NAME.to_owned())
    } else {
        (read.app.primary().to_owned(), read.app.name)
    };
    LocatedText {
        snapshot: AxSnapshot {
            bundle_id,
            app_name,
            window_title: (!read.title.is_empty()).then_some(read.title),
            url: walked.url,
            text_nodes: walked.text_nodes,
            contains_secure_field: walked.secure_focused,
            is_private_window: walked.private_window,
            truncated: walked.truncated,
        },
        frames,
    }
}

impl TextSource for LinuxText {
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError> {
        self.request(deadline, None).map(|located| located.snapshot)
    }

    fn located_text(&self, deadline: Instant, level: ScrubLevel) -> Result<LocatedText, CoreError> {
        self.request(deadline, Some(level))
    }
}
