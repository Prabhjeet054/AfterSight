//! Traits a platform backend implements. This crate does not call an OS API.

use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use futures_core::Stream;

use aftersight_config::ScrubLevel;
use aftersight_core::{CoreError, FrameId};

use crate::model::{AxSnapshot, Image, Monitor, TextBlock, Trigger};
use crate::pool::RgbaBuffer;
use crate::region::LocatedText;

/// Captures one monitor into a pooled buffer.
pub trait ScreenSource: Send + Sync {
    /// Displays this backend can see.
    ///
    /// # Errors
    ///
    /// A backend failure. The message does not include window contents.
    fn list_monitors(&self) -> Result<Vec<Monitor>, CoreError>;

    /// Writes one frame into `dest`.
    ///
    /// `dest` is a pooled buffer. Implementations fill it and do not return a
    /// freshly allocated image. When `deadline` has passed, return
    /// [`CoreError`] from [`crate::CaptureError::deadline_error`].
    ///
    /// # Errors
    ///
    /// Deadline or backend failure.
    fn capture(
        &self,
        monitor_id: i64,
        deadline: Instant,
        dest: &mut RgbaBuffer,
    ) -> Result<(), CoreError>;

    /// True when this monitor's front window is protected content.
    ///
    /// The gate calls this before [`capture`](Self::capture). A backend that
    /// cannot see a DRM flag returns false.
    fn protected_content(&self, _monitor_id: i64) -> bool {
        false
    }

    /// True when an excluded app's window is visible on this monitor and
    /// the backend would grab the whole monitor (Windows monitor mode).
    ///
    /// The gate calls this before [`capture`](Self::capture) and skips with
    /// [`crate::SkipReason::ExcludedVisible`]. A backend that excludes apps
    /// before pixels are copied (`SCContentFilter`, per-window capture)
    /// returns false. Because a window can appear between this check and the
    /// grab, such a backend checks again inside `capture` and returns
    /// [`crate::CaptureError::excluded_visible_error`], which the pipeline
    /// also counts as that skip.
    fn excluded_visible(&self, _monitor_id: i64) -> bool {
        false
    }
}

/// Reads the focused window. Password values are not part of the snapshot.
pub trait TextSource: Send + Sync {
    /// The focused application, window, and text.
    ///
    /// # Errors
    ///
    /// Deadline or backend failure. A secure field sets
    /// [`AxSnapshot::contains_secure_field`] and does not put the secret in
    /// `text_nodes`.
    fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError>;

    /// [`focused_text`](Self::focused_text) plus the screen frames of the
    /// text entries that hold a scrubber hit at `level`, at most
    /// [`crate::MAX_LOCATED_NODES`], read inside the same deadline (ADR 0028).
    ///
    /// The default reads no frames. A hit in accessibility text then has no
    /// box, and the pipeline stores that frame without its image.
    ///
    /// # Errors
    ///
    /// As [`focused_text`](Self::focused_text).
    fn located_text(&self, deadline: Instant, level: ScrubLevel) -> Result<LocatedText, CoreError> {
        let _ = level;
        Ok(LocatedText { snapshot: self.focused_text(deadline)?, frames: Vec::new() })
    }
}

/// How carefully OCR reads one frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OcrLevel {
    /// `VNRequestTextRecognitionLevelAccurate`. Used when the burst includes an idle trigger.
    Accurate,
    /// `VNRequestTextRecognitionLevelFast`. Used for every other trigger.
    Fast,
}

/// On-device OCR. The pipeline calls this on a two-thread pool, never on the
/// trigger path. The image stays in this process.
pub trait OcrEngine: Send + Sync {
    /// Recognizes `image` at `level`.
    ///
    /// # Errors
    ///
    /// Deadline or backend failure.
    fn recognize(
        &self,
        image: Image<'_>,
        level: OcrLevel,
        deadline: Instant,
    ) -> Result<Vec<TextBlock>, CoreError>;
}

/// A stream of capture requests. The macOS backend bridges observers into this.
pub trait TriggerSource: Send + Sync {
    /// Triggers until the source stops.
    fn triggers(&self) -> impl Stream<Item = Trigger> + Send;
}

/// Lock, pause, and sleep. The gate reads these before any pixels are taken.
pub trait SystemState: Send + Sync {
    /// The session is locked.
    fn is_screen_locked(&self) -> bool;
    /// Capture was paused by the user or an agent.
    fn is_paused(&self) -> bool;
    /// The machine is asleep.
    fn is_sleeping(&self) -> bool;
}

/// Encrypted media ready to name in a frame row.
pub struct SealedMedia {
    /// Relative path of the encrypted file, under the media directory.
    pub path: String,
    /// Row id bound into the file header. The insert uses the same id.
    pub frame_id: FrameId,
}

/// Turns JPEG bytes into an encrypted file. Plaintext is not written.
pub trait MediaSealer: Send + Sync {
    /// Seals `jpeg` for `frame_id` and returns the relative path.
    ///
    /// # Errors
    ///
    /// Key or I/O failure. The message does not include pixels or paths.
    fn seal<'a>(
        &'a self,
        jpeg: &'a [u8],
        ts: i64,
        frame_id: FrameId,
    ) -> Pin<Box<dyn Future<Output = Result<SealedMedia, CoreError>> + Send + 'a>>;

    /// Deletes a file this sealer wrote. A missing file is success.
    fn discard(&self, relative: &str);
}
