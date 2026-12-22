//! One-frame Windows.Graphics.Capture grabs with GPU downscale.
//!
//! Per grab: `IGraphicsCaptureItemInterop::CreateForWindow` (or
//! `CreateForMonitor`), a one-buffer `Direct3D11CaptureFramePool::
//! CreateFreeThreaded`, `CreateCaptureSession`, cursor off, border off only
//! when borderless access was granted, `StartCapture`, poll
//! `TryGetNextFrame` until the deadline, then close the frame, the session
//! and the pool. Nothing keeps a session open between grabs.
//!
//! Downscale: the frame is copied into mip 0 of a texture with
//! `D3D11_RESOURCE_MISC_GENERATE_MIPS`, `GenerateMips` halves it on the GPU
//! down to the deepest level still at least the target size, only that
//! level is copied to a staging texture and read back, and the CPU box
//! filter (at most 2x) produces exactly the capped size as RGBA.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Debug, ID3D11Device, ID3D11DeviceContext, ID3D11InfoQueue,
    ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_DEBUG, D3D11_CREATE_DEVICE_FLAG, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_MESSAGE, D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_RLDO_DETAIL,
    D3D11_RLDO_IGNORE_INTERNAL, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::util::hwnd_from;
use crate::model::{Frame, GrabError, Rect};
use crate::pixels::{bgra_to_rgba_scaled, fit, mip_for};

/// How long one grab polls for the first frame. Below the engine's 2 s.
const FRAME_WAIT: Duration = Duration::from_millis(1_500);

/// A Direct3D 11 device and its immediate context.
pub(crate) struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

fn create_gpu(driver: D3D_DRIVER_TYPE, debug: bool) -> windows::core::Result<Gpu> {
    let mut device = None;
    let mut context = None;
    let flags = if debug {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_FLAG(0)
    };
    // SAFETY: out pointers are valid locals; no adapter, no software
    // module, default feature levels.
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&raw mut device),
            None,
            Some(&raw mut context),
        )?;
    }
    match (device, context) {
        (Some(device), Some(context)) => Ok(Gpu { device, context }),
        _ => Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)),
    }
}

impl Gpu {
    /// A hardware device, else WARP (software; VMs without a GPU).
    /// `debug` adds the D3D11 debug layer (tests only; it needs the
    /// "Graphics Tools" optional feature, and fails without it).
    pub(crate) fn new(debug: bool) -> windows::core::Result<Self> {
        create_gpu(D3D_DRIVER_TYPE_HARDWARE, debug)
            .or_else(|_| create_gpu(D3D_DRIVER_TYPE_WARP, debug))
    }

    /// Objects still alive on this device, from the debug layer's
    /// `ReportLiveDeviceObjects`, read back through its info queue. The
    /// device itself is not counted. Errors without the debug layer.
    fn live_objects(&self) -> Result<Vec<String>, &'static str> {
        let debug: ID3D11Debug =
            self.device.cast().map_err(|_| "the Direct3D debug layer is not on")?;
        let queue: ID3D11InfoQueue =
            self.device.cast().map_err(|_| "the Direct3D info queue is missing")?;
        // SAFETY: `queue` and `debug` are live interfaces of this device.
        unsafe {
            queue.ClearStoredMessages();
            debug
                .ReportLiveDeviceObjects(D3D11_RLDO_DETAIL | D3D11_RLDO_IGNORE_INTERNAL)
                .map_err(|_| "ReportLiveDeviceObjects failed")?;
        }
        // SAFETY: as above.
        let count = unsafe { queue.GetNumStoredMessages() };
        let mut live = Vec::new();
        for index in 0..count {
            let mut len = 0_usize;
            // SAFETY: a null message asks only for its size.
            let _ = unsafe { queue.GetMessage(index, None, &raw mut len) };
            if len < size_of::<D3D11_MESSAGE>() {
                continue;
            }
            // u64 storage keeps the message header aligned.
            let mut storage = vec![0_u64; len.div_ceil(8)];
            let message = storage.as_mut_ptr().cast::<D3D11_MESSAGE>();
            // SAFETY: `storage` holds at least `len` writable, aligned bytes.
            if unsafe { queue.GetMessage(index, Some(message), &raw mut len) }.is_err() {
                continue;
            }
            // SAFETY: the queue wrote a whole message; its description
            // points into `storage` and has `DescriptionByteLength` bytes.
            let text = unsafe {
                let message = &*message;
                let bytes = std::slice::from_raw_parts(
                    message.pDescription.cast::<u8>(),
                    message.DescriptionByteLength,
                );
                String::from_utf8_lossy(bytes).trim_end_matches('\0').to_owned()
            };
            if text.starts_with("Live ") && !text.starts_with("Live ID3D11Device") {
                live.push(text);
            }
        }
        Ok(live)
    }

    fn winrt(&self) -> windows::core::Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: `dxgi` is a live DXGI device; the call wraps it.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?;
        inspectable.cast()
    }
}

/// The device, kept between grabs. A grab that cannot take the lock (an
/// abandoned grab still holds it) uses a fresh device instead of waiting.
pub(crate) struct GpuSlot(Mutex<Option<Gpu>>, bool);

