//! Microphone input through the AUHAL audio unit (`kAudioUnitSubType_HALOutput`
//! with input enabled). Opened and closed on the audio control thread only.
//!
//! The input callback is the only code on the real-time thread. It renders
//! into a buffer allocated at open and copies into the ring: no allocation,
//! lock, log, or system call of ours (`AudioUnitRender` is the HAL's own,
//! real-time-safe pull). Problems are counted in atomics, never logged.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use aftersight_audio::{AudioError, RingProducer};
use objc2_audio_toolbox::{
    kAudioOutputUnitProperty_CurrentDevice, kAudioOutputUnitProperty_EnableIO,
    kAudioOutputUnitProperty_SetInputCallback, kAudioUnitManufacturer_Apple,
    kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitProperty_StreamFormat,
    kAudioUnitScope_Global, kAudioUnitScope_Input, kAudioUnitScope_Output,
    kAudioUnitSubType_HALOutput, kAudioUnitType_Output, AURenderCallbackStruct,
    AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose,
    AudioComponentInstanceNew, AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit,
    AudioUnitGetProperty, AudioUnitInitialize, AudioUnitRender, AudioUnitRenderActionFlags,
    AudioUnitSetProperty, AudioUnitUninitialize,
};
use objc2_core_audio::AudioObjectID;
use objc2_core_audio_types::{
    kAudioFormatFlagsNativeFloatPacked, kAudioFormatLinearPCM, AudioBuffer, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};

/// AUHAL buses: input comes in on element 1, output leaves on element 0.
const INPUT_BUS: u32 = 1;
const OUTPUT_BUS: u32 = 0;
/// Frames per callback we provision for; the HAL rarely asks for more than 4096.
const MAX_FRAMES: u32 = 4_096;

/// Counted on the real-time thread, summed over every stream.
#[derive(Debug, Default)]
pub struct StreamCounters {
    /// Callbacks that delivered samples.
    pub callbacks: AtomicU64,
    /// `AudioUnitRender` failures.
    pub render_errors: AtomicU64,
    /// Callbacks larger than the pre-allocated buffer (skipped).
    pub oversize: AtomicU64,
}

/// What the callback owns. Lives at a fixed heap address from open to close.
struct Context {
    unit: AudioUnit,
    sink: RingProducer,
    buffer: Box<[f32]>,
    channels: u32,
    counters: Arc<StreamCounters>,
}

/// An open microphone stream. Not `Send`: it stays on the control thread.
pub struct AuhalStream {
    unit: AudioUnit,
    context: NonNull<Context>,
}

fn device_error(_status: i32) -> AudioError {
    AudioError::Device("the microphone could not be opened")
}

fn set<T>(
    unit: AudioUnit,
    property: u32,
    scope: u32,
    element: u32,
    value: &T,
) -> Result<(), AudioError> {
    let size = u32::try_from(size_of::<T>()).map_err(|_| device_error(0))?;
    // SAFETY: `unit` is a live AUHAL instance; `value` is a live `T` whose
    // layout is what `property` expects (each caller passes the documented type).
    let status = unsafe {
        AudioUnitSetProperty(unit, property, scope, element, ptr::from_ref(value).cast(), size)
    };
    if status == 0 {
        Ok(())
    } else {
        Err(device_error(status))
    }
}

fn get_format(
    unit: AudioUnit,
    scope: u32,
    element: u32,
) -> Result<AudioStreamBasicDescription, AudioError> {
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
    let mut size =
        u32::try_from(size_of::<AudioStreamBasicDescription>()).map_err(|_| device_error(0))?;
    // SAFETY: `format` is a live, plain-data ASBD of `size` bytes.
    let status = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_StreamFormat,
            scope,
            element,
            NonNull::from(&mut format).cast(),
            NonNull::from(&mut size),
        )
    };
    if status == 0 {
        Ok(format)
    } else {
        Err(device_error(status))
    }
}

