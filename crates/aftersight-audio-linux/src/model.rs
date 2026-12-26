//! What the PipeWire OS layer reports, in plain data, and the [`AudioOs`]
//! trait the adapters are written against. The real OS is
//! `sys::PipeWireOs`; the tests and the conformance suite use a fake, so
//! every rule and adapter runs on every CI leg.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use aftersight_audio::{AudioError, RingProducer};

/// What answers on the user's audio socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Server {
    /// A PipeWire server: the supported path (with `pipewire-pulse` for
    /// PulseAudio apps).
    PipeWire,
    /// Only a PulseAudio server (`$XDG_RUNTIME_DIR/pulse/native` without
    /// PipeWire). Audio is unavailable, with guidance.
    PulseAudioOnly,
    /// No audio server at all.
    None,
}

/// A node's `media.class`, the part the backend cares about.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MediaClass {
    /// `Audio/Source`: a microphone (or another capture device).
    Source,
    /// `Audio/Sink`: an output device.
    Sink,
    /// `Stream/Output/Audio`: an application playing.
    StreamOutput,
    /// `Stream/Input/Audio`: an application recording.
    StreamInput,
    /// Anything else (video, MIDI, virtual devices, filters).
    #[default]
    Other,
}

/// One node of the PipeWire graph.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Node {
    /// The global id (changes when the node is recreated).
    pub id: u32,
    /// `object.serial`: never reused within a server's life.
    pub serial: Option<u64>,
    /// `node.name`. Hashed for device ids; never logged.
    pub name: String,
    /// `node.description` (or `node.nick`). Shown in settings; never logged.
    pub description: String,
    /// The node's media class.
    pub class: MediaClass,
    /// `device.serial` of the node's device, when it has one (USB serials).
    pub device_serial: Option<String>,
    /// The client process (`application.process.id`, else
    /// `pipewire.sec.pid`).
    pub pid: Option<u32>,
    /// The app ids, lowercase, best first (see `rules::app_ids`). Empty for
    /// devices.
    pub app_ids: Vec<String>,
    /// The node is running (its info state is `running`).
    pub running: bool,
}

/// What PipeWire says about the client behind a stream node, before it is
/// turned into app ids.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClientProps {
    /// `application.process.binary`.
    pub binary: Option<String>,
    /// `application.name`.
    pub name: Option<String>,
    /// `pipewire.access.portal.app_id` (sandboxed apps; set by the
    /// portal-aware session manager, not by the app).
    pub portal_app_id: Option<String>,
    /// `application.id` (often the desktop id).
    pub app_id: Option<String>,
}

/// A link between two nodes (any of their ports).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Link {
    /// The node whose output port feeds the link.
    pub output_node: u32,
    /// The node whose input port reads it.
    pub input_node: u32,
}

/// The graph as the backend last saw it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Graph {
    /// Every audio node (sources, sinks, streams) and nothing else.
    pub nodes: Vec<Node>,
    /// Links between them.
    pub links: Vec<Link>,
    /// `default.audio.source` from the `default` metadata: a node name.
    pub default_source: Option<String>,
    /// `default.audio.sink`: a node name.
    pub default_sink: Option<String>,
    /// The graph's clock rate (`clock.rate` from the `settings` metadata).
    pub clock_rate: Option<u32>,
}

/// One process of this user, for the meeting signals' running apps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessEntry {
    /// Process id.
    pub pid: u32,
    /// Its app ids, lowercase, best first: the desktop id of its systemd
    /// scope, then the executable name.
    pub ids: Vec<String>,
}

/// Which app streams the system-audio capture links, applied by the OS
/// layer on every registry event so new app streams are linked (or not) as
/// they appear.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinkPolicy {
    /// `None`: every app stream (`always`). `Some(ids)`: only these apps'
    /// streams (`meetings_only`).
    pub only: Option<Vec<String>>,
    /// Excluded app ids: never linked.
    pub excluded: Vec<String>,
    /// Our own process: never linked.
    pub own_pid: u32,
}

