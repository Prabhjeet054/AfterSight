//! Region redaction for images stored before Phase 1 (Prompt 18, ADR 0028).
//!
//! Off by default: `privacy.redact_existing_images`. When on, each Phase 0
//! frame that still has an image (`image_redaction = 0`) is decrypted, read
//! with OCR, painted over where the scrubber finds a secret, encrypted again
//! and atomically put in place of the old file. A hit that cannot be placed,
//! or a row whose text had more redactions than OCR can place, drops the
//! image instead. The row is then marked, so a stopped run resumes where it
//! left off.
//!
//! A replacement is three steps: the boxes to paint are stored and the row
//! is marked staged, the file is replaced atomically, the row is marked done.
//! A run stopped (or killed) between them leaves a staged row whose file is
//! the old image or the painted one. The next run repaints the stored boxes
//! on whichever it finds, without OCR: OCR of an already painted image would
//! find fewer secrets than the row recorded and drop an image that was safe.
//! Work runs under a governor permit at the lowest class and
//! yields between frames. Start and end are audited with counts only:
//! no text, no paths.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_capture::{
    redact_stored_image, repaint_stored_image, NormalizedBox, OcrEngine, OcrLevel, StoredImage,
};
use aftersight_config::{ScrubLevel, Settings};
use aftersight_core::{Clock, CoreError, FrameId};
use aftersight_crypto::{decrypt_stream, encrypt_to_file};
use aftersight_db::{
    DbReader, DbWriter, DirectoryMediaCleanup, ImageBacklogFrame, ImageRedactionFinish,
    MediaCleanup, OcrBoxRow, OcrBoxWrite,
};
use aftersight_governor::{Cost, Governor, WorkClass};
use tokio::task::JoinHandle;

/// Frames read from the backlog per query.
const BATCH: u32 = 8;
/// Largest encrypted file the backfill will open.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// OCR budget for one stored image.
const OCR_DEADLINE: Duration = Duration::from_secs(30);
/// How long shutdown waits for the frame in progress.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Decodes a stored JPEG to packed RGBA, width and height.
pub(crate) type Decode = fn(&[u8]) -> Result<(Vec<u8>, u32, u32), CoreError>;

/// What the backfill needs from boot.
pub(crate) struct BackfillDeps {
    pub reader: DbReader,
    pub writer: DbWriter,
    pub media_dir: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub governor: Arc<Governor>,
    pub ocr: Arc<dyn OcrEngine>,
    pub decode: Decode,
}

/// How one run ended, by frame. Counts only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BackfillCounts {
    /// Painted and replaced, including staged frames finished on resume.
    pub replaced: u64,
    /// No hit; the file is unchanged.
    pub kept: u64,
    /// A hit could not be placed; the file was deleted.
    pub dropped: u64,
    /// Could not be read, decoded or recognized; left for the next run.
    pub failed: u64,
}

/// The running backfill.
pub(crate) struct BackfillRuntime {
    stop: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl BackfillRuntime {
    /// Starts the backfill when the setting is on. `None` otherwise.
    pub(crate) fn start(settings: &Settings, deps: Option<BackfillDeps>) -> Option<Self> {
        if !settings.privacy.redact_existing_images {
            return None;
        }
        let Some(deps) = deps else {
            tracing::warn!("no governor; stored images are not re-processed");
            return None;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let level = settings.privacy.scrub_level;
        let quality = u8::try_from(settings.capture.jpeg_quality).unwrap_or(80);
        let flag = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            let counts = run(&deps, level, quality, &flag).await;
            tracing::info!(
                replaced = counts.replaced,
                kept = counts.kept,
                dropped = counts.dropped,
                failed = counts.failed,
                "stored-image redaction finished"
            );
        });
        Some(Self { stop, task })
    }

    /// Stops after the frame in progress, waiting a little for it.
    pub(crate) async fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let mut task = self.task;
        if tokio::time::timeout(STOP_WAIT, &mut task).await.is_err() {
            task.abort();
        }
    }
}

