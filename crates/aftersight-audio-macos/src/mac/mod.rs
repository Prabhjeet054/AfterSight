//! macOS microphone: permission, HAL devices, AUHAL streams, all behind the
//! audio control thread.

mod auhal;
mod hal;
mod permission;

use std::sync::Arc;
use std::time::{Duration, Instant};

use aftersight_audio::{AudioDeviceId, AudioDeviceInfo, AudioError, AudioSource, RingProducer};

use crate::control::{ControlHandle, ControlStats, StreamBackend};
use crate::supervisor::{MicPlatform, MicSnapshot, Wake};

pub use auhal::StreamCounters;
pub use permission::{microphone_permission, request_microphone_access};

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
        let control = ControlHandle::spawn(move || MacBackend {
            _listeners: hal::Listeners::install(wake),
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

#[cfg(test)]
mod tests;
