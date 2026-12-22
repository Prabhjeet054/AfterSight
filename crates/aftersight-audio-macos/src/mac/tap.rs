//! System audio through a Core Audio process tap (macOS 14.2+): a private,
//! unmuted, mono tap inside a private aggregate device, read with an `IOProc`.
//! Opened and closed on the tap control thread only.
//!
//! `AudioHardwareCreateProcessTap` and `AudioHardwareDestroyProcessTap` do
//! not exist before macOS 14.2, and the app supports 14.0. They are looked up
//! with `dlsym` at run time instead of being linked, so the binary still
//! launches on 14.0 and 14.1 (system audio is then `Unavailable`).
//!
//! The `IOProc` is the only code on the real-time thread: it mixes the tap's
//! buffers to mono into a buffer allocated at open, counts whether the block
//! held any non-zero sample, and copies into the ring. No allocation, lock,
//! log, or system call of ours.

use std::ffi::{c_char, c_void, CStr};
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use aftersight_audio::{AudioError, RingProducer};
use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_core_audio::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
    kAudioAggregateDeviceMainSubDeviceKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceSubDeviceListKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioSubDeviceUIDKey, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey, kAudioTapPropertyFormat, kAudioTapPropertyUID, AudioDeviceCreateIOProcID,
    AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop,
    AudioHardwareCreateAggregateDevice, AudioHardwareDestroyAggregateDevice,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress, CATapDescription,
    CATapMuteBehavior,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatLinearPCM, AudioBuffer, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{ns_string, NSArray, NSNumber, NSProcessInfo};

use super::hal;
use aftersight_audio::engine::system::TapPlan;

/// Frames per `IOProc` call we provision for.
const MAX_FRAMES: usize = 16_384;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// `RTLD_DEFAULT` on Darwin: search every image loaded in the process.
const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;

type CreateTap = unsafe extern "C-unwind" fn(*const CATapDescription, *mut AudioObjectID) -> i32;
type DestroyTap = unsafe extern "C-unwind" fn(AudioObjectID) -> i32;

/// The tap functions, resolved at run time.
#[derive(Clone, Copy)]
pub struct TapApi {
    create: CreateTap,
    destroy: DestroyTap,
}

fn symbol(name: &CStr) -> Option<NonNull<c_void>> {
    // SAFETY: `name` is NUL-terminated; RTLD_DEFAULT searches the loaded
    // images (CoreAudio is linked, so it is loaded). No library is opened.
    NonNull::new(unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) })
}

/// The tap functions, or `None` before macOS 14.2.
pub fn tap_api() -> Option<TapApi> {
    let create = symbol(c"AudioHardwareCreateProcessTap")?;
    let destroy = symbol(c"AudioHardwareDestroyProcessTap")?;
    // SAFETY: both symbols are the documented CoreAudio functions with these
    // C signatures (`OSStatus (CATapDescription*, AudioObjectID*)` and
    // `OSStatus (AudioObjectID)`); a function pointer has the size of a data
    // pointer on Darwin.
    unsafe {
        Some(TapApi {
            create: std::mem::transmute::<*mut c_void, CreateTap>(create.as_ptr()),
            destroy: std::mem::transmute::<*mut c_void, DestroyTap>(destroy.as_ptr()),
        })
    }
}

/// The running macOS version as (major, minor).
pub fn os_version() -> (u32, u32) {
    let version = NSProcessInfo::processInfo().operatingSystemVersion();
    (
        u32::try_from(version.majorVersion).unwrap_or(0),
        u32::try_from(version.minorVersion).unwrap_or(0),
    )
}

/// Counted on the real-time thread, over every tap.
#[derive(Debug, Default)]
pub struct TapCounters {
    /// Callbacks whose block held at least one non-zero sample.
    pub non_zero: AtomicU64,
    /// Callbacks whose block was all zeros.
    pub zero: AtomicU64,
    /// Callbacks larger than the pre-allocated buffer, or in a format we do not read.
    pub skipped: AtomicU64,
}