fn get_u32(unit: AudioUnit, property: u32, scope: u32, element: u32) -> Option<u32> {
    let mut value = 0_u32;
    let mut size = u32::try_from(size_of::<u32>()).ok()?;
    // SAFETY: `value` is a live u32 of `size` bytes.
    let status = unsafe {
        AudioUnitGetProperty(
            unit,
            property,
            scope,
            element,
            NonNull::from(&mut value).cast(),
            NonNull::from(&mut size),
        )
    };
    (status == 0).then_some(value)
}

fn new_unit() -> Result<AudioUnit, AudioError> {
    let description = AudioComponentDescription {
        componentType: kAudioUnitType_Output,
        componentSubType: kAudioUnitSubType_HALOutput,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    // SAFETY: a null start component searches from the beginning; the
    // description is live for the call.
    let component = unsafe { AudioComponentFindNext(ptr::null_mut(), NonNull::from(&description)) };
    if component.is_null() {
        return Err(AudioError::Device("the system audio unit is unavailable"));
    }
    let mut unit: AudioUnit = ptr::null_mut();
    // SAFETY: `component` came from AudioComponentFindNext; `unit` is a live
    // out-slot.
    let status = unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) };
    if status != 0 || unit.is_null() {
        return Err(device_error(status));
    }
    Ok(unit)
}

/// Disposes `unit` and frees `context`, for failed opens and for close.
fn teardown(unit: AudioUnit, context: Option<NonNull<Context>>, started: bool) -> i32 {
    let mut first_error = 0;
    if started {
        // SAFETY: `unit` is a live, started AUHAL. Called off the I/O thread,
        // so the stop is synchronous: no callback runs after it returns.
        first_error = unsafe { AudioOutputUnitStop(unit) };
    }
    // SAFETY: `unit` is live; uninitializing an uninitialized unit is a no-op error.
    let _ = unsafe { AudioUnitUninitialize(unit) };
    // SAFETY: `unit` is live and is not used again after this.
    let _ = unsafe { AudioComponentInstanceDispose(unit) };
    if let Some(context) = context {
        // SAFETY: `context` came from `Box::into_raw` in `open`, and the unit
        // that called back into it is stopped and disposed, so nothing else
        // can reach it.
        drop(unsafe { Box::from_raw(context.as_ptr()) });
    }
    first_error
}

/// Opens `object` as a microphone and starts delivering into `sink`. The
/// device's format must be the one the ring was made for.
pub fn open(
    object: AudioObjectID,
    sink: RingProducer,
    counters: Arc<StreamCounters>,
) -> Result<AuhalStream, AudioError> {
    let unit = new_unit()?;
    match configure(unit, object, &sink) {
        Ok(channels) => start(unit, sink, channels, counters),
        Err(error) => {
            teardown(unit, None, false);
            Err(error)
        }
    }
}

fn configure(
    unit: AudioUnit,
    object: AudioObjectID,
    sink: &RingProducer,
) -> Result<u32, AudioError> {
    set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, INPUT_BUS, &1_u32)?;
    set(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, OUTPUT_BUS, &0_u32)?;
    set(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &object)?;
    let hardware = get_format(unit, kAudioUnitScope_Input, INPUT_BUS)?;
    // AUHAL does not resample input: the client rate is the device rate.
    if (hardware.mSampleRate - f64::from(sink.sample_rate())).abs() > 0.5
        || hardware.mChannelsPerFrame != u32::from(sink.channels())
    {
        return Err(AudioError::Format("the microphone format changed"));
    }
    let channels = hardware.mChannelsPerFrame;
    let client = AudioStreamBasicDescription {
        mSampleRate: hardware.mSampleRate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
        mBytesPerPacket: 4 * channels,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4 * channels,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    set(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, INPUT_BUS, &client)?;
    let _ =
        set(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0, &MAX_FRAMES);
    Ok(channels)
}

