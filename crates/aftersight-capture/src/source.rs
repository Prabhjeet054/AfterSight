//! Traits a platform backend implements. This crate does not call an OS API.

use std::time::Instant;

use futures_core::Stream;

use aftersight_core::CoreError;

use crate::model::{AxSnapshot, Image, Monitor, TextBlock, Trigger};
use crate::pool::RgbaBuffer;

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
    /// Relative path of the encrypted file.
    pub path: String,
}

/// Turns JPEG bytes into an encrypted file. Plaintext is not written.
pub trait MediaSealer: Send + Sync {
    /// Seals `jpeg` and returns the relative path.
    ///
    /// # Errors
    ///
    /// Key or I/O failure. The message does not include pixels or paths.
    fn seal(&self, jpeg: &[u8], ts: i64, monitor_id: i64) -> Result<SealedMedia, CoreError>;
}
