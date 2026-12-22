//! Core Audio HAL reads: input devices, the default input, and change
//! listeners. Called on the audio control thread only.
//!
//! A device's UID is hashed into an [`AudioDeviceId`] as soon as it is read;
//! the raw UID is never stored, logged, or returned.

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use aftersight_audio::{AudioDeviceId, AudioDeviceInfo, DeviceKind};
use objc2_core_audio::{
    kAudioDevicePropertyDeviceIsRunningSomewhere, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioHardwarePropertyDefaultInputDevice, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyDevices, kAudioHardwarePropertyProcessObjectList,
    kAudioHardwarePropertyTapList, kAudioObjectPropertyElementMain, kAudioObjectPropertyName,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectSystemObject,
    kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningInput,
    kAudioProcessPropertyIsRunningOutput, kAudioProcessPropertyPID, AudioObjectAddPropertyListener,
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectRemovePropertyListener,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::{CFRetained, CFString};

use aftersight_audio::engine::mic::Wake;
use aftersight_audio::engine::system::AudioProcess;

/// The HAL's system object.
const SYSTEM: AudioObjectID = 1;
const _: () = assert!(kAudioObjectSystemObject == 1);

/// Selectors that mean "the devices or the default input changed".
pub const INPUT_CHANGES: [u32; 2] =
    [kAudioHardwarePropertyDevices, kAudioHardwarePropertyDefaultInputDevice];
/// Selectors that mean "the audio processes or the default output changed".
pub const OUTPUT_CHANGES: [u32; 2] =
    [kAudioHardwarePropertyProcessObjectList, kAudioHardwarePropertyDefaultOutputDevice];

/// An input device and its HAL object id (valid until it is unplugged).
pub struct HalDevice {
    pub object: AudioObjectID,
    pub info: AudioDeviceInfo,
}

fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Plain values every bit pattern of which is valid.
trait Pod: Copy + Default {}
impl Pod for u32 {}
impl Pod for i32 {}
impl Pod for f64 {}

fn get<T: Pod>(object: AudioObjectID, selector: u32, scope: u32) -> Option<T> {
    let address = address(selector, scope);
    let mut value = T::default();
    let mut size = u32::try_from(size_of::<T>()).ok()?;
    // SAFETY: `value` is a live `T` of `size` bytes and any bit pattern is a
    // valid `T` (`Pod`). The HAL writes at most `size` bytes and updates
    // `size`; `address` outlives the call; no qualifier is passed.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    };
    (status == 0 && usize::try_from(size).ok() == Some(size_of::<T>())).then_some(value)
}

fn get_bytes(object: AudioObjectID, selector: u32, scope: u32) -> Option<Vec<u8>> {
    let address = address(selector, scope);
    let mut size = 0_u32;
    // SAFETY: `address` and `size` are live for the call; no qualifier.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if status != 0 || size == 0 {
        return None;
    }
    // u64 storage keeps the HAL's structs aligned; read back as bytes.
    let mut storage = vec![0_u64; usize::try_from(size).ok()?.div_ceil(8)];
    // SAFETY: `storage` holds at least `size` writable bytes; the HAL writes
    // at most `size` and updates it.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(storage.as_mut_ptr().cast::<c_void>())?,
        )
    };
    if status != 0 {
        return None;
    }
    let length = usize::try_from(size).ok()?;
    Some(storage.iter().flat_map(|word| word.to_ne_bytes()).take(length).collect())
}

pub(super) fn get_string(object: AudioObjectID, selector: u32) -> Option<String> {
    let address = address(selector, kAudioObjectPropertyScopeGlobal);
    let mut raw: *const CFString = ptr::null();
    let mut size = u32::try_from(size_of::<*const CFString>()).ok()?;
    // SAFETY: the property's data is one `CFStringRef`; `raw` is a live
    // pointer-sized slot of `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut raw).cast(),
        )
    };
    if status != 0 {
        return None;
    }
    let raw = NonNull::new(raw.cast_mut())?;
    // SAFETY: CFString HAL properties follow the Create rule: the caller owns
    // one reference, which `CFRetained` releases on drop.
    let string = unsafe { CFRetained::from_raw(raw) };
    Some(string.to_string())
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    Some(u32::from_ne_bytes(bytes.get(offset..end)?.try_into().ok()?))
}

/// Total input channels across the device's input streams.
fn input_channels(object: AudioObjectID) -> u32 {
    let Some(bytes) =
        get_bytes(object, kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeInput)
    else {
        return 0;
    };
    let buffers = u32_at(&bytes, offset_of!(AudioBufferList, mNumberBuffers)).unwrap_or(0);
    (0..usize::try_from(buffers).unwrap_or(0))
        .map_while(|index| {
            let start = offset_of!(AudioBufferList, mBuffers) + index * size_of::<AudioBuffer>();
            u32_at(&bytes, start + offset_of!(AudioBuffer, mNumberChannels))
        })
        .fold(0_u32, u32::saturating_add)
}

fn sample_rate(object: AudioObjectID) -> Option<u32> {
    let rate =
        get::<f64>(object, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal)?;
    // In range, so the cast cannot truncate or change sign.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    (8_000.0..=768_000.0).contains(&rate).then(|| rate.round() as u32)
}

