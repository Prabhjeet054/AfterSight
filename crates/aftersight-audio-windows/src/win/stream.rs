//! One WASAPI capture stream on its own thread: a microphone endpoint
//! (`IMMDevice::Activate`) or a process loopback
//! (`ActivateAudioInterfaceAsync` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`).
//!
//! Both are shared mode, event driven (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`),
//! 32-bit float at the requested rate and channel count, converted by the
//! audio engine (`AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`).
//!
//! The capture thread sets everything up (activation, format, event,
//! `IAudioCaptureClient`, a zero buffer sized to the device buffer), reports
//! to the opener, and joins MMCSS ("Audio"). From then until it is stopped
//! it only waits on its two events, copies each packet into the ring, counts
//! it and releases it: no allocation, lock or log. It owns the client and
//! the ring producer, so when it exits the device is released and no sample
//! can reach the ring.
//!
//! A stream the opener gave up on (its deadline passed) is told to stop
//! before it starts and exits without capturing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use aftersight_audio::{AudioError, RingProducer};
use windows::core::{implement, w, Interface, Ref, HSTRING};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;

use super::com::ensure_mta;
use super::endpoints::enumerator;
use crate::model::{LoopbackMode, OpenRequest, StreamCounters};

/// The microphone's device buffer: 200 ms (100 ns units). The loopback
/// passes 0, as Microsoft's ApplicationLoopback sample does.
const MIC_BUFFER_HNS: i64 = 2_000_000;
/// How long the capture thread waits for a buffer before checking again
/// (a loopback with nothing playing signals nothing).
const WAIT_MS: u32 = 2_000;

/// A Win32 event handle shared between the opener and the capture thread.
struct Event(HANDLE);

// SAFETY: an event handle names a process-wide kernel object; SetEvent and
// the waits are documented as callable from any thread. The handle is
// closed once, by the owner's Drop, after the capture thread has exited or
// been detached with its own clone (see `Shared`).
unsafe impl Send for Event {}
// SAFETY: as above; no method takes `&mut`.
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Self, AudioError> {
        // SAFETY: an unnamed auto-reset event, initially unsignaled.
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(|_| AudioError::Device("could not create an event"))
    }

    fn set(&self) {
        // SAFETY: `self.0` is a live event handle.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: closes the handle CreateEventW returned, once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// What the opener and the capture thread share.
struct Shared {
    stop: Event,
    stopping: AtomicBool,
}

/// An open stream. [`close`] stops it and waits for its thread.
pub struct CaptureStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        // Closing is explicit (`close`); a dropped stream still stops.
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.shared.stop.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Stops `stream` and waits until its thread has released the device.
pub(crate) fn close(mut stream: CaptureStream) {
    stream.shared.stopping.store(true, Ordering::SeqCst);
    stream.shared.stop.set();
    if let Some(thread) = stream.thread.take() {
        let _ = thread.join();
    }
}

/// Opens `request` into `sink`, waiting until `deadline` for the thread to
/// report.
pub(crate) fn open(
    request: &OpenRequest,
    sink: RingProducer,
    counters: Arc<StreamCounters>,
    deadline: Instant,
) -> Result<CaptureStream, AudioError> {
    let shared = Arc::new(Shared { stop: Event::new()?, stopping: AtomicBool::new(false) });
    let (report, ready) = sync_channel(1);
    let thread_shared = Arc::clone(&shared);
    let request = request.clone();
    let name = match request {
        OpenRequest::Mic { .. } => "aftersight-wasapi-mic",
        OpenRequest::Loopback { .. } => "aftersight-wasapi-loopback",
    };
    let thread = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || capture_thread(&request, sink, &counters, &thread_shared, &report))
        .map_err(|_| AudioError::Device("could not start the capture thread"))?;
    match ready.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(())) => Ok(CaptureStream { shared, thread: Some(thread) }),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            // Never start late: the thread sees the flag before `Start` and
            // exits, dropping the client and the producer. It is detached.
            shared.stopping.store(true, Ordering::SeqCst);
            shared.stop.set();
            Err(AudioError::Timeout)
        }
    }
}

