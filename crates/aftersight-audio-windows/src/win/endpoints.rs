//! Capture and render endpoints (`IMMDeviceEnumerator`).

use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, EDataFlow, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Variant::VT_LPWSTR;

use super::com::ensure_mta;
use crate::model::Endpoint;

/// A device enumerator on this thread's apartment.
pub(crate) fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    ensure_mta();
    // SAFETY: plain COM activation of the documented coclass.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// The endpoint id string (`IMMDevice::GetId`).
pub(crate) fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: GetId returns a CoTaskMem string, freed below.
    let id: PWSTR = unsafe { device.GetId() }.ok()?;
    // SAFETY: `id` is a valid NUL-terminated string from GetId.
    let text = unsafe { id.to_string() }.ok();
    // SAFETY: frees the string GetId allocated, once.
    unsafe { CoTaskMemFree(Some(id.0.cast())) };
    text
}

fn friendly_name(device: &IMMDevice) -> String {
    // SAFETY: read-only property store of a live device.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return String::new();
    };
    // SAFETY: the key is a static PROPERTYKEY; the PROPVARIANT is cleared below.
    let Ok(mut value) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return String::new();
    };
    // SAFETY: the union is read only when its tag says it holds a string.
    let name = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        }
    };
    // SAFETY: releases what GetValue allocated in `value`, once.
    let _ = unsafe { PropVariantClear(&raw mut value) };
    name
}

/// The shared-mode mix format's rate and channels.
fn mix_format(device: &IMMDevice) -> Option<(u32, u16)> {
    // SAFETY: activates a client only to read its mix format; never initialized.
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    // SAFETY: GetMixFormat returns a CoTaskMem WAVEFORMATEX, freed below.
    let format = unsafe { client.GetMixFormat() }.ok()?;
    if format.is_null() {
        return None;
    }
    // SAFETY: `format` points at a valid WAVEFORMATEX (packed: read by value).
    let (rate, channels) = unsafe { ((*format).nSamplesPerSec, (*format).nChannels) };
    // SAFETY: frees the format once.
    unsafe { CoTaskMemFree(Some(format.cast_const().cast())) };
    Some((rate, channels))
}

fn endpoint(device: &IMMDevice) -> Option<Endpoint> {
    let id = device_id(device)?;
    let (sample_rate, channels) = mix_format(device)?;
    Some(Endpoint { id, name: friendly_name(device), sample_rate, channels })
}

/// Active endpoints of one flow.
pub(crate) fn active(flow: EDataFlow) -> windows::core::Result<Vec<Endpoint>> {
    let enumerator = enumerator()?;
    // SAFETY: plain enumeration of active endpoints.
    let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }?;
    // SAFETY: as above.
    let count = unsafe { collection.GetCount() }?;
    let mut out = Vec::new();
    for index in 0..count {
        // SAFETY: `index` is below the collection's count.
        if let Ok(device) = unsafe { collection.Item(index) } {
            if let Some(found) = endpoint(&device) {
                out.push(found);
            }
        }
    }
    Ok(out)
}

/// Active capture endpoints.
pub(crate) fn capture() -> windows::core::Result<Vec<Endpoint>> {
    active(eCapture)
}

/// Every active device of one flow, as `IMMDevice`s (for session managers).
pub(crate) fn devices(flow: EDataFlow) -> Vec<IMMDevice> {
    let Ok(enumerator) = enumerator() else {
        return Vec::new();
    };
    // SAFETY: plain enumeration.
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    // SAFETY: as above.
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    // SAFETY: each index is below the count.
    (0..count).filter_map(|index| unsafe { collection.Item(index) }.ok()).collect()
}

/// The default capture endpoint id: communications role, else console.
pub(crate) fn default_capture() -> Option<String> {
    let enumerator = enumerator().ok()?;
    [eCommunications, eConsole].into_iter().find_map(|role| {
        // SAFETY: plain query; fails when there is no capture device.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, role) }.ok()?;
        device_id(&device)
    })
}

/// The default render endpoint (console role).
pub(crate) fn default_render() -> Option<Endpoint> {
    let enumerator = enumerator().ok()?;
    // SAFETY: plain query; fails when there is no output device.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.ok()?;
    endpoint(&device)
}

#[cfg(test)]
mod tests {
    #[test]
    fn endpoints_list_or_report_none_without_audio_hardware() {
        // CI runners often have no audio device: an empty list is fine,
        // an error from the enumerator is not.
        let capture = super::capture().expect("the device enumerator works");
        for endpoint in &capture {
            assert!(!endpoint.id.is_empty());
            assert!(endpoint.sample_rate >= 8_000 && endpoint.channels >= 1);
        }
        if let Some(id) = super::default_capture() {
            assert!(capture.iter().any(|endpoint| endpoint.id == id));
        }
        let _ = super::default_render();
    }
}
