//! The last stage. A full writer is backpressure, not a stall of the trigger path.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard};

use aftersight_core::{AppId, FrameId, SegmentId};
use aftersight_db::{
    DbError, DbWriter, FrameWrite, OcrBoxWrite, TextSource as StoredText, WriteError, SEGMENT_MS,
};

/// One scrubbed frame ready for the writer.
///
/// `Debug` prints ids and counts. It does not print text, titles, or URLs.
#[derive(Clone)]
pub struct PersistFrame {
    /// Row id. The media file, when present, is sealed for this id.
    pub frame_id: FrameId,
    /// Capture time, Unix milliseconds.
    pub ts: i64,
    /// Monitor id.
    pub monitor_id: i64,
    /// Bundle id of the focused app.
    pub bundle_id: String,
    /// Display name stored on the app row.
    pub app_name: String,
    /// Scrubbed window title.
    pub window_title: Option<String>,
    /// Scrubbed URL.
    pub url: Option<String>,
    /// Scrubbed text.
    pub text: String,
    /// Accessibility tree or OCR.
    pub origin: TextOrigin,
    /// Scrubber span count.
    pub redaction_count: i64,
    /// Relative path of the encrypted image.
    pub media_path: Option<String>,
    /// Perceptual hash, 8 bytes.
    pub phash: Vec<u8>,
    /// Text boxes for `ocr_boxes`, scrubbed (ADR 0028).
    pub boxes: Vec<OcrBoxWrite>,
}

/// Where the stored text came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextOrigin {
    /// Accessibility tree.
    Ax,
    /// OCR.
    Ocr,
}

/// Database `text_source` for a frame that came from `origin`.
#[must_use]
pub fn stored_text_source(origin: TextOrigin) -> StoredText {
    match origin {
        TextOrigin::Ax => StoredText::Ax,
        TextOrigin::Ocr => StoredText::Ocr,
    }
}

impl fmt::Debug for PersistFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PersistFrame")
            .field("frame_id", &self.frame_id)
            .field("ts", &self.ts)
            .field("monitor_id", &self.monitor_id)
            .field("origin", &self.origin)
            .field("redactions", &self.redaction_count)
            .finish_non_exhaustive()
    }
}

/// Why [`FrameSink::persist`] refused a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[must_use]
pub enum SinkError {
    /// The writer queue is full. The pipeline drops this frame and continues.
    #[error("the database writer queue is full")]
    Backpressure,
    /// The writer did not finish inside the stage deadline.
    #[error("the database writer did not accept the frame in time")]
    Timeout,
    /// The writer has stopped. Capture must stop with it.
    #[error("the database writer has stopped")]
    Fault,
    /// This frame was rejected. Later frames can still be stored.
    #[error("the database writer rejected the frame")]
    Rejected,
}

/// Adapts [`DbWriter`] to [`FrameSink`].
///
/// App and segment ids are cached. The insert itself is `try_insert_frame`.
/// A full queue returns [`SinkError::Backpressure`] without waiting.
pub struct DbWriterSink {
    writer: DbWriter,
    apps: Mutex<HashMap<String, (AppId, String)>>,
    segments: Mutex<HashMap<i64, SegmentId>>,
}

impl DbWriterSink {
    /// Caches ids for `writer`.
    #[must_use]
    pub fn new(writer: DbWriter) -> Self {
        Self { writer, apps: Mutex::new(HashMap::new()), segments: Mutex::new(HashMap::new()) }
    }

    async fn persist_inner(&self, frame: PersistFrame) -> Result<(), SinkError> {
        let app = self.app_id(&frame).await?;
        let segment = self.segment_id(frame.ts).await?;
        let queued = self
            .writer
            .try_insert_frame_with_boxes(
                FrameWrite {
                    id: Some(frame.frame_id),
                    ts: frame.ts,
                    segment_id: segment,
                    monitor_id: frame.monitor_id,
                    app_id: app,
                    window_title: frame.window_title,
                    url: frame.url,
                    media_path: frame.media_path,
                    phash: Some(frame.phash),
                    text_source: stored_text_source(frame.origin),
                    redaction_count: frame.redaction_count,
                    text: frame.text,
                },
                frame.boxes,
            )
            .map_err(map_write)?;
        match tokio::time::timeout(std::time::Duration::from_secs(5), queued).await {
            Ok(Ok(Ok(_id))) => Ok(()),
            Ok(Ok(Err(DbError::Faulted))) => Err(SinkError::Fault),
            Ok(Ok(Err(_))) => Err(SinkError::Rejected),
            Ok(Err(_closed)) => Err(SinkError::Fault),
            Err(_elapsed) => Err(SinkError::Timeout),
        }
    }

    async fn app_id(&self, frame: &PersistFrame) -> Result<AppId, SinkError> {
        let cached = lock(&self.apps)
            .get(&frame.bundle_id)
            .filter(|(_, name)| name == &frame.app_name)
            .map(|(id, _)| *id);
        if let Some(id) = cached {
            return Ok(id);
        }
        let id =
            self.writer.upsert_app(&frame.bundle_id, &frame.app_name).await.map_err(map_write)?;
        lock(&self.apps).insert(frame.bundle_id.clone(), (id, frame.app_name.clone()));
        Ok(id)
    }

    async fn segment_id(&self, ts: i64) -> Result<SegmentId, SinkError> {
        let hour = ts.div_euclid(SEGMENT_MS);
        if let Some(id) = lock(&self.segments).get(&hour).copied() {
            return Ok(id);
        }
        let id = self.writer.segment_for(ts).await.map_err(map_write)?;
        lock(&self.segments).insert(hour, id);
        Ok(id)
    }
}

fn map_write(error: WriteError) -> SinkError {
    match error {
        WriteError::Backpressure | WriteError::Timeout => SinkError::Backpressure,
        WriteError::Closed | WriteError::Db(DbError::Faulted) => SinkError::Fault,
        WriteError::Db(_) => SinkError::Rejected,
    }
}

/// Accepts one scrubbed frame. The database adapter is [`DbWriterSink`].
pub trait FrameSink: Send + Sync {
    /// Hands `frame` to storage without blocking the trigger path.
    ///
    /// The future resolves when the writer has accepted or refused the row.
    /// A full queue is [`SinkError::Backpressure`], not a wait.
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>>;
}

impl FrameSink for DbWriterSink {
    fn persist<'a>(
        &'a self,
        frame: PersistFrame,
    ) -> Pin<Box<dyn Future<Output = Result<(), SinkError>> + Send + 'a>> {
        Box::pin(self.persist_inner(frame))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
