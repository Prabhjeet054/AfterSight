//! The process's one ONNX Runtime environment, shared by every engine that
//! opens an ONNX model from a [`crate::VerifiedModelPath`].

use std::sync::OnceLock;

use ort::environment::Environment;

/// ONNX Runtime allows one environment per process, and refuses to build
/// another even after the first is dropped. Every model shares this one.
static ENVIRONMENT: OnceLock<Option<Environment>> = OnceLock::new();

/// The GPU provider for sessions that name no provider of their own:
/// `CoreML` on macOS, `DirectML` on Windows when built with the `directml`
/// feature, none elsewhere. ONNX Runtime falls back to the CPU when a
/// provider cannot register (no `DirectX` 12 device) or take the graph.
#[must_use]
pub fn gpu_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    #[cfg(target_os = "macos")]
    {
        vec![ort::ep::coreml::CoreML::default().build()]
    }
    #[cfg(all(windows, feature = "directml"))]
    {
        vec![ort::ep::directml::DirectML::default().build()]
    }
    #[cfg(not(any(target_os = "macos", all(windows, feature = "directml"))))]
    {
        Vec::new()
    }
}

/// Whether this build has a `DirectML` provider (Windows, `directml` feature).
#[must_use]
pub const fn has_directml() -> bool {
    cfg!(all(windows, feature = "directml"))
}

/// Whether this build has ONNX Runtime's CUDA provider (Linux, `cuda`
/// feature; off by default).
#[must_use]
pub const fn has_cuda() -> bool {
    cfg!(all(target_os = "linux", feature = "cuda"))
}

/// The opt-in GPU provider of this build, then the CPU: for sessions that
/// opt in (diarization, embeddings). `DirectML` on Windows with the
/// `directml` feature; CUDA on Linux with the `cuda` feature (off by
/// default: it needs pyke's CUDA build of ONNX Runtime and an NVIDIA driver
/// with CUDA 12). A provider that cannot register (no device, no driver) is
/// skipped by ONNX Runtime and the CPU runs the graph.
#[must_use]
pub fn gpu_then_cpu() -> Vec<ort::ep::ExecutionProviderDispatch> {
    let cpu = ort::ep::cpu::CPU::default().build();
    #[cfg(all(windows, feature = "directml"))]
    {
        vec![ort::ep::directml::DirectML::default().build(), cpu]
    }
    #[cfg(all(target_os = "linux", feature = "cuda"))]
    {
        vec![ort::ep::cuda::CUDA::default().build(), cpu]
    }
    #[cfg(not(any(
        all(windows, feature = "directml"),
        all(target_os = "linux", feature = "cuda")
    )))]
    {
        vec![cpu]
    }
}

/// The environment's default, for sessions that name no provider: `CoreML`
/// on macOS, the CPU elsewhere. `DirectML` is never a default: the tiny
/// streaming VAD runs faster on the CPU than through a GPU round trip, so
/// only sessions that opt in ([`directml_then_cpu`]) use it.
fn execution_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    #[cfg(target_os = "macos")]
    {
        gpu_providers()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// The shared environment, started on first use. `None` when ONNX Runtime
/// could not start; every later call returns `None` too.
#[must_use]
pub fn onnx_environment() -> Option<Environment> {
    ENVIRONMENT
        .get_or_init(|| {
            ort::init()
                .with_name("aftersight-onnx")
                .with_execution_providers(execution_providers())
                .build()
                .ok()
        })
        .clone()
}
