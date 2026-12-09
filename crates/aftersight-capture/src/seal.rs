//! ASM1 media files. The path is `yyyy/mm/dd/<segment_id>/<frame_id>.asm` under the media directory.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use aftersight_core::{format_utc_date, CoreError, FrameId, SegmentId};
use aftersight_crypto::encrypt_to_file;
use aftersight_db::{DbWriter, DirectoryMediaCleanup, MediaCleanup};
use aftersight_fs::ensure_private_dir;

use crate::error::CaptureError;
use crate::source::{MediaSealer, SealedMedia};

static FRAME_SEQ: AtomicU64 = AtomicU64::new(1);

/// A positive frame id derived from `ts` and a process-local sequence.
///
/// The database insert uses this id, and the ASM1 header authenticates it.
#[must_use]
pub fn next_frame_id(ts: i64) -> FrameId {
    let seq = FRAME_SEQ.fetch_add(1, Ordering::Relaxed) & 0x3FF;
    let base = u64::try_from(ts.max(0)).unwrap_or(0);
    let raw = (base << 10) | seq;
    let raw = i64::try_from(raw).unwrap_or(i64::MAX);
    FrameId::from_raw(if raw <= 0 { 1 } else { raw })
}

/// Relative path of one encrypted frame, using `/` separators.
#[must_use]
pub fn media_relative(ts: i64, segment: SegmentId, frame: FrameId) -> String {
    let date = format_utc_date(ts);
    let mut parts = date.split('-');
    let year = parts.next().unwrap_or("1970");
    let month = parts.next().unwrap_or("01");
    let day = parts.next().unwrap_or("01");
    format!("{year}/{month}/{day}/{}/{}.asm", segment.as_raw(), frame.as_raw())
}

/// Seals JPEG bytes with the segment key and writes an ASM1 file at mode 0600.
pub struct DbMediaSealer {
    writer: DbWriter,
    media_dir: PathBuf,
}

impl DbMediaSealer {
    /// `media_dir` is the directory `frames.media_path` is relative to.
    #[must_use]
    pub fn new(writer: DbWriter, media_dir: impl Into<PathBuf>) -> Self {
        Self { writer, media_dir: media_dir.into() }
    }

    /// The media directory.
    #[must_use]
    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }
}

impl MediaSealer for DbMediaSealer {
    fn seal<'a>(
        &'a self,
        jpeg: &'a [u8],
        ts: i64,
        frame_id: FrameId,
    ) -> Pin<Box<dyn Future<Output = Result<SealedMedia, CoreError>> + Send + 'a>> {
        Box::pin(async move {
            let opened = self
                .writer
                .open_segment_key(ts)
                .await
                .map_err(|_| CaptureError::backend_error())?;
            let relative = media_relative(ts, opened.segment_id, frame_id);
            let dest = self.media_dir.join(&relative);
            let parent = dest.parent().ok_or_else(CaptureError::backend_error)?;
            ensure_private_dir(parent)?;
            let bytes = jpeg.to_vec();
            let key = opened.key;
            let key_id = opened.key_id;
            let path = dest.clone();
            let joined = tokio::task::spawn_blocking(move || {
                encrypt_to_file(&key, &key_id, frame_id, &bytes[..], &path)
            })
            .await
            .map_err(|_| CaptureError::backend_error())?;
            joined?;
            Ok(SealedMedia { path: relative, frame_id })
        })
    }

    fn discard(&self, relative: &str) {
        let _ = DirectoryMediaCleanup::new(&self.media_dir).remove(relative);
    }
}
