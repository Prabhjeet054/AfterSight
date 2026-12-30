//! Host errors. Fixed text only: no lens output, no wasmtime message.

/// Why the host could not load or run a lens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LensError {
    /// wasmtime refused the engine configuration or the linker.
    #[error("the lens engine could not start")]
    Engine,
    /// The component is over the size cap.
    #[error("the lens component is too large")]
    TooLarge,
    /// The bytes are not a valid component, or it does not export `handle`
    /// with the world's signature.
    #[error("the lens component is not valid")]
    Invalid,
    /// The component imports something the host does not provide (a WASI
    /// filesystem, sockets, environment, clocks, or an unknown interface).
    #[error("the lens imports something the host does not provide")]
    UnknownImport,
    /// The compiled-component cache directory is unusable.
    #[error("the lens cache is unavailable")]
    Cache,
    /// Recording the run failed.
    #[error("the lens run could not be recorded")]
    Record,
}