struct Context {
    sink: RingProducer,
    mono: Box<[f32]>,
    counters: Arc<TapCounters>,
}

/// An open tap. Not `Send`: it stays on the tap control thread.
pub struct TapStream {
    api: TapApi,
    tap: AudioObjectID,
    aggregate: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    context: NonNull<Context>,
}

fn device_error() -> AudioError {
    AudioError::Device("the system audio tap could not be opened")
}

fn tap_format(tap: AudioObjectID) -> Option<AudioStreamBasicDescription> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioTapPropertyFormat,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut format = AudioStreamBasicDescription {
        mSampleRate: 0.0,
        mFormatID: 0,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: 0,
        mBytesPerFrame: 0,
        mChannelsPerFrame: 0,
        mBitsPerChannel: 0,
        mReserved: 0,
    };
    let mut size = u32::try_from(size_of::<AudioStreamBasicDescription>()).ok()?;
    // SAFETY: `format` is a live plain-data ASBD of `size` bytes; the
    // property's data is one ASBD.
    let status = unsafe {
        AudioObjectGetPropertyData(
            tap,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut format).cast(),
        )
    };
    (status == 0).then_some(format)
}

fn cf_key(key: &CStr) -> CFRetained<CFString> {
    CFString::from_str(key.to_str().unwrap_or_default())
}

/// The aggregate device: private, clocked by the output device, holding the tap.
fn aggregate_description(
    output_uid: &str,
    tap_uid: &str,
    own_uid: &str,
) -> CFRetained<CFDictionary<CFString, CFType>> {
    let one = CFNumber::new_i32(1);
    let zero = CFNumber::new_i32(0);
    let output = CFString::from_str(output_uid);
    let tap = CFString::from_str(tap_uid);
    let sub_device = CFDictionary::<CFString, CFType>::from_slices(
        &[&*cf_key(kAudioSubDeviceUIDKey)],
        &[&**output],
    );
    let sub_tap = CFDictionary::<CFString, CFType>::from_slices(
        &[&*cf_key(kAudioSubTapUIDKey), &*cf_key(kAudioSubTapDriftCompensationKey)],
        &[&**tap, &**one],
    );
    let sub_devices = CFArray::from_objects(&[&*sub_device]);
    let sub_taps = CFArray::from_objects(&[&*sub_tap]);
    let name = CFString::from_str("Aftersight system audio");
    let uid = CFString::from_str(own_uid);
    let keys = [
        cf_key(kAudioAggregateDeviceNameKey),
        cf_key(kAudioAggregateDeviceUIDKey),
        cf_key(kAudioAggregateDeviceMainSubDeviceKey),
        cf_key(kAudioAggregateDeviceIsPrivateKey),
        cf_key(kAudioAggregateDeviceIsStackedKey),
        cf_key(kAudioAggregateDeviceTapAutoStartKey),
        cf_key(kAudioAggregateDeviceSubDeviceListKey),
        cf_key(kAudioAggregateDeviceTapListKey),
    ];
    let key_refs: Vec<&CFString> = keys.iter().map(|key| &**key).collect();
    let values: [&CFType; 8] = [&name, &uid, &output, &one, &zero, &one, &sub_devices, &sub_taps];
    CFDictionary::from_slices(&key_refs, &values)
}

fn description(plan: &TapPlan) -> Retained<CATapDescription> {
    let (objects, global) = match plan {
        TapPlan::GlobalExcluding(objects) => (objects, true),
        TapPlan::Only(objects) => (objects, false),
    };
    let numbers: Vec<Retained<NSNumber>> =
        objects.iter().map(|&object| NSNumber::new_u32(object)).collect();
    let array = NSArray::from_retained_slice(&numbers);
    // SAFETY: both initializers take an NSArray of NSNumber process object
    // ids (Apple: `[AudioObjectID]`), which `array` is.
    let tap = unsafe {
        if global {
            CATapDescription::initMonoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &array,
            )
        } else {
            CATapDescription::initMonoMixdownOfProcesses(CATapDescription::alloc(), &array)
        }
    };
    // SAFETY: plain property setters on a live description. Unmuted is the
    // default; it is set explicitly so the user always hears what they heard.
    unsafe {
        tap.setMuteBehavior(CATapMuteBehavior::Unmuted);
        tap.setPrivate(true);
        tap.setName(ns_string!("Aftersight system audio"));
    }
    tap
}

