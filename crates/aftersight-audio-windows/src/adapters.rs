//! The `aftersight-audio` traits over an [`AudioOs`]: the microphone
//! ([`AudioSource`] + [`MicPlatform`]), system audio ([`AudioSource`] +
//! [`SystemPlatform`]) and meeting signals ([`MeetingPlatform`]).
//!
//! Every stream open, close and device query runs on a control thread
//! (`aftersight-audio-ctl` for the microphone, `aftersight-loopback-ctl` for
//! system audio) through [`ControlHandle`], so a wedged WASAPI call cannot
//! hang the daemon: callers wait 2 s at most, a start that times out is never
//! opened late, and one that opens after its caller gave up is closed at once.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aftersight_audio::engine::control::{ControlHandle, ControlStats, StreamBackend};
use aftersight_audio::engine::mic::{MicPlatform, MicReason, MicSnapshot};
use aftersight_audio::engine::signals::{AppUse, AudioUse, MeetingPlatform};
use aftersight_audio::engine::system::{
    system_audio_device, OutputDevice, SystemPlatform, SystemScope, SystemSnapshot, TapPlan,
    Unavailable,
};
use aftersight_audio::{
    AudioDeviceId, AudioDeviceInfo, AudioError, AudioSource, DeviceKind, MeetingApps, RingProducer,
    WindowSignal,
};

use crate::model::{AudioOs, Flow, OpenRequest, ProcessEntry, StreamCounters};
use crate::rules;

/// Deadline for one OS call made on a control thread.
const OS_DEADLINE: Duration = Duration::from_secs(2);
/// Most windows kept from one meeting poll.
const MAX_WINDOWS: usize = 64;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
        let endpoint = self
            .os
            .endpoints()?
            .into_iter()
            .find(|endpoint| rules::endpoint_device_id(&endpoint.id) == *device)
            .ok_or(AudioError::Device("no such microphone"))?;
        let request = OpenRequest::Mic {
            sample_rate: endpoint.sample_rate,
            channels: endpoint.channels.max(1),
            endpoint: endpoint.id,
        };
        self.os.open(&request, sink, Arc::clone(&self.counters), Instant::now() + OS_DEADLINE)
    }

    fn close(&mut self, stream: O::Stream) -> Result<(), AudioError> {
        self.os.close(stream)
    }

    fn query(&mut self) -> MicSnapshot {
        let devices: Vec<AudioDeviceInfo> =
            self.os.endpoints().unwrap_or_default().iter().map(rules::endpoint_info).collect();
        let sessions = self.os.sessions();
        MicSnapshot {
            permission: rules::permission(self.os.mic_privacy()),
            devices,
            default_input: self.os.default_capture().map(|id| rules::endpoint_device_id(&id)),
            default_input_running: Some(
                sessions.iter().any(|session| session.flow == Flow::Capture && session.active),
            ),
        }
    }
}

/// The microphone: WASAPI shared-mode, event-driven capture of one capture
/// endpoint. Clones share the control thread.
pub struct WindowsMicrophone<O: AudioOs> {
    control: ControlHandle<MicSnapshot>,
    counters: Arc<StreamCounters>,
    os: std::marker::PhantomData<fn() -> O>,
}

impl<O: AudioOs> Clone for WindowsMicrophone<O> {
    fn clone(&self) -> Self {
        Self {
            control: self.control.clone(),
            counters: Arc::clone(&self.counters),
            os: std::marker::PhantomData,
        }
    }
}

impl<O: AudioOs> WindowsMicrophone<O> {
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

impl<O: AudioOs> AudioSource for WindowsMicrophone<O> {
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

impl<O: AudioOs> MicPlatform for WindowsMicrophone<O> {
    fn snapshot(&self, deadline: Instant) -> Option<MicSnapshot> {
        self.control.query(deadline)
    }

    /// The privacy switch turned off mid-run is the same denial as off at
    /// start, with the same guidance.
    fn lost_permission(&self) -> MicReason {
        MicReason::PermissionDenied
    }
}

// ---------------------------------------------------------------------------
// System audio (process loopback)
// ---------------------------------------------------------------------------

/// State shared by the system-audio adapter and its control thread.
#[derive(Default)]
struct LoopbackShared {
    plan: Mutex<Option<TapPlan>>,
    /// The process table of the last snapshot (trees are planned on it).
    processes: Mutex<Vec<ProcessEntry>>,
}

struct LoopbackBackend<O: AudioOs> {
    os: Arc<O>,
    shared: Arc<LoopbackShared>,
    counters: Arc<StreamCounters>,
}

impl<O: AudioOs> StreamBackend for LoopbackBackend<O> {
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
        rules::loopback_availability(self.os.build())
            .map_err(|_| AudioError::Device("this Windows build has no process loopback"))?;
        let plan = lock(&self.shared.plan).clone().ok_or(AudioError::Device("no loopback plan"))?;
        let target = rules::loopback_target(&plan).ok_or(AudioError::Device("an empty plan"))?;
        let request = OpenRequest::Loopback {
            target,
            sample_rate: rules::LOOPBACK_RATE,
            channels: rules::LOOPBACK_CHANNELS,
        };
        self.os.open(&request, sink, Arc::clone(&self.counters), Instant::now() + OS_DEADLINE)
    }

    fn close(&mut self, stream: O::Stream) -> Result<(), AudioError> {
        self.os.close(stream)
    }

