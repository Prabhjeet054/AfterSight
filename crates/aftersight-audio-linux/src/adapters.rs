//! The `aftersight-audio` traits over an [`AudioOs`]: the microphone
//! ([`AudioSource`] + [`MicPlatform`]), system audio ([`AudioSource`] +
//! [`SystemPlatform`]) and meeting signals ([`MeetingPlatform`]).
//!
//! Every stream open, close and graph query runs on a control thread
//! (`aftersight-audio-ctl` for the microphone, `aftersight-sysaudio-ctl` for
//! system audio) through [`ControlHandle`], so a wedged PipeWire call cannot
//! hang the daemon: callers wait 2 s at most, a start that times out is never
//! opened late, and one that opens after its caller gave up is closed at once.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aftersight_audio::engine::control::{ControlHandle, ControlStats, StreamBackend};
use aftersight_audio::engine::mic::{MicPlatform, MicSnapshot};
use aftersight_audio::engine::signals::{AppUse, AudioUse, MeetingPlatform};
use aftersight_audio::engine::system::{
    system_audio_device, SystemPlatform, SystemScope, SystemSnapshot, TapPlan, Unavailable,
};
use aftersight_audio::{
    AudioDeviceId, AudioDeviceInfo, AudioError, AudioSource, DeviceKind, RingProducer,
};

use crate::model::{AudioOs, Graph, LinkPolicy, OpenRequest, ProcessEntry, Server, StreamCounters};
use crate::rules;

/// Deadline for one OS call made on a control thread.
const OS_DEADLINE: Duration = Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn own_pid_i32(pid: u32) -> i32 {
    i32::try_from(pid).unwrap_or(i32::MAX)
}

// ---------------------------------------------------------------------------
// Microphone
// ---------------------------------------------------------------------------

struct MicBackend<O: AudioOs> {
    os: Arc<O>,
    counters: Arc<StreamCounters>,
}

impl<O: AudioOs> StreamBackend for MicBackend<O> {
    type Stream = O::Stream;
    type Snapshot = MicSnapshot;

    fn open(
        &mut self,
        device: &AudioDeviceId,
        sink: RingProducer,
    ) -> Result<O::Stream, AudioError> {
        if self.os.server() != Server::PipeWire {
            return Err(AudioError::Device("no PipeWire server"));
        }
        let graph = self.os.graph();
        let source = graph
            .nodes
            .iter()
            .filter(|node| node.class == crate::model::MediaClass::Source)
            .find(|node| {
                rules::source_device_id(&node.name, node.device_serial.as_deref()) == *device
            })
            .ok_or(AudioError::Device("no such microphone"))?;
        let request = OpenRequest::Mic {
            node: source.name.clone(),
            sample_rate: rules::MIC_RATE,
            channels: rules::MIC_CHANNELS,
        };
        self.os.open(&request, sink, Arc::clone(&self.counters), Instant::now() + OS_DEADLINE)
    }

    fn close(&mut self, stream: O::Stream) -> Result<(), AudioError> {
        self.os.close(stream)
    }

    fn query(&mut self) -> MicSnapshot {
        rules::mic_snapshot(&self.os.graph())
    }
}

/// The microphone: a PipeWire capture stream on one source node. Clones
/// share the control thread.
pub struct LinuxMicrophone<O: AudioOs> {
    control: ControlHandle<MicSnapshot>,
    counters: Arc<StreamCounters>,
    os: std::marker::PhantomData<fn() -> O>,
}

impl<O: AudioOs> Clone for LinuxMicrophone<O> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
            counters: Arc::clone(&self.counters),
            os: std::marker::PhantomData,
        }
    }
}

impl<O: AudioOs> LinuxMicrophone<O> {
    /// A microphone over `os`, with its control thread.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn new(os: Arc<O>) -> Result<Self, AudioError> {
        let counters = Arc::new(StreamCounters::default());
        let backend = MicBackend { os, counters: Arc::clone(&counters) };
        let control = ControlHandle::spawn("aftersight-audio-ctl", move || backend)?;
        Ok(Self { control, counters, os: std::marker::PhantomData })
    }

    /// Control-thread counters (abandoned calls, late opens closed).
    #[must_use]
    pub fn control_stats(&self) -> &ControlStats {
        self.control.stats()
    }

    /// Buffers delivered so far.
    #[must_use]
    pub fn counters(&self) -> &StreamCounters {
        &self.counters
    }
}