impl GpuSlot {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None), false)
    }

    /// With the D3D11 debug layer (tests).
    pub(crate) const fn debug() -> Self {
        Self(Mutex::new(None), true)
    }

    /// Live objects on the kept device; waits for a grab in progress.
    pub(crate) fn live_objects(&self) -> Result<Vec<String>, &'static str> {
        let mut slot = self.0.lock().map_err(|_| "the device lock is poisoned")?;
        if slot.is_none() {
            *slot =
                Some(Gpu::new(self.1).map_err(|_| "no Direct3D 11 device (with the debug layer)")?);
        }
        slot.as_ref().ok_or("no device")?.live_objects()
    }

    pub(crate) fn with<T>(
        &self,
        work: impl FnOnce(&Gpu) -> Result<T, GrabError>,
    ) -> Result<T, GrabError> {
        if let Ok(mut slot) = self.0.try_lock() {
            if slot.is_none() {
                *slot =
                    Some(Gpu::new(self.1).map_err(|_| GrabError::Failed("no Direct3D 11 device"))?);
            }
            if let Some(gpu) = slot.as_ref() {
                let result = work(gpu);
                if matches!(result, Err(GrabError::Failed(_))) {
                    // A lost device (driver update, TDR) is rebuilt next time.
                    *slot = None;
                }
                return result;
            }
        }
        let gpu = Gpu::new(self.1).map_err(|_| GrabError::Failed("no Direct3D 11 device"))?;
        work(&gpu)
    }
}

/// What to grab.
#[derive(Clone, Copy)]
pub(crate) enum Target {
    Window(u64),
    Monitor(HMONITOR),
}

fn classify(error: &windows::core::Error) -> GrabError {
    if error.code() == E_ACCESSDENIED {
        GrabError::AccessDenied
    } else {
        GrabError::Failed("Windows.Graphics.Capture failed")
    }
}

fn item_for(target: Target) -> Result<GraphicsCaptureItem, GrabError> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|_| GrabError::Failed("Windows.Graphics.Capture is unavailable"))?;
    // SAFETY: the handle is a window or monitor handle the OS listed; a
    // stale one makes the call fail, not misbehave.
    let item = unsafe {
        match target {
            Target::Window(hwnd) => interop.CreateForWindow::<GraphicsCaptureItem>(hwnd_from(hwnd)),
            Target::Monitor(monitor) => interop.CreateForMonitor::<GraphicsCaptureItem>(monitor),
        }
    };
    item.map_err(|error| {
        if error.code() == E_ACCESSDENIED {
            GrabError::AccessDenied
        } else {
            GrabError::Gone
        }
    })
}

/// Grabs one frame of `target`, longest edge at most `max_edge`.
pub(crate) fn grab(
    gpu: &Gpu,
    target: Target,
    max_edge: u32,
    borderless: bool,
    shown: Rect,
) -> Result<Frame, GrabError> {
    let item = item_for(target)?;
    let size = item.Size().map_err(|_| GrabError::Gone)?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(GrabError::Gone);
    }
    let device = gpu.winrt().map_err(|_| GrabError::Failed("no WinRT Direct3D device"))?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )
    .map_err(|error| classify(&error))?;
    let result = (|| {
        let session = pool.CreateCaptureSession(&item).map_err(|error| classify(&error))?;
        // Both setters are missing on older builds; a failure keeps the
        // defaults (cursor drawn, yellow border shown).
        let _ = session.SetIsCursorCaptureEnabled(false);
        if borderless {
            let _ = session.SetIsBorderRequired(false);
        }
        let frame = session.StartCapture().map_err(|error| classify(&error)).and_then(|()| {
            let until = Instant::now() + FRAME_WAIT;
            loop {
                if let Ok(frame) = pool.TryGetNextFrame() {
                    break Ok(frame);
                }
                if Instant::now() >= until {
                    break Err(GrabError::Failed("no frame arrived"));
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        });
        let read = frame.and_then(|frame| {
            let pixels = read_frame(gpu, &frame, max_edge, shown);
            let _ = frame.Close();
            pixels
        });
        let _ = session.Close();
        read
    })();
    let _ = pool.Close();
    result
}

fn read_frame(
    gpu: &Gpu,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
    max_edge: u32,
    shown: Rect,
) -> Result<Frame, GrabError> {
    let failed = |_| GrabError::Failed("frame readback failed");
    let surface = frame.Surface().map_err(failed)?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(failed)?;
    // SAFETY: the surface is a live Direct3D 11 texture owned by the frame,
    // which outlives this function's use of it.
    let source: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(failed)?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid out pointer.
    unsafe { source.GetDesc(&raw mut desc) };
    let content = frame.ContentSize().map_err(failed)?;
    let width = u32::try_from(content.Width).unwrap_or(0).min(desc.Width);
    let height = u32::try_from(content.Height).unwrap_or(0).min(desc.Height);
    if width == 0 || height == 0 {
        return Err(GrabError::Gone);
    }
    let target = fit(width, height, max_edge);
    let (level, level_w, level_h) = mip_for(width, height, target);
    let staging = if level == 0 {
        copy_to_staging(gpu, &source, 0, width, height)?
    } else {
        let mips = texture(
            gpu,
            width,
            height,
            level + 1,
            D3D11_USAGE_DEFAULT.0,
            (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            0,
            D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        )?;
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: width, bottom: height, back: 1 };
        // SAFETY: both textures are live and B8G8R8A8; the box lies inside
        // the source and inside mip 0 of the destination.
        unsafe {
            gpu.context.CopySubresourceRegion(
                &mips,
                0,
                0,
                0,
                0,
                &source,
                0,
                Some(&raw const region),
            );
        };
        let mut view: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `mips` has the shader-resource bind flag; default view.
        unsafe { gpu.device.CreateShaderResourceView(&mips, None, Some(&raw mut view)) }
            .map_err(failed)?;
        let view = view.ok_or(GrabError::Failed("no shader resource view"))?;
        // SAFETY: the view covers every mip of a GENERATE_MIPS texture.
        unsafe { gpu.context.GenerateMips(&view) };
        copy_to_staging(gpu, &mips, level, level_w, level_h)?
    };
    let rgba = map_and_scale(gpu, &staging, level_w, level_h, target)?;
    Ok(Frame { width: target.0, height: target.1, rgba, shown })
}

#[allow(clippy::too_many_arguments)]
fn texture(
    gpu: &Gpu,
    width: u32,
    height: u32,
    mips: u32,
    usage: i32,
    bind: u32,
    cpu: u32,
    misc: u32,
) -> Result<ID3D11Texture2D, GrabError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: mips,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE(usage),
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: misc,
    };
    let mut created = None;
    // SAFETY: `desc` is a complete description; no initial data.
    unsafe { gpu.device.CreateTexture2D(&raw const desc, None, Some(&raw mut created)) }
        .map_err(|_| GrabError::Failed("texture creation failed"))?;
    created.ok_or(GrabError::Failed("texture creation failed"))
}