/// Creates the tap and aggregate and starts the `IOProc`. `rate_seen` gets the
/// tap's sample rate even when it does not match `sink` (the supervisor then
/// recreates the stream at that rate).
pub fn open(
    api: TapApi,
    plan: &TapPlan,
    sink: RingProducer,
    counters: Arc<TapCounters>,
    rate_seen: &mut Option<u32>,
) -> Result<TapStream, AudioError> {
    let description = description(plan);
    let mut tap: AudioObjectID = 0;
    // SAFETY: `create` is AudioHardwareCreateProcessTap (resolved by name);
    // `description` is a live CATapDescription and `tap` a live out-slot.
    let status = unsafe { (api.create)(Retained::as_ptr(&description), &raw mut tap) };
    if status != 0 || tap == 0 {
        return Err(device_error());
    }
    let destroy_tap = |error: AudioError| {
        // SAFETY: `tap` was created above and is not used after this.
        let _ = unsafe { (api.destroy)(tap) };
        Err(error)
    };
    let Some(format) = tap_format(tap) else {
        return destroy_tap(device_error());
    };
    // In range, so the cast cannot truncate or change sign.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rate = (8_000.0..=768_000.0)
        .contains(&format.mSampleRate)
        .then(|| format.mSampleRate.round() as u32);
    *rate_seen = rate;
    let readable = format.mFormatID == kAudioFormatLinearPCM
        && format.mFormatFlags & kAudioFormatFlagIsFloat != 0
        && format.mBitsPerChannel == 32
        && format.mChannelsPerFrame >= 1;
    if !readable || rate != Some(sink.sample_rate()) || sink.channels() != 1 {
        return destroy_tap(AudioError::Format("the system audio format changed"));
    }
    let (Some(tap_uid), Some(output)) =
        (hal::get_string(tap, kAudioTapPropertyUID), hal::default_output())
    else {
        return destroy_tap(device_error());
    };
    let own_uid = format!("com.aftersight.system-audio.{}.{tap}", std::process::id());
    let dictionary = aggregate_description(&output.uid, &tap_uid, &own_uid);
    drop(output);
    let mut aggregate: AudioObjectID = 0;
    // SAFETY: the dictionary holds the documented aggregate keys with CF
    // values of the documented types; `aggregate` is a live out-slot.
    let status = unsafe {
        AudioHardwareCreateAggregateDevice(dictionary.as_opaque(), NonNull::from(&mut aggregate))
    };
    if status != 0 || aggregate == 0 {
        return destroy_tap(device_error());
    }
    let context = NonNull::from(Box::leak(Box::new(Context {
        sink,
        mono: vec![0.0; MAX_FRAMES].into_boxed_slice(),
        counters,
    })));
    let mut proc_id: AudioDeviceIOProcID = None;
    // SAFETY: `io_proc` matches AudioDeviceIOProc; `context` stays valid until
    // `teardown` has stopped and destroyed the IOProc.
    let status = unsafe {
        AudioDeviceCreateIOProcID(
            aggregate,
            Some(io_proc),
            context.as_ptr().cast(),
            NonNull::from(&mut proc_id),
        )
    };
    let stream = TapStream { api, tap, aggregate, proc_id, context };
    if status != 0 || stream.proc_id.is_none() {
        teardown(&stream, false);
        return Err(device_error());
    }
    // SAFETY: the IOProc is registered on the live aggregate device. This is
    // the call that shows the system-audio prompt the first time.
    if unsafe { AudioDeviceStart(aggregate, stream.proc_id) } != 0 {
        teardown(&stream, false);
        return Err(device_error());
    }
    Ok(stream)
}

