//! macOS microphone (permission, HAL devices, AUHAL streams) and system
//! audio (process taps), each behind its own control thread.

mod auhal;
mod hal;
mod permission;
mod signals;
mod tap;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aftersight_audio::{AudioDeviceId, AudioDeviceInfo, AudioError, AudioSource, RingProducer};

use crate::system_os::availability;
use aftersight_audio::engine::control::{ControlHandle, ControlStats, StreamBackend};
use aftersight_audio::engine::mic::{MicPlatform, MicSnapshot, Wake};
use aftersight_audio::engine::system::{
    system_audio_device, OutputDevice, SystemPlatform, SystemSnapshot, TapPlan, Unavailable,
};

pub use auhal::StreamCounters;
pub use permission::{microphone_permission, request_microphone_access};
pub use signals::MacMeetingPlatform;
pub use tap::TapCounters;

/// Deadline for `list_devices`, which has none of its own.
const LIST_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether any process (this one included) has the input device `id`
/// running: the HAL state behind the macOS microphone indicator. `None` when
/// the device is not present.
///
/// A diagnostic for tests and the manual harness: it reads the HAL on the
/// caller's thread, without the control thread's deadline.
#[must_use]
pub fn device_is_running_somewhere(id: &AudioDeviceId) -> Option<bool> {
    hal::running_somewhere(id)
}

/// Lives on the control thread.
struct MacBackend {
    _listeners: hal::Listeners,
    counters: Arc<StreamCounters>,
}

impl StreamBackend for MacBackend {
    type Stream = auhal::AuhalStream;
    type Snapshot = MicSnapshot;

    fn open(
        &mut self,
        device: &AudioDeviceId,
        sink: RingProducer,
    ) -> Result<auhal::AuhalStream, AudioError> {
        let object = hal::input_devices()
            .into_iter()
            .find(|found| found.info.uid_hash == *device)
            .map(|found| found.object)
            .ok_or(AudioError::Device("the microphone is not connected"))?;
        auhal::open(object, sink, Arc::clone(&self.counters))
    }

    fn close(&mut self, stream: auhal::AuhalStream) -> Result<(), AudioError> {
        auhal::close(stream)
    }

    fn query(&mut self) -> MicSnapshot {
        let devices = hal::input_devices();
        let default_input = hal::default_input()
            .and_then(|object| devices.iter().find(|found| found.object == object))
            .map(|found| found.info.uid_hash);
        MicSnapshot {
            permission: microphone_permission(),
            devices: devices.into_iter().map(|found| found.info).collect(),
            default_input,
            default_input_running: hal::default_input_running(),
        }
    }
}

/// The macOS microphone: an [`AudioSource`] for the pipeline and a
/// [`MicPlatform`] for the supervisor. Every Core Audio call runs on the
/// `aftersight-audio-ctl` thread.
#[derive(Clone)]
pub struct MacMicrophone {
    control: ControlHandle<MicSnapshot>,
    counters: Arc<StreamCounters>,
}

impl MacMicrophone {
    /// Starts the control thread and the device listeners, which call `wake`.
    /// Does not touch the microphone or ask for permission.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the control thread cannot start.
    pub fn new(wake: Arc<Wake>) -> Result<Self, AudioError> {
        let counters = Arc::new(StreamCounters::default());
        let shared = Arc::clone(&counters);
        let control = ControlHandle::spawn("aftersight-audio-ctl", move || MacBackend {
            _listeners: hal::Listeners::install(wake, &hal::INPUT_CHANGES),
            counters: shared,
        })?;
        Ok(Self { control, counters })
    }

    /// Input-callback counters: callbacks, render errors, oversize buffers.
    #[must_use]
    pub fn stream_counters(&self) -> &StreamCounters {
        &self.counters
    }

    /// Control-thread counters (abandoned calls, late opens closed).
    #[must_use]
    pub fn stats(&self) -> &ControlStats {
        self.control.stats()
    }
}

impl AudioSource for MacMicrophone {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        self.control
            .query(Instant::now() + LIST_TIMEOUT)
            .map_or_else(Vec::new, |snapshot| snapshot.devices)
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

impl MicPlatform for MacMicrophone {
    fn snapshot(&self, deadline: Instant) -> Option<MicSnapshot> {
        self.control.query(deadline)
    }
}

/// Lives on the tap control thread.
struct TapBackend {
    _listeners: hal::Listeners,
    api: Option<tap::TapApi>,
    plan: Arc<Mutex<Option<TapPlan>>>,
    rate: Arc<AtomicU32>,
    counters: Arc<TapCounters>,
}

impl StreamBackend for TapBackend {
    type Stream = tap::TapStream;
    type Snapshot = SystemSnapshot;