/// An HRESULT failure as an audio error. `E_ACCESSDENIED` is the
/// microphone privacy switch.
fn map(error: &windows::core::Error, what: &'static str) -> AudioError {
    if error.code() == E_ACCESSDENIED {
        AudioError::PermissionDenied
    } else if error.code() == AUDCLNT_E_DEVICE_INVALIDATED {
        AudioError::Device("the audio device went away")
    } else {
        AudioError::Device(what)
    }
}

/// Completion of `ActivateAudioInterfaceAsync`. Agile, as Microsoft asks of
/// this handler, since Windows calls it on an MTA worker thread.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated {
    done: Mutex<Option<SyncSender<()>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        if let Some(done) = self.done.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = done.send(());
        }
        Ok(())
    }
}

impl IAgileObject_Impl for Activated_Impl {}

/// A process-loopback client for `pid`'s tree.
fn activate_loopback(
    mode: LoopbackMode,
    pid: u32,
    shared: &Shared,
) -> Result<IAudioClient, AudioError> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: match mode {
                    LoopbackMode::Include => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    LoopbackMode::Exclude => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        },
    };
    let blob = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: u32::try_from(size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>())
                            .unwrap_or(0),
                        pBlobData: (&raw mut params).cast(),
                    },
                },
            }),
        },
    };
    let (done, completed) = sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler =
        Activated { done: Mutex::new(Some(done)) }.into();
    // SAFETY: `params` and `blob` live on this frame until the completion is
    // received (or the stream is abandoned below, after which the operation
    // holds its own copy of the parameters). The handler is reference
    // counted, so Windows keeps it alive until its callback has run.
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const blob),
            &handler,
        )
    }
    .map_err(|error| map(&error, "process loopback activation failed"))?;
    wait_completed(&completed, shared)?;
    let mut result = windows::core::HRESULT(0);
    let mut unknown = None;
    // SAFETY: the operation has completed; both out pointers are valid.
    unsafe { operation.GetActivateResult(&raw mut result, &raw mut unknown) }
        .map_err(|error| map(&error, "process loopback activation failed"))?;
    result.ok().map_err(|error| map(&error, "process loopback activation failed"))?;
    let _ = &params;
    unknown
        .ok_or(AudioError::Device("process loopback returned no client"))?
        .cast::<IAudioClient>()
        .map_err(|_| AudioError::Device("process loopback returned no client"))
}

/// Waits for the activation callback, giving up when the opener has.
fn wait_completed(completed: &Receiver<()>, shared: &Shared) -> Result<(), AudioError> {
    loop {
        match completed.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(()) => return Ok(()),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AudioError::Device("process loopback activation failed"))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if shared.stopping.load(Ordering::SeqCst) {
                    return Err(AudioError::Timeout);
                }
            }
        }
    }
}

/// A microphone client for the endpoint `id`.
fn activate_mic(id: &str) -> Result<IAudioClient, AudioError> {
    let enumerator = enumerator().map_err(|error| map(&error, "no device enumerator"))?;
    let id = HSTRING::from(id);
    // SAFETY: `id` is a NUL-terminated endpoint id that outlives the call.
    let device = unsafe { enumerator.GetDevice(&id) }
        .map_err(|error| map(&error, "the microphone is not present"))?;
    // SAFETY: activates the client of a live device.
    unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|error| map(&error, "the microphone could not be activated"))
}