impl<O: AudioOs> AudioSource for LinuxMicrophone<O> {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        self.control.query(Instant::now() + OS_DEADLINE).map_or_else(Vec::new, |s| s.devices)
    }

    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        if *device == system_audio_device() {
            return Err(AudioError::Device("system audio is not a microphone"));
        }
        self.control.start(device, sink, deadline)
    }

    fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError> {
        self.control.stop(device, deadline)
    }
}

impl<O: AudioOs> MicPlatform for LinuxMicrophone<O> {
    fn snapshot(&self, deadline: Instant) -> Option<MicSnapshot> {
        self.control.query(deadline)
    }
}

// ---------------------------------------------------------------------------
// System audio (links to app streams, mixed in this process)
// ---------------------------------------------------------------------------

/// State shared by the system-audio adapter and its control thread.
#[derive(Default)]
struct SystemShared {
    plan: Mutex<Option<TapPlan>>,
    /// The policy last sent to the OS layer.
    policy: Mutex<Option<LinkPolicy>>,
    /// The graph and processes of the last snapshot (plans are made on it).
    seen: Mutex<(Graph, Vec<ProcessEntry>)>,
}

struct SystemBackend<O: AudioOs> {
    os: Arc<O>,
    shared: Arc<SystemShared>,
    counters: Arc<StreamCounters>,
}

impl<O: AudioOs> StreamBackend for SystemBackend<O> {
    type Stream = O::Stream;
    type Snapshot = SystemSnapshot;

    fn open(
        &mut self,
        device: &AudioDeviceId,
        sink: RingProducer,
    ) -> Result<O::Stream, AudioError> {
        if *device != system_audio_device() {
            return Err(AudioError::Device("not the system-audio device"));
        }
        rules::availability(self.os.server(), self.os.links_refused())
            .map_err(|_| AudioError::Device("system audio is unavailable"))?;
        if lock(&self.shared.plan).is_none() || lock(&self.shared.policy).is_none() {
            return Err(AudioError::Device("no system-audio plan"));
        }
        let request = OpenRequest::Mix { sample_rate: sink.sample_rate() };
        self.os.open(&request, sink, Arc::clone(&self.counters), Instant::now() + OS_DEADLINE)
    }

    fn close(&mut self, stream: O::Stream) -> Result<(), AudioError> {
        self.os.close(stream)
    }

    fn query(&mut self) -> SystemSnapshot {
        let graph = self.os.graph();
        let processes = self.os.processes();
        let snapshot = SystemSnapshot {
            output: rules::output(&graph),
            processes: rules::audio_processes(&graph),
            own_pid: own_pid_i32(self.os.own_pid()),
            tap_rate: Some(rules::graph_rate(&graph)),
        };
        *lock(&self.shared.seen) = (graph, processes);
        snapshot
    }
}

/// System audio: a capture node in our process that the session manager
/// never connects; the OS layer links app playback streams to it (only the
/// meeting app's in `meetings_only`; all but ours and excluded apps' in
/// `always`), following registry events. Clones share the control thread.
pub struct LinuxSystemAudio<O: AudioOs> {
    os: Arc<O>,
    control: ControlHandle<SystemSnapshot>,
    shared: Arc<SystemShared>,
    counters: Arc<StreamCounters>,
}

impl<O: AudioOs> Clone for LinuxSystemAudio<O> {
    fn clone(&self) -> Self {
        Self {
            os: Arc::clone(&self.os),
            control: self.control.clone(),
            shared: Arc::clone(&self.shared),
            counters: Arc::clone(&self.counters),
        }
    }
}

impl<O: AudioOs> LinuxSystemAudio<O> {
    /// System audio over `os`, with its control thread.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn new(os: Arc<O>) -> Result<Self, AudioError> {
        let shared = Arc::new(SystemShared::default());
        let counters = Arc::new(StreamCounters::default());
        let backend = SystemBackend {
            os: Arc::clone(&os),
            shared: Arc::clone(&shared),
            counters: Arc::clone(&counters),
        };
        let control = ControlHandle::spawn("aftersight-sysaudio-ctl", move || backend)?;
        Ok(Self { os, control, shared, counters })
    }

    /// The device this source serves, at the graph rate.
    #[must_use]
    pub fn device(&self) -> AudioDeviceInfo {
        AudioDeviceInfo {
            uid_hash: system_audio_device(),
            kind: DeviceKind::System,
            name: "System audio".to_owned(),
            sample_rate: rules::graph_rate(&lock(&self.shared.seen).0),
            channels: rules::SYSTEM_CHANNELS,
        }
    }

    /// Control-thread counters.
    #[must_use]
    pub fn control_stats(&self) -> &ControlStats {
        self.control.stats()
    }

    /// Buffers delivered so far.
    #[must_use]
    pub fn counters(&self) -> &StreamCounters {
        &self.counters
    }
}