/// One pass over the backlog. Returns when it is empty or `stop` is set.
pub(crate) async fn run(
    deps: &BackfillDeps,
    level: ScrubLevel,
    quality: u8,
    stop: &AtomicBool,
) -> BackfillCounts {
    let mut counts = BackfillCounts::default();
    match deps.reader.image_backlog_count().await {
        Ok(0) => return counts,
        Ok(_) => {}
        Err(_) => {
            tracing::warn!("the stored-image backlog could not be read");
            return counts;
        }
    }
    audit(deps, "image_redaction_backfill.start", None, "started").await;
    let mut after = FrameId::from_raw(0);
    let mut permit = deps.governor.acquire(WorkClass::Embed, Cost::ONE).await;
    'batches: loop {
        let Ok(batch) = deps.reader.image_backlog(after, BATCH).await else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        for frame in batch {
            if stop.load(Ordering::SeqCst) {
                break 'batches;
            }
            if permit.should_yield() {
                drop(permit);
                permit = deps.governor.acquire(WorkClass::Embed, Cost::ONE).await;
            }
            after = frame.id;
            match process(deps, &frame, level, quality).await {
                Ok(Outcome::Replaced) => counts.replaced += 1,
                Ok(Outcome::Kept) => counts.kept += 1,
                Ok(Outcome::Dropped) => counts.dropped += 1,
                Ok(Outcome::Forgotten) => {}
                Err(()) => counts.failed += 1,
            }
        }
    }
    drop(permit);
    let summary = format!(
        "replaced={} kept={} dropped={} failed={}",
        counts.replaced, counts.kept, counts.dropped, counts.failed
    );
    let result = if stop.load(Ordering::SeqCst) { "stopped" } else { "ok" };
    audit(deps, "image_redaction_backfill.end", Some(&summary), result).await;
    counts
}

enum Outcome {
    Replaced,
    Kept,
    Dropped,
    /// Deleted by a forget while it was processed.
    Forgotten,
}

async fn process(
    deps: &BackfillDeps,
    frame: &ImageBacklogFrame,
    level: ScrubLevel,
    quality: u8,
) -> Result<Outcome, ()> {
    if frame.staged {
        return resume_staged(deps, frame, quality).await;
    }
    let path = contained(&deps.media_dir, &frame.media_path).ok_or(())?;
    let opened = deps.writer.open_segment_key(frame.ts).await.map_err(|_| ())?;
    let ocr = Arc::clone(&deps.ocr);
    let decode = deps.decode;
    let (id, redactions) = (frame.id, frame.redaction_count);
    let key = Arc::new(opened.key);
    let key_id = opened.key_id;
    let (read_key, target) = (Arc::clone(&key), path.clone());
    let verdict = tokio::task::spawn_blocking(move || -> Result<StoredImage, CoreError> {
        let jpeg = read_sealed(&read_key, id, &target)?;
        let (rgba, width, height) = decode(&jpeg)?;
        drop(jpeg);
        let image = aftersight_capture::Image { rgba: &rgba, width, height };
        let blocks = ocr.recognize(image, OcrLevel::Accurate, Instant::now() + OCR_DEADLINE)?;
        redact_stored_image(&rgba, width, height, &blocks, level, redactions, quality)
    })
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    let (jpeg, boxes) = match verdict {
        StoredImage::Keep { boxes } => {
            return finish(deps, frame, boxes, false, Outcome::Kept).await
        }
        StoredImage::Drop { boxes } => {
            return finish(deps, frame, boxes, true, Outcome::Dropped).await;
        }
        StoredImage::Replace { jpeg, boxes } => (jpeg, boxes),
    };
    match deps.writer.stage_image_redaction(id, boxes.clone()).await {
        Ok(ImageRedactionFinish::Gone) => return Ok(Outcome::Forgotten),
        Ok(_) => {}
        Err(_) => return Err(()),
    }
    write_sealed(key, key_id, id, jpeg, path).await?;
    finish(deps, frame, boxes, false, Outcome::Replaced).await
}

/// A staged frame: paint its stored redacted boxes on the file as it is now
/// and finish. Painting a box twice gives the same pixels.
async fn resume_staged(
    deps: &BackfillDeps,
    frame: &ImageBacklogFrame,
    quality: u8,
) -> Result<Outcome, ()> {
    let path = contained(&deps.media_dir, &frame.media_path).ok_or(())?;
    let stored = deps.reader.frame_boxes(frame.id).await.map_err(|_| ())?;
    let regions: Vec<NormalizedBox> =
        stored.iter().filter(|row| row.redacted).map(region).collect();
    let boxes: Vec<OcrBoxWrite> = stored.into_iter().map(rewrite).collect();
    if regions.is_empty() {
        // Staging is only for a painted image; without its boxes the image
        // cannot be shown to be safe.
        return finish(deps, frame, boxes, true, Outcome::Dropped).await;
    }
    let opened = deps.writer.open_segment_key(frame.ts).await.map_err(|_| ())?;
    let decode = deps.decode;
    let id = frame.id;
    let key = Arc::new(opened.key);
    let key_id = opened.key_id;
    let (read_key, target) = (Arc::clone(&key), path.clone());
    let jpeg = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, CoreError> {
        let sealed = read_sealed(&read_key, id, &target)?;
        let (rgba, width, height) = decode(&sealed)?;
        repaint_stored_image(&rgba, width, height, &regions, quality)
    })
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    write_sealed(key, key_id, id, jpeg, path).await?;
    finish(deps, frame, boxes, false, Outcome::Replaced).await
}