    fn open(
        &mut self,
        device: &AudioDeviceId,
        sink: RingProducer,
    ) -> Result<tap::TapStream, AudioError> {
        if *device != system_audio_device() {
            return Err(AudioError::Device("not the system audio device"));
        }
        let api = self.api.ok_or(AudioError::Device("system audio needs macOS 14.2 or later"))?;
        let plan = self
            .plan
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(AudioError::Device("no tap plan"))?;
        let mut seen = None;
        let result = tap::open(api, &plan, sink, Arc::clone(&self.counters), &mut seen);
        if let Some(rate) = seen {
            self.rate.store(rate, Ordering::Relaxed);
        }
        result
    }

    fn close(&mut self, stream: tap::TapStream) -> Result<(), AudioError> {
        tap::close(stream)
    }

    fn query(&mut self) -> SystemSnapshot {
        let rate = self.rate.load(Ordering::Relaxed);
        SystemSnapshot {
            output: hal::default_output().map(|output| OutputDevice {
                uid_hash: AudioDeviceId::from_uid(&output.uid),
                sample_rate: output.sample_rate,
            }),
            processes: hal::audio_processes(),
            own_pid: i32::try_from(std::process::id()).unwrap_or(-1),
            tap_rate: (rate != 0).then_some(rate),
        }
    }
}

/// System audio on macOS: an [`AudioSource`] with the single device
/// [`system_audio_device`], and the [`SystemPlatform`] for the supervisor.
/// Every Core Audio call runs on the `aftersight-tap-ctl` thread.
///
/// Creating it reads the OS version and resolves the tap functions; it
/// creates no tap and shows no prompt. The prompt appears the first time a
/// tap's aggregate device starts, which only the supervisor does, after the
/// user enables system audio.
#[derive(Clone)]
pub struct MacSystemAudio {
    control: ControlHandle<SystemSnapshot>,
    available: Result<(), Unavailable>,
    plan: Arc<Mutex<Option<TapPlan>>>,
    counters: Arc<TapCounters>,
}

impl MacSystemAudio {
    /// Starts the tap control thread and the process and output listeners.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the control thread cannot start.
    pub fn new(wake: Arc<Wake>) -> Result<Self, AudioError> {
        Self::build(wake, tap::os_version())
    }

    /// As [`MacSystemAudio::new`], but behaving as if macOS were
    /// `major.minor`, for testing the no-tap path on a newer Mac. It can only
    /// take taps away: a version below 14.2 leaves the tap functions
    /// unresolved, so no tap can be created; a version above the real one
    /// changes nothing.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the control thread cannot start.
    pub fn simulating_macos(wake: Arc<Wake>, major: u32, minor: u32) -> Result<Self, AudioError> {
        Self::build(wake, tap::os_version().min((major, minor)))
    }

    fn build(wake: Arc<Wake>, (major, minor): (u32, u32)) -> Result<Self, AudioError> {
        let api = tap::tap_api();
        let available = availability(major, minor, api.is_some());
        let plan = Arc::new(Mutex::new(None));
        let counters = Arc::new(TapCounters::default());
        let (shared_plan, shared_counters) = (Arc::clone(&plan), Arc::clone(&counters));
        let control = ControlHandle::spawn("aftersight-tap-ctl", move || TapBackend {
            _listeners: hal::Listeners::install(wake, &hal::OUTPUT_CHANGES),
            api: available.ok().and(api),
            plan: shared_plan,
            rate: Arc::new(AtomicU32::new(0)),
            counters: shared_counters,
        })?;
        Ok(Self { control, available, plan, counters })
    }

    /// `IOProc` counters: blocks with sound, all-zero blocks, skipped blocks.
    #[must_use]
    pub fn tap_counters(&self) -> &TapCounters {
        &self.counters
    }

    /// Control-thread counters.
    #[must_use]
    pub fn stats(&self) -> &ControlStats {
        self.control.stats()
    }
}

impl AudioSource for MacSystemAudio {
    fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        Vec::new()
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

impl SystemPlatform for MacSystemAudio {
    fn availability(&self) -> Result<(), Unavailable> {
        self.available
    }

    fn snapshot(&self, deadline: Instant) -> Option<SystemSnapshot> {
        self.control.query(deadline)
    }

    fn set_plan(&self, plan: TapPlan) {
        *self.plan.lock().unwrap_or_else(PoisonError::into_inner) = Some(plan);
    }

    fn tap_callbacks(&self) -> (u64, u64) {
        (self.counters.non_zero.load(Ordering::Relaxed), self.counters.zero.load(Ordering::Relaxed))
    }
}

/// Audio objects this process can see: (devices, process taps). A
/// diagnostic for leak checks: a tap and its private aggregate device are
/// visible to the process that made them. Reads only.
#[must_use]
pub fn audio_object_counts() -> (usize, usize) {
    hal::object_counts()
}

/// The macOS version and whether the tap functions resolved: what decides
/// [`Unavailable`]. Reads only; creates nothing.
///
/// # Errors
///
/// Why system audio cannot run on this Mac.
pub fn system_audio_availability() -> Result<(), Unavailable> {
    let (major, minor) = tap::os_version();
    availability(major, minor, tap::tap_api().is_some())
}

#[cfg(test)]
mod tests;