fn teardown(stream: &TapStream, started: bool) -> i32 {
    let mut first_error = 0;
    if started {
        // SAFETY: called off the I/O thread, so the stop is synchronous: the
        // IOProc does not run after it returns.
        first_error = unsafe { AudioDeviceStop(stream.aggregate, stream.proc_id) };
    }
    if stream.proc_id.is_some() {
        // SAFETY: the IOProc was created on this aggregate and is stopped.
        let _ = unsafe { AudioDeviceDestroyIOProcID(stream.aggregate, stream.proc_id) };
    }
    // SAFETY: the aggregate and tap were created by `open` and are not used again.
    unsafe {
        let _ = AudioHardwareDestroyAggregateDevice(stream.aggregate);
        let _ = (stream.api.destroy)(stream.tap);
    }
    // SAFETY: `context` came from `Box::leak` in `open`; the IOProc that used
    // it is stopped and destroyed, so nothing else can reach it.
    drop(unsafe { Box::from_raw(stream.context.as_ptr()) });
    first_error
}

/// Stops the `IOProc` and destroys the aggregate device and the tap.
#[allow(clippy::needless_pass_by_value)] // Consumed so it cannot be used after close.
pub fn close(stream: TapStream) -> Result<(), AudioError> {
    if teardown(&stream, true) == 0 {
        Ok(())
    } else {
        Err(AudioError::Device("the system audio tap did not stop cleanly"))
    }
}

/// The `IOProc`, on the HAL's real-time I/O thread.
///
/// RT rules: no allocation, lock, log, panic path, or system call of ours.
unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    _now: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    _input_time: NonNull<AudioTimeStamp>,
    _output: NonNull<AudioBufferList>,
    _output_time: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the `Context` registered in `open`; only this IOProc
    // touches it while the device runs, and the HAL never runs it twice at once.
    let Some(context) = (unsafe { client.cast::<Context>().as_mut() }) else {
        return 0;
    };
    // SAFETY: the HAL passes a valid input buffer list for the call.
    let list = unsafe { input.as_ref() };
    let count = list.mNumberBuffers as usize;
    let first: *const AudioBuffer = list.mBuffers.as_ptr();
    let mut channels_total = 0_u32;
    let mut frames = usize::MAX;
    for index in 0..count {
        // SAFETY: the list holds `mNumberBuffers` buffers laid out contiguously.
        let buffer = unsafe { &*first.add(index) };
        let channels = (buffer.mNumberChannels as usize).max(1);
        let samples = (buffer.mDataByteSize as usize) / size_of::<f32>();
        frames = frames.min(samples / channels);
        channels_total = channels_total.saturating_add(buffer.mNumberChannels.max(1));
    }
    let Some(mono) =
        (count > 0).then_some(frames).and_then(|frames| context.mono.get_mut(..frames))
    else {
        context.counters.skipped.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    mono.fill(0.0);
    for index in 0..count {
        // SAFETY: as above.
        let buffer = unsafe { &*first.add(index) };
        let channels = (buffer.mNumberChannels as usize).max(1);
        let Some(data) = NonNull::new(buffer.mData.cast::<f32>()) else {
            continue;
        };
        // SAFETY: `mData` holds `mDataByteSize` bytes of f32 samples (the
        // tap's float format, checked at open), at least `frames * channels`.
        let samples = unsafe { std::slice::from_raw_parts(data.as_ptr(), mono.len() * channels) };
        for (frame, out) in samples.chunks_exact(channels).zip(mono.iter_mut()) {
            *out += frame.iter().sum::<f32>();
        }
    }
    #[allow(clippy::cast_precision_loss)] // channel counts are tiny.
    let scale = 1.0 / channels_total.max(1) as f32;
    let mut heard = false;
    for sample in mono.iter_mut() {
        *sample *= scale;
        heard |= *sample != 0.0;
    }
    if heard {
        context.counters.non_zero.fetch_add(1, Ordering::Relaxed);
    } else {
        context.counters.zero.fetch_add(1, Ordering::Relaxed);
    }
    context.sink.push(mono);
    0
}
