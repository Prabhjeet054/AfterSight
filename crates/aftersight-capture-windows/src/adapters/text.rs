//! `TextSource` on a dedicated UI Automation thread.
//!
//! UI Automation objects stay on the thread that made them, so the reader
//! is built on the worker by a factory. One request at a time: a second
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

type Reply = Sender<Result<LocatedText, CoreError>>;

struct Request {
    deadline: Instant,
    level: Option<ScrubLevel>,
    reply: Reply,
}

/// `TextSource` for Windows.
pub struct WindowsText {
    tx: Mutex<Option<SyncSender<Request>>>,
    unavailable: Arc<AtomicBool>,
}

impl WindowsText {
    /// Starts the worker; `make` builds the reader on it (for example
    /// `UiaReader::new`). When `make` fails the source reports
    /// `Degraded(NoAx)` and every read fails; OCR still runs.
    pub fn start<T, F>(make: F) -> Self
    where
        T: TextOs + 'static,
        F: FnOnce() -> Result<T, &'static str> + Send + 'static,
    {
        let (tx, rx) = sync_channel::<Request>(1);
        let unavailable = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&unavailable);
        let spawned =
            std::thread::Builder::new().name("aftersight-uia".to_owned()).spawn(move || {
                let Ok(mut reader) = make() else {
                    flag.store(true, Ordering::Relaxed);
                    return;
                };
                while let Ok(request) = rx.recv() {
                    let result = serve(&mut reader, &request);
                    let _ = request.reply.send(result);
                }
            });
        if spawned.is_err() {
            unavailable.store(true, Ordering::Relaxed);
        }
        Self { tx: Mutex::new(Some(tx)), unavailable }
    }

    /// `NoAx` when UI Automation could not start.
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
            Err(TrySendError::Disconnected(_)) => return Err(CaptureError::backend_error()),
        }
        rx.recv_timeout(remaining).unwrap_or_else(|_| Err(CaptureError::deadline_error()))
    }
}

impl Drop for WindowsText {
    fn drop(&mut self) {
        // Closing the channel ends the worker after its current read.
        self.tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }
}

fn serve<T: TextOs>(reader: &mut T, request: &Request) -> Result<LocatedText, CoreError> {
    let deadline = request.deadline;
    if Instant::now() >= deadline {
        return Err(CaptureError::deadline_error());
    }
    let expired = move || Instant::now() >= deadline;
    let read = match request.level {
        Some(level) => {
            let picker = move |nodes: &[String]| hit_nodes(nodes, level);
            reader.read(&expired, Some(&picker))
        }
        None => reader.read(&expired, None),
    };
    let read = read.map_err(CoreError::capture)?;
    Ok(located(read.unwrap_or_default()))
}

/// The pipeline's view of one read. A focused password element gives no
/// text and no URL (the walk already emptied them).
fn located(read: FocusedRead) -> LocatedText {
    let walked = read.walked;
    let frames = walked
        .frames
        .iter()
        .map(|(node, rect)| NodeFrame { node: *node, rect: screen_rect(*rect) })
        .collect();
    LocatedText {
        snapshot: AxSnapshot {
            bundle_id: read.app_id,
            app_name: read.app_name,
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

impl TextSource for WindowsText {
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError> {
        self.request(deadline, None).map(|located| located.snapshot)
    }

    fn located_text(&self, deadline: Instant, level: ScrubLevel) -> Result<LocatedText, CoreError> {
        self.request(deadline, Some(level))
    }
}
