//! Host bindings generated from `lenses/wit` (world `aftersight:lens/lens`)
//! and from the one WASI interface the host links, `wasi:random/random`.
//!
//! Every import is `trappable`: a host function returns
//! `wasmtime::Result<_>`, and an `Err` traps the guest. Host functions use
//! that only for the run's own stop reasons (deadline, revoked permit,
//! misuse); refusals the lens should see are the typed `error` enum.

wasmtime::component::bindgen!({
    path: "../../lenses/wit",
    world: "lens",
    imports: { default: trappable },
});

/// `wasi:random/random` only. Its version is the newest 0.2 release the
/// host knows; wasmtime's linker matches any `0.2.x` import to it.
pub mod wasi_random {
    wasmtime::component::bindgen!({
        inline: "
            package wasi:random@0.2.6;

            interface random {
                get-random-bytes: func(len: u64) -> list<u8>;
                get-random-u64: func() -> u64;
            }

            world random-only {
                import random;
            }
        ",
        world: "random-only",
        imports: { default: trappable },
    });
}
