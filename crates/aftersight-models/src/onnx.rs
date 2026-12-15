//! The process's one ONNX Runtime environment, shared by every engine that
//! opens an ONNX model from a [`crate::VerifiedModelPath`].

use std::sync::OnceLock;

use ort::environment::Environment;

/// ONNX Runtime allows one environment per process, and refuses to build
/// another even after the first is dropped. Every model shares this one.
static ENVIRONMENT: OnceLock<Option<Environment>> = OnceLock::new();

/// `CoreML` first on macOS for sessions that name no provider of their own;
/// ONNX Runtime falls back to the CPU when a provider cannot take the graph.
fn execution_providers() -> Vec<ort::ep::ExecutionProviderDispatch> {
    #[cfg(target_os = "macos")]
    {
        vec![ort::ep::coreml::CoreML::default().build()]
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