fn float_format(sample_rate: u32, channels: u16) -> WAVEFORMATEX {
    let block = channels * 4;
    WAVEFORMATEX {
        wFormatTag: u16::try_from(WAVE_FORMAT_IEEE_FLOAT).unwrap_or(3),
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Everything the capture loop needs, created before `Start`.
struct Ready {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    buffer_event: Event,
    zeros: Vec<f32>,
    channels: usize,
}

fn prepare(request: &OpenRequest, shared: &Shared) -> Result<Ready, AudioError> {
    ensure_mta();
    let (client, rate, channels, flags, buffer) = match request {
        OpenRequest::Mic { endpoint, sample_rate, channels } => {
            (activate_mic(endpoint)?, *sample_rate, *channels, 0, MIC_BUFFER_HNS)
        }
        OpenRequest::Loopback { target, sample_rate, channels } => (
            activate_loopback(target.mode, target.pid, shared)?,
            *sample_rate,
            *channels,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            0,
        ),
    };
    let format = float_format(rate, channels.max(1));
    let flags = flags
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: `format` is a complete WAVEFORMATEX (cbSize 0) that outlives
    // the call; event-driven shared mode takes a periodicity of 0.
    unsafe {
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer, 0, &raw const format, None)
    }
    .map_err(|error| map(&error, "the audio stream would not initialize"))?;
    let buffer_event = Event::new()?;
    // SAFETY: `buffer_event` is a live event that outlives the client.
    unsafe { client.SetEventHandle(buffer_event.0) }
        .map_err(|error| map(&error, "the audio stream would not take its event"))?;
    // SAFETY: the client is initialized.
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.map_err(|error| map(&error, "no capture service"))?;
    // SAFETY: as above.
    let frames = unsafe { client.GetBufferSize() }.unwrap_or(48_000);
    let channels = usize::from(channels.max(1));
    let zeros = vec![0.0_f32; usize::try_from(frames).unwrap_or(48_000).max(1) * channels];
    Ok(Ready { client, capture, buffer_event, zeros, channels })
}

fn capture_thread(
    request: &OpenRequest,
    mut sink: RingProducer,
    counters: &StreamCounters,
    shared: &Shared,
    report: &SyncSender<Result<(), AudioError>>,
) {
    let ready = match prepare(request, shared) {
        Ok(ready) => ready,
        Err(error) => {
            let _ = report.send(Err(error));
            return;
        }
    };
    if shared.stopping.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: the client is initialized with its event set.
    if let Err(error) = unsafe { ready.client.Start() } {
        let _ = report.send(Err(map(&error, "the audio stream would not start")));
        return;
    }
    let _ = report.send(Ok(()));
    let mut task = 0_u32;
    // SAFETY: registers this thread with MMCSS; reverted below.
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &raw mut task) }.ok();
    run(&ready, &mut sink, counters, shared);
    // SAFETY: the client was started above.
    let _ = unsafe { ready.client.Stop() };
    if let Some(handle) = mmcss {
        // SAFETY: reverts the registration made above, once.
        let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
    }
    // `ready` (client, capture service, event) and `sink` drop here, on this
    // thread: the device is released.
}

/// The real-time loop: wait, copy, count, release. No allocation, lock or log.
fn run(ready: &Ready, sink: &mut RingProducer, counters: &StreamCounters, shared: &Shared) {
    let events = [ready.buffer_event.0, shared.stop.0];
    loop {
        // SAFETY: both handles are live events.
        let woke = unsafe { WaitForMultipleObjects(&events, false, WAIT_MS) };
        if shared.stopping.load(Ordering::Relaxed) {
            return;
        }
        if woke == WAIT_TIMEOUT {
            continue;
        }
        if woke != WAIT_OBJECT_0 {
            return;
        }
        loop {
            // SAFETY: plain call on the started capture service.
            let Ok(packet) = (unsafe { ready.capture.GetNextPacketSize() }) else {
                return;
            };
            if packet == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0_u32;
            let mut flags = 0_u32;
            // SAFETY: valid out pointers; the buffer stays valid until
            // ReleaseBuffer below.
            if unsafe {
                ready.capture.GetBuffer(&raw mut data, &raw mut frames, &raw mut flags, None, None)
            }
            .is_err()
            {
                return;
            }
            let samples = frames as usize * ready.channels;
            let flagged = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            if flagged || data.is_null() {
                let mut left = samples;
                while left > 0 {
                    let take = left.min(ready.zeros.len());
                    sink.push(&ready.zeros[..take]);
                    left -= take;
                }
                counters.count(u64::from(frames), true);
            } else {
                // SAFETY: WASAPI hands `frames` frames of the float format
                // initialized above: `samples` aligned f32 values, valid
                // until ReleaseBuffer.
                let pcm = unsafe { std::slice::from_raw_parts(data.cast::<f32>(), samples) };
                sink.push(pcm);
                counters.count(u64::from(frames), pcm.iter().all(|sample| *sample == 0.0));
            }
            // SAFETY: releases exactly the frames GetBuffer returned.
            if unsafe { ready.capture.ReleaseBuffer(frames) }.is_err() {
                return;
            }
        }
    }
}