/// A stream to open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenRequest {
    /// A capture stream on one source node, converted by PipeWire to mono
    /// f32 at `sample_rate`.
    Mic {
        /// The source's `node.name` (the stream's `target.object`).
        node: String,
        /// Requested rate.
        sample_rate: u32,
        /// Requested channels.
        channels: u16,
    },
    /// The system-audio capture node: never connected by the session
    /// manager; the OS layer links app streams to it by the current
    /// [`LinkPolicy`] and mixes them in this process.
    Mix {
        /// The graph rate (so no app stream is resampled twice).
        sample_rate: u32,
    },
}

/// Buffers a stream delivered, read by the live tests and the health view.
/// Written by the real-time callback with relaxed atomics only.
#[derive(Debug, Default)]
pub struct StreamCounters {
    /// Buffers with at least one non-zero sample.
    pub non_zero: AtomicU64,
    /// Buffers of only zeros.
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

/// The PipeWire calls the adapters make. Every method may be called from
/// any thread; the real implementation forwards each to its PipeWire thread
/// and waits for the answer. None of them prompts the user.
pub trait AudioOs: Send + Sync + 'static {
    /// An open stream. It lives on the control thread that opened it.
    type Stream;

    /// What answers on the audio socket. The real layer reconnects lazily,
    /// so this can change from `None` to `PipeWire` when the user installs
    /// and starts PipeWire.
    fn server(&self) -> Server;
    /// Whether this process runs inside a Flatpak sandbox (`/.flatpak-info`).
    fn sandboxed(&self) -> bool;
    /// The audio graph now.
    fn graph(&self) -> Graph;
    /// This user's processes.
    fn processes(&self) -> Vec<ProcessEntry>;
    /// This process's id.
    fn own_pid(&self) -> u32;
    /// The session manager refused a link to another app's stream (a
    /// restricted sandbox). Sticky until the next `PipeWire` connection.
    fn links_refused(&self) -> bool;
    /// Sets which app streams the system-audio capture links. Applied at
    /// once to an open capture (links added and removed), and kept for the
    /// next one.
    fn set_policy(&self, policy: LinkPolicy);
    /// Opens a stream into `sink`. The real-time callback only copies (or
    /// mixes) into the ring and counts into `counters`.
    ///
    /// # Errors
    ///
    /// [`AudioError::PermissionDenied`] when PipeWire refuses the stream,
    /// [`AudioError::Timeout`] past `deadline`, [`AudioError::Device`] or
    /// [`AudioError::Format`] otherwise.
    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<Self::Stream, AudioError>;
    /// Disconnects and destroys a stream (and, for the system-audio capture,
    /// its links): once this returns the node is gone from the graph, so the
    /// desktop's microphone indicator can turn off.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] or [`AudioError::Timeout`]. The stream is gone
    /// either way: a stream whose close timed out is destroyed by the
    /// PipeWire thread when it gets to it.
    fn close(&self, stream: Self::Stream) -> Result<(), AudioError>;
}

impl<O: AudioOs> AudioOs for Arc<O> {
    type Stream = O::Stream;

    fn server(&self) -> Server {
        (**self).server()
    }
    fn sandboxed(&self) -> bool {
        (**self).sandboxed()
    }
    fn graph(&self) -> Graph {
        (**self).graph()
    }
    fn processes(&self) -> Vec<ProcessEntry> {
        (**self).processes()
    }
    fn own_pid(&self) -> u32 {
        (**self).own_pid()
    }
    fn links_refused(&self) -> bool {
        (**self).links_refused()
    }
    fn set_policy(&self, policy: LinkPolicy) {
        (**self).set_policy(policy);
    }
    fn open(
        &self,
        request: &OpenRequest,
        sink: RingProducer,
        counters: Arc<StreamCounters>,
        deadline: Instant,
    ) -> Result<Self::Stream, AudioError> {
        (**self).open(request, sink, counters, deadline)
    }
    fn close(&self, stream: Self::Stream) -> Result<(), AudioError> {
        (**self).close(stream)
    }
}