    fn query(&mut self) -> SystemSnapshot {
        let processes = self.os.processes();
        let sessions = self.os.sessions();
        let audio = rules::audio_processes(&sessions, &processes);
        *lock(&self.shared.processes) = processes;
        SystemSnapshot {
            output: self.os.default_render().map(|endpoint| OutputDevice {
                uid_hash: rules::endpoint_device_id(&endpoint.id),
                sample_rate: rules::LOOPBACK_RATE,
            }),
            processes: audio,
            own_pid: i32::try_from(self.os.own_pid()).unwrap_or(i32::MAX),
            tap_rate: Some(rules::LOOPBACK_RATE),
        }
    }
}

/// System audio through WASAPI process loopback: one stream that includes
/// the meeting app's process tree (`meetings_only`) or excludes our own
/// (`always`). Clones share the control thread.
pub struct WindowsSystemAudio<O: AudioOs> {
    os: Arc<O>,
    control: ControlHandle<SystemSnapshot>,
    shared: Arc<LoopbackShared>,
    counters: Arc<StreamCounters>,
}

impl<O: AudioOs> Clone for WindowsSystemAudio<O> {
    fn clone(&self) -> Self {
        Self {
            os: Arc::clone(&self.os),
            control: self.control.clone(),
            shared: Arc::clone(&self.shared),
            counters: Arc::clone(&self.counters),
        }
    }
}

impl<O: AudioOs> WindowsSystemAudio<O> {
    /// System audio over `os`, with its control thread.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the thread cannot be spawned.
    pub fn new(os: Arc<O>) -> Result<Self, AudioError> {
        let shared = Arc::new(LoopbackShared::default());
        let counters = Arc::new(StreamCounters::default());
        let backend = LoopbackBackend {
            os: Arc::clone(&os),
            shared: Arc::clone(&shared),
            counters: Arc::clone(&counters),
        };
        let control = ControlHandle::spawn("aftersight-loopback-ctl", move || backend)?;
        Ok(Self { os, control, shared, counters })
    }

    /// The device this source serves.
    #[must_use]
    #[allow(clippy::unused_self)] // A method so callers need no type parameters.
    pub fn device(&self) -> AudioDeviceInfo {
        AudioDeviceInfo {
            uid_hash: system_audio_device(),
            kind: DeviceKind::System,
            name: "System audio".to_owned(),
            sample_rate: rules::LOOPBACK_RATE,
            channels: rules::LOOPBACK_CHANNELS,
        }
    }

    /// Control-thread counters.
    #[must_use]
    pub fn control_stats(&self) -> &ControlStats {
        self.control.stats()
    }
}

impl<O: AudioOs> AudioSource for WindowsSystemAudio<O> {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        if rules::loopback_availability(self.os.build()).is_ok() {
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

impl<O: AudioOs> SystemPlatform for WindowsSystemAudio<O> {
    fn availability(&self) -> Result<(), Unavailable> {
        rules::loopback_availability(self.os.build())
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

    fn plan(
        &self,
        scope: &SystemScope,
        excluded: &[String],
        snapshot: &SystemSnapshot,
    ) -> Option<TapPlan> {
        rules::tree_plan(scope, excluded, snapshot, &lock(&self.shared.processes))
    }

    fn must_pause(&self, plan: &TapPlan, excluded: &[String], snapshot: &SystemSnapshot) -> bool {
        rules::excluded_playing(plan, excluded, snapshot, &lock(&self.shared.processes))
    }

    fn detects_denial(&self) -> bool {
        // No permission gates process loopback; silence is just silence.
        false
    }
}

// ---------------------------------------------------------------------------
// Meeting signals
// ---------------------------------------------------------------------------

/// Meeting signals from audio sessions (who records, who plays), the
/// capability consent store as a cross-check, and top-level windows.
pub struct WindowsMeetingPlatform<O: AudioOs> {
    os: Arc<O>,
    apps: MeetingApps,
}

impl<O: AudioOs> WindowsMeetingPlatform<O> {
    /// Signals over `os`, keeping only window titles `apps` can use.
    #[must_use]
    pub const fn new(os: Arc<O>, apps: MeetingApps) -> Self {
        Self { os, apps }
    }
}

impl<O: AudioOs> MeetingPlatform for WindowsMeetingPlatform<O> {
    fn audio(&self, _deadline: Instant) -> AudioUse {
        let own_pid = self.os.own_pid();
        let sessions = self.os.sessions();
        let processes = self.os.processes();
        let audio = rules::audio_processes(&sessions, &processes);
        let processes = rules::with_consent_users(audio, &self.os.consent_in_use(), own_pid);
        let recording = processes.iter().any(|process| process.running_input);
        AudioUse {
            processes,
            own_pid: i32::try_from(own_pid).unwrap_or(i32::MAX),
            default_input_running: Some(recording),
        }
    }

    fn apps(&self) -> AppUse {
        let processes = self.os.processes();
        let table = rules::by_pid(&processes);
        let exe = |pid: u32| table.get(&pid).map(|entry| entry.exe.clone());
        let (windows, foreground) = self.os.windows();
        let mut running: Vec<String> = processes.iter().map(|entry| entry.exe.clone()).collect();
        running.sort();
        running.dedup();
        let windows = windows
            .into_iter()
            .filter(|window| window.on_screen)
            .filter_map(|window| {
                let bundle = exe(window.pid)?;
                // Titles are captured text: kept only where they can matter.
                self.apps
                    .keeps_window(&bundle, &window.title)
                    .then_some(WindowSignal { bundle, title: window.title })
            })
            .take(MAX_WINDOWS)
            .collect();
        AppUse { frontmost: foreground.and_then(exe), running, windows }
    }
}