/// Encrypts `jpeg` for the frame and atomically replaces `path`.
async fn write_sealed(
    key: Arc<aftersight_crypto::SegmentKey>,
    key_id: aftersight_crypto::MediaKeyId,
    id: FrameId,
    jpeg: Vec<u8>,
    path: PathBuf,
) -> Result<(), ()> {
    tokio::task::spawn_blocking(move || encrypt_to_file(&key, &key_id, id, &jpeg[..], &path))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

/// Marks the frame done; deletes a dropped image, or one written for a frame
/// forgotten meanwhile.
async fn finish(
    deps: &BackfillDeps,
    frame: &ImageBacklogFrame,
    boxes: Vec<OcrBoxWrite>,
    drop_image: bool,
    outcome: Outcome,
) -> Result<Outcome, ()> {
    let cleanup = DirectoryMediaCleanup::new(&deps.media_dir);
    match deps.writer.finish_image_redaction(frame.id, boxes, drop_image).await {
        Ok(ImageRedactionFinish::Dropped { media_path }) => {
            let _ = cleanup.remove(&media_path);
            Ok(outcome)
        }
        Ok(ImageRedactionFinish::Kept) => Ok(outcome),
        Ok(ImageRedactionFinish::Gone) => {
            // Forgotten while it was processed: forget already removed its
            // file, and a file written since must not outlive the row.
            if matches!(outcome, Outcome::Replaced) {
                let _ = cleanup.remove(&frame.media_path);
            }
            Ok(Outcome::Forgotten)
        }
        Err(_) => Err(()),
    }
}

#[allow(clippy::cast_possible_truncation)] // Stored boxes are 0..1.
fn region(row: &OcrBoxRow) -> NormalizedBox {
    NormalizedBox { x: row.x as f32, y: row.y as f32, width: row.w as f32, height: row.h as f32 }
}

#[allow(clippy::cast_possible_truncation)] // Stored boxes are 0..1.
fn rewrite(row: OcrBoxRow) -> OcrBoxWrite {
    OcrBoxWrite {
        x: row.x as f32,
        y: row.y as f32,
        w: row.w as f32,
        h: row.h as f32,
        text: row.text,
        redacted: row.redacted,
    }
}

fn read_sealed(
    key: &aftersight_crypto::SegmentKey,
    id: FrameId,
    path: &Path,
) -> Result<Vec<u8>, CoreError> {
    let file = aftersight_fs::secure_open_read(path)?;
    let len = file.metadata().map_err(|_| CoreError::io("the stored image cannot be read"))?.len();
    if len > MAX_FILE_BYTES {
        return Err(CoreError::io("the stored image is too large"));
    }
    let mut reader = decrypt_stream(key, id, file)?;
    let mut out = Vec::new();
    reader.read_to_end(&mut out).map_err(|_| CoreError::io("the stored image cannot be read"))?;
    Ok(out)
}

/// `relative` under `media_dir`, or `None` when it could leave it.
fn contained(media_dir: &Path, relative: &str) -> Option<PathBuf> {
    let path = Path::new(relative);
    let normal = !relative.is_empty()
        && !relative.contains('\0')
        && path.components().all(|component| matches!(component, Component::Normal(_)));
    normal.then(|| media_dir.join(path))
}

async fn audit(deps: &BackfillDeps, action: &str, target: Option<&str>, result: &str) {
    let now = deps.clock.now_ms();
    if deps.writer.append_chained_audit(now, None, action, target, result).await.is_err() {
        tracing::warn!("the stored-image redaction audit row was not written");
    }
}

// The fixture is encrypted with a fixed test key: `test-keystore` only (CI runs it).
#[cfg(all(test, feature = "test-keystore"))]
#[path = "image_backfill_tests.rs"]
mod tests;