impl<O: AudioOs> AudioSource for LinuxSystemAudio<O> {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        if self.availability().is_ok() {
            vec![self.device()]
        } else {
            Vec::new()
        }
    }

    fn start(
        &self,
        device: &AudioDeviceId,
        sink: RingProducer,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        self.control.start(device, sink, deadline)
    }

    fn stop(&self, device: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError> {
        self.control.stop(device, deadline)
    }
}

impl<O: AudioOs> SystemPlatform for LinuxSystemAudio<O> {
    fn availability(&self) -> Result<(), Unavailable> {
        rules::availability(self.os.server(), self.os.links_refused())
    }

    fn snapshot(&self, deadline: Instant) -> Option<SystemSnapshot> {
        self.control.query(deadline)
    }

    fn set_plan(&self, plan: TapPlan) {
        *lock(&self.shared.plan) = Some(plan);
    }

    fn tap_callbacks(&self) -> (u64, u64) {
        self.counters.buffers()
    }

    /// The link policy for the scope goes to the OS layer at once, so an
    /// open capture links and unlinks streams without a restart (capturing
    /// less is never held back; a new app stream in `always` is linked as
    /// it appears). The plan itself is stable per scope.
    fn plan(
        &self,
        scope: &SystemScope,
        excluded: &[String],
        snapshot: &SystemSnapshot,
    ) -> Option<TapPlan> {
        let own_pid = u32::try_from(snapshot.own_pid).unwrap_or(0);
        let policy = rules::policy(scope, excluded, own_pid);
        let plan = {
            let seen = lock(&self.shared.seen);
            rules::plan(&policy, &seen.0, &seen.1)
        };
        let mut last = lock(&self.shared.policy);
        if last.as_ref() != Some(&policy) {
            self.os.set_policy(policy.clone());
            *last = Some(policy);
        }
        plan
    }

    /// Excluded apps' streams are never linked, so there is nothing to
    /// pause for.
    fn must_pause(
        &self,
        _plan: &TapPlan,
        _excluded: &[String],
        _snapshot: &SystemSnapshot,
    ) -> bool {
        false
    }

    /// No permission gates links on a host session (a refused link is
    /// reported as [`Unavailable::AppAudioRefused`]); silence is silence.
    fn detects_denial(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Meeting signals
// ---------------------------------------------------------------------------

/// Meeting signals from the PipeWire graph (who records from the default
/// source, who plays) and this user's processes. Wayland gives no list of
/// windows or the frontmost app to a background process, so `frontmost` is
/// `None` and `windows` is empty: browser meetings are known by the URL
/// screen capture reads through AT-SPI (`BrowserUrls`).
pub struct LinuxMeetingPlatform<O: AudioOs> {
    os: Arc<O>,
}

impl<O: AudioOs> LinuxMeetingPlatform<O> {
    /// Signals over `os`.
    #[must_use]
    pub const fn new(os: Arc<O>) -> Self {
        Self { os }
    }
}

impl<O: AudioOs> MeetingPlatform for LinuxMeetingPlatform<O> {
    fn audio(&self, _deadline: Instant) -> AudioUse {
        let own_pid = own_pid_i32(self.os.own_pid());
        if self.os.server() != Server::PipeWire {
            return AudioUse { processes: Vec::new(), own_pid, default_input_running: None };
        }
        let graph = self.os.graph();
        AudioUse {
            processes: rules::audio_processes(&graph),
            own_pid,
            default_input_running: rules::default_input_running(&graph),
        }
    }

    fn apps(&self) -> AppUse {
        let mut running = rules::running_ids(&self.os.processes());
        for node in self.os.graph().nodes {
            running.extend(node.app_ids);
        }
        running.sort();
        running.dedup();
        AppUse { frontmost: None, running, windows: Vec::new() }
    }
}