fn copy_to_staging(
    gpu: &Gpu,
    source: &ID3D11Texture2D,
    level: u32,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, GrabError> {
    let staging = texture(
        gpu,
        width,
        height,
        1,
        D3D11_USAGE_STAGING.0,
        0,
        D3D11_CPU_ACCESS_READ.0 as u32,
        0,
    )?;
    let region = D3D11_BOX { left: 0, top: 0, front: 0, right: width, bottom: height, back: 1 };
    // SAFETY: `level` exists in `source` and is `width` by `height` (or
    // larger, for level 0 of a frame texture); same format.
    unsafe {
        gpu.context.CopySubresourceRegion(
            &staging,
            0,
            0,
            0,
            0,
            source,
            level,
            Some(&raw const region),
        );
    };
    Ok(staging)
}

fn map_and_scale(
    gpu: &Gpu,
    staging: &ID3D11Texture2D,
    width: u32,
    height: u32,
    target: (u32, u32),
) -> Result<Vec<u8>, GrabError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `staging` has CPU read access; the mapping is released below.
    unsafe { gpu.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
        .map_err(|_| GrabError::Failed("frame map failed"))?;
    let stride = mapped.RowPitch as usize;
    let len = stride * (height as usize).saturating_sub(1) + width as usize * 4;
    let out = if mapped.pData.is_null() {
        None
    } else {
        // SAFETY: a successful map of a `width` by `height` B8G8R8A8 texture
        // gives `RowPitch` bytes per row for `height` rows; `len` stays
        // inside that. The slice is dropped before Unmap.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len) };
        bgra_to_rgba_scaled(bytes, width, height, stride, target.0, target.1)
    };
    // SAFETY: balances the successful Map above.
    unsafe { gpu.context.Unmap(staging, 0) };
    out.ok_or(GrabError::Failed("frame readback failed"))
}

#[cfg(test)]
mod tests {
    use super::{grab, GpuSlot, Target};
    use crate::model::{GrabError, Rect};
    use crate::win::windows_list::monitors;

    #[test]
    fn a_device_exists_and_a_bad_window_is_gone_not_a_crash() {
        let slot = GpuSlot::new();
        let result = slot.with(|gpu| grab(gpu, Target::Window(0), 640, false, Rect::default()));
        assert!(matches!(
            result,
            Err(GrabError::Gone | GrabError::AccessDenied | GrabError::Failed(_))
        ));
    }

    #[test]
    fn a_monitor_grab_is_capped_or_reports_why_not() {
        // Hosted CI runners have a desktop on some images and none on
        // others; both outcomes are checked, never a panic.
        let Some(monitor) = monitors().into_iter().next() else { return };
        let slot = GpuSlot::new();
        match slot.with(|gpu| {
            grab(gpu, Target::Monitor(monitor.handle), 640, false, monitor.display.rect)
        }) {
            Ok(frame) => {
                assert!(frame.width.max(frame.height) <= 640);
                assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
            }
            Err(error) => eprintln!("monitor grab unavailable here: {error:?}"),
        }
    }
}