/// Input devices present now: anything with at least one input channel.
pub fn input_devices() -> Vec<HalDevice> {
    let Some(bytes) =
        get_bytes(SYSTEM, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal)
    else {
        return Vec::new();
    };
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_ne_bytes(*word))
        .filter_map(|object| {
            let channels = u16::try_from(input_channels(object)).ok().filter(|&count| count > 0)?;
            let uid_hash =
                AudioDeviceId::from_uid(&get_string(object, kAudioDevicePropertyDeviceUID)?);
            let name = get_string(object, kAudioObjectPropertyName).unwrap_or_default();
            let sample_rate = sample_rate(object)?;
            Some(HalDevice {
                object,
                info: AudioDeviceInfo {
                    uid_hash,
                    kind: DeviceKind::Mic,
                    name,
                    sample_rate,
                    channels,
                },
            })
        })
        .collect()
}

/// (devices, taps) on the system object, as this process sees them.
pub fn object_counts() -> (usize, usize) {
    let count = |selector| {
        get_bytes(SYSTEM, selector, kAudioObjectPropertyScopeGlobal)
            .map_or(0, |bytes| bytes.len() / 4)
    };
    (count(kAudioHardwarePropertyDevices), count(kAudioHardwarePropertyTapList))
}

/// Audio client processes the HAL knows (each has a process object).
pub fn audio_processes() -> Vec<AudioProcess> {
    let Some(bytes) =
        get_bytes(SYSTEM, kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyScopeGlobal)
    else {
        return Vec::new();
    };
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_ne_bytes(*word))
        .filter_map(|object| {
            let pid =
                get::<i32>(object, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal)?;
            let bundle_id =
                get_string(object, kAudioProcessPropertyBundleID).filter(|id| !id.is_empty());
            let running_output = get::<u32>(
                object,
                kAudioProcessPropertyIsRunningOutput,
                kAudioObjectPropertyScopeGlobal,
            )
            .is_some_and(|running| running != 0);
            let running_input = get::<u32>(
                object,
                kAudioProcessPropertyIsRunningInput,
                kAudioObjectPropertyScopeGlobal,
            )
            .is_some_and(|running| running != 0);
            Some(AudioProcess { object, pid, bundle_id, running_output, running_input })
        })
        .collect()
}

/// The default output device. `uid` is needed to build the tap's aggregate
/// device and is not kept beyond that call.
pub struct Output {
    pub uid: String,
    pub sample_rate: u32,
}

pub fn default_output() -> Option<Output> {
    let object = get::<u32>(
        SYSTEM,
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|&object| object != 0)?;
    Some(Output {
        uid: get_string(object, kAudioDevicePropertyDeviceUID)?,
        sample_rate: sample_rate(object)?,
    })
}

/// The raw UID, for the hashing test only.
#[cfg(test)]
pub fn raw_uid(object: AudioObjectID) -> Option<String> {
    get_string(object, kAudioDevicePropertyDeviceUID)
}

/// Whether any process has `id` running (the state behind the macOS mic
/// indicator). `None` when the device is not present.
pub fn running_somewhere(id: &AudioDeviceId) -> Option<bool> {
    let device = input_devices().into_iter().find(|found| found.info.uid_hash == *id)?;
    get::<u32>(
        device.object,
        kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioObjectPropertyScopeGlobal,
    )
    .map(|running| running != 0)
}

/// Whether any process has the system default input running.
pub fn default_input_running() -> Option<bool> {
    let device = default_input()?;
    get::<u32>(
        device,
        kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioObjectPropertyScopeGlobal,
    )
    .map(|running| running != 0)
}

/// The system default input's object id.
pub fn default_input() -> Option<AudioObjectID> {
    get::<u32>(SYSTEM, kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal)
        .filter(|&object| object != 0)
}

/// Device-list and default-input listeners. Each change wakes the
/// supervisor, which re-reads the devices (it also re-reads every tick, so a
/// missed notification costs at most one tick).
pub struct Listeners {
    data: *mut c_void,
    installed: Vec<u32>,
}

impl Listeners {
    pub fn install(wake: Arc<Wake>, selectors: &[u32]) -> Self {
        // Leaked on purpose (one small box per microphone backend): the HAL
        // may still be inside the callback while the listener is removed, so
        // the data must outlive removal.
        let data: *mut Arc<Wake> = Box::into_raw(Box::new(wake));
        let data = data.cast::<c_void>();
        let mut installed = Vec::new();
        for &selector in selectors {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: `on_change` matches `AudioObjectPropertyListenerProc`
            // and only reads `data`, a leaked `Arc<Wake>` that is never freed.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    SYSTEM,
                    NonNull::from(&address),
                    Some(on_change),
                    data,
                )
            };
            if status == 0 {
                installed.push(selector);
            }
        }
        Self { data, installed }
    }
}

impl Drop for Listeners {
    fn drop(&mut self) {
        for &selector in &self.installed {
            let address = address(selector, kAudioObjectPropertyScopeGlobal);
            // SAFETY: removes exactly the (proc, data) pair added in `install`.
            let _ = unsafe {
                AudioObjectRemovePropertyListener(
                    SYSTEM,
                    NonNull::from(&address),
                    Some(on_change),
                    self.data,
                )
            };
        }
    }
}

/// Runs on a HAL notification thread (not the audio I/O thread).
unsafe extern "C-unwind" fn on_change(
    _object: AudioObjectID,
    _count: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    data: *mut c_void,
) -> i32 {
    // SAFETY: `data` is the leaked `Arc<Wake>` from `Listeners::install`,
    // never freed, so it is valid for any late call.
    if let Some(wake) = unsafe { data.cast::<Arc<Wake>>().as_ref() } {
        wake.notify();
    }
    0
}
