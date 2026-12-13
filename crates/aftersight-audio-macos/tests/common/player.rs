//! Plays a sine from **this** process through the default output, so the
//! process itself is an audio client (what the tap must exclude). Uses the
//! `DefaultOutput` audio unit; the render callback writes the sine into the
//! buffers it is given.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{self, NonNull};

use objc2_audio_toolbox::{
    kAudioUnitManufacturer_Apple, kAudioUnitProperty_SetRenderCallback,
    kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, kAudioUnitSubType_DefaultOutput,
    kAudioUnitType_Output, AURenderCallbackStruct, AudioComponentDescription,
    AudioComponentFindNext, AudioComponentInstanceDispose, AudioComponentInstanceNew,
    AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitInitialize,
    AudioUnitRenderActionFlags, AudioUnitSetProperty, AudioUnitUninitialize,
};
use objc2_core_audio_types::{
    kAudioFormatFlagsNativeFloatPacked, kAudioFormatLinearPCM, AudioBuffer, AudioBufferList,
    AudioStreamBasicDescription, AudioTimeStamp,
};

const RATE: f64 = 48_000.0;

struct Sine {
    phase: f32,
    step: f32,
    amplitude: f32,
}

/// A tone playing from this process until dropped.
pub struct Player {
    unit: AudioUnit,
    sine: NonNull<Sine>,
}

unsafe extern "C-unwind" fn render(
    refcon: NonNull<c_void>,
    _flags: NonNull<AudioUnitRenderActionFlags>,
    _time: NonNull<AudioTimeStamp>,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: `refcon` is the `Sine` registered in `play`, alive until the
    // unit is stopped in `Drop`; only this callback touches it.
    let sine = unsafe { refcon.cast::<Sine>().as_mut() };
    // SAFETY: the unit passes a valid buffer list for the call.
    let Some(list) = (unsafe { data.as_mut() }) else { return 0 };
    let first: *mut AudioBuffer = list.mBuffers.as_mut_ptr();
    let start = sine.phase;
    for index in 0..list.mNumberBuffers as usize {
        // SAFETY: `mNumberBuffers` buffers, contiguous.
        let buffer = unsafe { &mut *first.add(index) };
        let Some(samples) = NonNull::new(buffer.mData.cast::<f32>()) else { continue };
        let count = (frames as usize).min(buffer.mDataByteSize as usize / size_of::<f32>());
        // SAFETY: the buffer holds `mDataByteSize` bytes of f32 (our format).
        let out = unsafe { std::slice::from_raw_parts_mut(samples.as_ptr(), count) };
        sine.phase = start;
        for sample in out {
            *sample = sine.amplitude * sine.phase.sin();
            sine.phase = (sine.phase + sine.step) % std::f32::consts::TAU;
        }
    }
    0
}

/// Starts a sine at `hz` from this process.
pub fn play(hz: f32, amplitude: f32) -> Player {
    let description = AudioComponentDescription {
        componentType: kAudioUnitType_Output,
        componentSubType: kAudioUnitSubType_DefaultOutput,
        componentManufacturer: kAudioUnitManufacturer_Apple,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    // SAFETY: a live description; a null start searches from the beginning.
    let component = unsafe { AudioComponentFindNext(ptr::null_mut(), NonNull::from(&description)) };
    assert!(!component.is_null(), "no default output unit");
    let mut unit: AudioUnit = ptr::null_mut();
    // SAFETY: `component` is valid and `unit` a live out-slot.
    assert_eq!(unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) }, 0);
    let format = AudioStreamBasicDescription {
        mSampleRate: RATE,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagsNativeFloatPacked,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: 1,
        mBitsPerChannel: 32,
        mReserved: 0,
    };
    #[allow(clippy::cast_possible_truncation)]
    let sine = NonNull::from(Box::leak(Box::new(Sine {
        phase: 0.0,
        step: std::f32::consts::TAU * hz / RATE as f32,
        amplitude,
    })));
    let callback =
        AURenderCallbackStruct { inputProc: Some(render), inputProcRefCon: sine.as_ptr().cast() };
    // SAFETY: plain-data properties of the documented types and sizes on a
    // live unit; `sine` outlives the unit's use of it (see `Drop`).
    unsafe {
        let set = |property, value: *const c_void, size: usize| {
            AudioUnitSetProperty(
                unit,
                property,
                kAudioUnitScope_Input,
                0,
                value,
                u32::try_from(size).unwrap(),
            )
        };
        assert_eq!(
            set(
                kAudioUnitProperty_StreamFormat,
                ptr::from_ref(&format).cast(),
                size_of::<AudioStreamBasicDescription>()
            ),
            0
        );
        assert_eq!(
            set(
                kAudioUnitProperty_SetRenderCallback,
                ptr::from_ref(&callback).cast(),
                size_of::<AURenderCallbackStruct>()
            ),
            0
        );
        assert_eq!(AudioUnitInitialize(unit), 0);
        assert_eq!(AudioOutputUnitStart(unit), 0);
    }
    Player { unit, sine }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: stopping off the render thread is synchronous; after it the
        // callback no longer runs, so `sine` can be freed.
        unsafe {
            let _ = AudioOutputUnitStop(self.unit);
            let _ = AudioUnitUninitialize(self.unit);
            let _ = AudioComponentInstanceDispose(self.unit);
            drop(Box::from_raw(self.sine.as_ptr()));
        }
    }
}
