//! What the Windows OS layer reports, in plain data, and the [`AudioOs`]
//! trait the adapters are written against. The real OS is `win::WinAudioOs`;
//! the tests and the conformance suite use a fake, so every rule and adapter
//! runs on every CI leg.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use aftersight_audio::{AudioError, RingProducer};

/// An active capture endpoint (`IMMDevice`, `eCapture`, `DEVICE_STATE_ACTIVE`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint {
    /// The endpoint id string (`IMMDevice::GetId`). Hashed before it leaves
    /// the backend; never logged.
    pub id: String,
    /// `PKEY_Device_FriendlyName`. Shown in settings; never logged.
    pub name: String,
    /// The shared-mode mix rate (`IAudioClient::GetMixFormat`).
    pub sample_rate: u32,
    /// The mix format's channel count.
    pub channels: u16,
}

/// Which way an audio session flows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Flow {
    /// Playback (`eRender`).
    Render,
    /// Recording (`eCapture`).
    Capture,
}

/// One audio session on an active endpoint (`IAudioSessionControl2`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Session {
    /// The owning process (for a cross-process session, the process that
    /// created it: `AUDCLNT_S_NO_SINGLE_PROCESS`).
    pub pid: u32,
    /// Render or capture.
    pub flow: Flow,
    /// `AudioSessionStateActive`: at least one stream is running.
    pub active: bool,
}

/// One process (`PROCESSENTRY32W`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessEntry {
    /// Process id.
    pub pid: u32,
    /// Parent process id (may name a process that has since exited, or a
    /// reused id; tree walks stop on cycles and at a depth limit).
    pub parent: u32,
    /// Lowercase image name (`zoom.exe`): the Windows app id.
    pub exe: String,
}

/// A top-level window, for meeting signals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopWindow {
    /// Owning process.
    pub pid: u32,
    /// Its title. Dropped at the source unless it can matter for detection.
    pub title: String,
    /// Visible, not minimized, not cloaked.
    pub on_screen: bool,
}

/// What the loopback captures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopbackMode {
    /// Only this process tree (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`).
    Include,
    /// Everything but this process tree (`..._EXCLUDE_TARGET_PROCESS_TREE`).
    Exclude,
}

/// One process loopback: a mode and the root of the tree it names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopbackTarget {
    /// Include or exclude the tree.
    pub mode: LoopbackMode,
    /// The root process of the tree.
    pub pid: u32,
}

/// A stream to open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenRequest {
    /// A microphone: shared mode, event driven, at the endpoint's mix rate.
    Mic {
        /// The endpoint id.
        endpoint: String,
        /// Requested rate (the mix rate).
        sample_rate: u32,
        /// Requested channels (the mix channels).
        channels: u16,
    },
    /// System audio through process loopback.
    Loopback {
        /// The tree to include or exclude.
        target: LoopbackTarget,
        /// Requested rate.
        sample_rate: u32,
        /// Requested channels.
        channels: u16,
    },
}

/// Microphone access as the OS privacy settings report it (read only;
/// desktop apps are never prompted on Windows).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MicPrivacy {
    /// Allowed, or no setting found (the Windows default allows).
    Allowed,
    /// "Microphone access" or "Let desktop apps access your microphone" is off.
    Denied,
}

/// Buffers a stream delivered, read by the system-audio supervisor's denial
/// check and the live tests. Written by the capture thread with relaxed
/// atomics only.
#[derive(Debug, Default)]
pub struct StreamCounters {
    /// Buffers with at least one non-zero sample.
    pub non_zero: AtomicU64,
    /// Buffers of only zeros, or flagged `AUDCLNT_BUFFERFLAGS_SILENT`.
    pub zero: AtomicU64,
    /// Frames delivered in all.
    pub frames: AtomicU64,
}

impl StreamCounters {
    /// Counts one buffer of `frames` frames.
    pub fn count(&self, frames: u64, silent: bool) {
        if silent {
            self.zero.fetch_add(1, Ordering::Relaxed);
        } else {
            self.non_zero.fetch_add(1, Ordering::Relaxed);
        }
        self.frames.fetch_add(frames, Ordering::Relaxed);
    }

    /// (non-zero buffers, zero buffers).
    #[must_use]
    pub fn buffers(&self) -> (u64, u64) {
        (self.non_zero.load(Ordering::Relaxed), self.zero.load(Ordering::Relaxed))
    }
}

/// The Windows calls the adapters make. Every method may be called from any
/// thread; the real implementation joins the COM multithreaded apartment on
/// the calling thread first. None of them prompts the user.
pub trait AudioOs: Send + Sync + 'static {
    /// An open stream. It lives on the control thread that opened it.
    type Stream;

    /// Active capture endpoints.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the device enumerator fails.
    fn endpoints(&self) -> Result<Vec<Endpoint>, AudioError>;
    /// The default capture endpoint id: the communications role
    /// (`eCommunications`, what meeting apps use), else the console role.
    fn default_capture(&self) -> Option<String>;
    /// The default render endpoint (id and mix rate), for system audio.
    fn default_render(&self) -> Option<Endpoint>;
    /// Microphone privacy, read from the settings store. Never prompts.
    fn mic_privacy(&self) -> MicPrivacy;
    /// Sessions on every active render and capture endpoint.
    fn sessions(&self) -> Vec<Session>;
    /// Every process.
    fn processes(&self) -> Vec<ProcessEntry>;
    /// Image names the capability consent store shows using the microphone
    /// now (`LastUsedTimeStop == 0`). Undocumented by Microsoft: a
    /// cross-check only, never the sole basis for a decision about another
    /// app's audio.
    fn consent_in_use(&self) -> Vec<String>;
    /// Top-level windows, front to back, and the foreground process.
    fn windows(&self) -> (Vec<TopWindow>, Option<u32>);
    /// The OS build number (`CurrentBuildNumber`).
    fn build(&self) -> u32;
    /// This process's id.
    fn own_pid(&self) -> u32;
    /// Opens a stream into `sink`. The capture thread only copies into the
    /// ring and counts into `counters`.
    ///
    /// # Errors
    ///
    /// [`AudioError::PermissionDenied`] when microphone privacy refuses the
    /// device (`E_ACCESSDENIED`), [`AudioError::Timeout`] past `deadline`,
    /// [`AudioError::Device`] or [`AudioError::Format`] otherwise.
    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<Self::Stream, AudioError>;
    /// Stops a stream and releases the device: once this returns, the
    /// capture thread has exited and the OS microphone indicator can turn off.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`]. The stream is gone either way.
    fn close(&self, stream: Self::Stream) -> Result<(), AudioError>;
}