fn start(
    unit: AudioUnit,
    sink: RingProducer,
    channels: u32,
    counters: Arc<StreamCounters>,
) -> Result<AuhalStream, AudioError> {
    let frames = get_u32(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0)
        .unwrap_or(MAX_FRAMES)
        .clamp(MAX_FRAMES, 4 * MAX_FRAMES);
    let samples = usize::try_from(frames * channels).map_err(|_| device_error(0))?;
    let context = Box::new(Context {
        unit,
        sink,
        buffer: vec![0.0; samples].into_boxed_slice(),
        channels,
        counters,
    });
    let context = NonNull::from(Box::leak(context));
    let callback = AURenderCallbackStruct {
        inputProc: Some(input_proc),
        inputProcRefCon: context.as_ptr().cast(),
    };
    let started =
        set(unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, 0, &callback)
            .and_then(|()| {
                // SAFETY: `unit` is a configured AUHAL.
                let status = unsafe { AudioUnitInitialize(unit) };
                if status == 0 {
                    Ok(())
                } else {
                    Err(device_error(status))
                }
            });
    if let Err(error) = started {
        teardown(unit, Some(context), false);
        return Err(error);
    }
    // SAFETY: `unit` is initialized; the callback's context stays valid
    // until `teardown` has stopped and disposed the unit.
    let status = unsafe { AudioOutputUnitStart(unit) };
    if status != 0 {
        teardown(unit, Some(context), false);
        return Err(device_error(status));
    }
    Ok(AuhalStream { unit, context })
}

/// Stops and releases the stream (the macOS mic indicator turns off).
#[allow(clippy::needless_pass_by_value)] // Consumed so it cannot be used after close.
pub fn close(stream: AuhalStream) -> Result<(), AudioError> {
    let status = teardown(stream.unit, Some(stream.context), true);
    if status == 0 {
        Ok(())
    } else {
        Err(AudioError::Device("the microphone did not stop cleanly"))
    }
}

/// The input callback, on the HAL's real-time I/O thread.
///
/// RT rules: no allocation, lock, log, panic path, or system call of ours.
unsafe extern "C-unwind" fn input_proc(
    ref_con: NonNull<c_void>,
    flags: NonNull<AudioUnitRenderActionFlags>,
    time: NonNull<AudioTimeStamp>,
    bus: u32,
    frames: u32,
    _data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `ref_con` is the `Context` registered in `start`. Only this
    // callback touches it while the unit runs (the control thread keeps just
    // the pointer until `teardown`), and the HAL never runs two input
    // callbacks for one unit at once, so this `&mut` is unique.
    let context = unsafe { ref_con.cast::<Context>().as_mut() };
    let samples = usize::try_from(frames)
        .ok()
        .and_then(|frames| frames.checked_mul(usize::try_from(context.channels).ok()?));
    let Some(buffer) = samples.and_then(|samples| context.buffer.get_mut(..samples)) else {
        context.counters.oversize.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    let Ok(bytes) = u32::try_from(size_of_val(buffer)) else {
        context.counters.oversize.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    let mut list = AudioBufferList {
        mNumberBuffers: 1,
        mBuffers: [AudioBuffer {
            mNumberChannels: context.channels,
            mDataByteSize: bytes,
            mData: buffer.as_mut_ptr().cast(),
        }],
    };
    // SAFETY: `context.unit` is the running unit that called us; `list`
    // describes `bytes` writable bytes of `buffer`, interleaved f32 as set on
    // the client format; `flags` and `time` are the HAL's own arguments.
    let status = unsafe {
        AudioUnitRender(context.unit, flags.as_ptr(), time, bus, frames, NonNull::from(&mut list))
    };
    if status != 0 {
        context.counters.render_errors.fetch_add(1, Ordering::Relaxed);
        return status;
    }
    context.sink.push(buffer);
    context.counters.callbacks.fetch_add(1, Ordering::Relaxed);
    0
}
