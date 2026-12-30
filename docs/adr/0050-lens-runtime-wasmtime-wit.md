# ADR 0050: Lens runtime: wasmtime components, WASI Preview 2, WIT interface

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0028". Implemented by P2-15 (host and WIT), P2-17 (host functions), P2-18 (SDK), P2-19 (red-team harness). P2-15 records the pinned wasmtime version and the verified component-model and WASI Preview 2 APIs in an "As built" section. wasmtime is upgraded only for security releases or with an ADR update (S10).

## Context

Users want to extend Aftersight: a daily digest, meeting action items, time per project. Native plugins (shared libraries, scripts) run with the daemon's full authority: the master key in memory, the decrypted database, the network. A plugin system for a product that holds a person's whole screen history must assume plugins are hostile.

WebAssembly components give a sandbox with no ambient authority: a component can call only the functions the host links into it. The component model and WIT describe that interface in a language-neutral way, and wasmtime is a mature, actively fuzzed runtime with fuel metering, epoch interruption and resource limits.

## Decision

1. Lenses are WebAssembly **components** run by **wasmtime** with Cranelift, the pooling allocator, epoch interruption (tick every 10 ms) and fuel metering.
2. The interface is the WIT package `aftersight:lens@0.1.0` in `lenses/wit/`:
   - `query`: search, frame text, transcript, entities, episodes;
   - `storage`: get, put (with `sources: list<source-ref>`), delete, list; quota-limited;
   - `suggest`: emit a suggestion draft;
   - `egress`: request to a granted host (text bodies only);
   - `log`: length-capped, redacted, debug builds only;
   - `clock`: `now-coarse()` with 1 s resolution;
   - export `handle(event)` for `meeting-ended`, `episode-ended`, `schedule-tick`, `manual`.
   Reserved `act-*` capability names exist in the manifest enum only and are always refused.
3. **No ambient authority.** No WASI filesystem, sockets, environment, args, process spawning or high-resolution clocks are linked; `wasi:random` is allowed. A component importing anything unlinked fails instantiation.
4. **Limits always on:** a `Store` per invocation with a `ResourceLimiter` (memory 64 MB default, tables, instances); wall timeout 5 s default, 30 s maximum; output caps (suggestion body 4 KB, storage value 64 KB, 10 MB storage quota per lens); one invocation per lens at a time; `max_runs_per_hour`.
5. Lens execution runs on a dedicated pool under governor permits (`WorkClass::Lens`); capture always wins.
6. Compiled components are cached on disk **encrypted** with the lens key (ASM1), keyed by wasm SHA-256, wasmtime version and CPU features; a cache entry whose source hash differs is never loaded.
7. Every run writes `lens_runs` (fuel, peak memory, duration, outcome). Five consecutive failures quarantine the lens.
8. `aftersight-lens` keeps `#![forbid(unsafe_code)]`; wasmtime's own `unsafe` is reviewed as a dependency (S12).

## Consequences

- A lens cannot touch anything the host does not hand it. Isolation then rests on wasmtime's correctness, which is a dependency we must keep patched (T49).
- Lenses must be written for the component model (Rust via the SDK first; other languages that target WASI Preview 2 components may work).
- Data a lens receives can still leave through capabilities it was granted (egress, suggestion text); the sandbox limits authority, not what the user granted (T49).
- Cold start and per-invocation overhead are budgeted in PERF_BUDGET.md (cold < 150 ms, warm < 10 ms).

## Alternatives

- **Native dynamic libraries.** Rejected: full daemon authority, no limits.
- **Scripts in an embedded interpreter (Lua, JavaScript).** Rejected: weaker isolation history, larger host attack surface, and resource limits are harder to enforce.
- **Separate OS processes with an OS sandbox.** Rejected for Phase 2: three different sandbox technologies (App Sandbox, AppContainer, seccomp/landlock), each with gaps. May be added later as defence in depth around wasmtime.
- **Core WebAssembly modules without the component model.** Rejected: hand-rolled ABIs for strings and lists are error-prone and every host function becomes custom pointer handling.

## As built (P2-15)

**Pinned:** `wasmtime = "=52.0.1"` (released for Rust 1.98+, current on crates.io when P2-15 was built), default features off, with `component-model`, `cranelift`, `pooling-allocator`, `runtime` and `std` only. There is no `wasmtime-wasi`, `wasmtime-cache`, async, profiling, coredump, debugger or `wat` support in the shipped build. `WASMTIME_VERSION` in `crates/aftersight-lens/src/engine.rs` must match; a test checks it.

**APIs verified against the 52.0.1 sources (the docs.rs pages are generated from them):**

| Need | wasmtime 52 API |
| --- | --- |
| Engine | `Config::strategy(Strategy::Cranelift)`, `cranelift_opt_level(OptLevel::Speed)`, `wasm_component_model(true)`, `consume_fuel(true)`, `epoch_interruption(true)`, `max_wasm_stack(512 KiB)`, `allocation_strategy(InstanceAllocationStrategy::Pooling(PoolingAllocationConfig))` |
| Pool | `PoolingAllocationConfig::{total_component_instances, total_core_instances, total_memories, total_tables, max_core_instances_per_component, max_memories_per_component, max_tables_per_component, max_memory_size, table_elements}`: 4 lens instances, each up to 32 core instances, 4 memories, 16 tables, 512 MiB per memory, 100,000 table elements |
| Bindings | `wasmtime::component::bindgen!({ path: "../../lenses/wit", world: "lens", imports: { default: trappable } })`; host traits per interface; `Lens::add_to_linker::<HostState, HasSelf<HostState>>`; `LensPre::new(linker.instantiate_pre(&component)?)`; `instantiate` then `call_handle` |
| Imports | `Linker::instantiate_pre` fails for any imported item the linker lacks or with a mismatched type; the linker resolves `0.2.x` names semver-compatibly (`wasmtime_environ::component::names::alternate_lookup_key`) |
| Limits | `Store::limiter(|s| &mut s.limiter)` with `ResourceLimiter::{memory_growing, table_growing, instances, tables, memories}`; `Store::set_fuel`/`get_fuel`; `Store::set_epoch_deadline(1)` with `Store::epoch_deadline_callback` returning `UpdateDeadline::Continue(1)`; `Engine::increment_epoch` |
| Traps | `wasmtime::Error::downcast_ref::<Trap>()`: `OutOfFuel`, `Interrupt`, `StackOverflow`, `UnreachableCodeReached`, `MemoryOutOfBounds` |
| Cache | `Component::serialize`; `unsafe Component::deserialize` (checks the wasmtime version, engine configuration and CPU features); `Engine::precompile_compatibility_hash` |

**WASI Preview 2.** The host links exactly one WASI interface, `wasi:random/random@0.2.6` (`get-random-bytes`, capped at 64 KiB per call, and `get-random-u64`, over the OS RNG through `getrandom`), implemented in the crate from an inline WIT rather than through `wasmtime-wasi`. Any `0.2.x` import of it links. Everything else in WASI P2 (`wasi:filesystem`, `wasi:sockets`, `wasi:cli/*` including environment, arguments, stdio and exit, `wasi:clocks/*`, `wasi:http`, `wasi:random/insecure*`) is absent. A component built for the `wasm32-wasip2` target with the standard library imports several of these and is refused; the SDK (P2-18) targets `wasm32-unknown-unknown` plus `wit-bindgen` so a lens imports only this world.

**Import check, two layers.** `wasmtime` resolves imports by the items a component uses, so an import of an *empty* instance named `wasi:filesystem/types` would instantiate (it can call nothing, but the rule is no unknown imports). `LensEngine::load` therefore first requires every import name to be on `ALLOWED_IMPORTS` (the seven `aftersight:lens/*@0.1.0` interfaces and `wasi:random/random@0.2.N`), then runs `instantiate_pre`. Both run before a lens ever executes.

**WIT.** `lenses/wit/` holds `types`, `query`, `storage`, `suggest`, `egress`, `log`, `clock` and the world `lens`, exactly as decision 2. Choices the design left open: `source-ref` is a variant `frame(s64) | transcript(s64) | entity(s64) | episode(s64)`; every fallible import returns `result<_, error>` with one shared `error` enum (`not-granted`, `invalid-input`, `too-large`, `quota-exceeded`, `rate-limited`, `unavailable`, `deadline`), never a trap; `storage.list` is spelled `%list` because `list` is a WIT keyword; `now-coarse` returns Unix seconds rounded down.

**Limits as built** (`crates/aftersight-lens/src/limits.rs`): memory 64 MiB default, 16–512 MiB from settings, counted across all of a lens's memories; a growth past it traps at once (outcome `memory`) rather than returning −1. Fuel `lenses.default_fuel` (1e9). Wall time 5 s default, clamped to 50 ms–30 s, checked every epoch tick (10 ms) in wasm and at the start of every host call. 10,000 host calls per run. Suggestion title 200 B, body 4 KiB, at least one and at most 64 sources, each received by the lens, and at most 16 accepted per run (`SUGGESTIONS_PER_RUN_MAX`, added by TP2-15; later emits get `rate-limited`); storage key 1–256 B, value 64 KiB, quota 10 MiB of keys plus values; egress path 2 KiB, 32 headers (128 B names, 4 KiB values), body 64 KiB, response body 1 MiB; logs 512 B, scrubbed (`Strict`), debug builds only. The epoch thread sleeps when no lens runs.

**Measured** (release, the Phase 1 Mac, `measure_fuel_rate_and_start_times`, `#[ignore]`): the default 1e9 fuel runs out after **0.29 s** of a tight loop, so fuel stops a runaway well inside the 5 s wall limit, which remains the backstop for host-call-heavy work. Cold start (compile, check imports, instantiate, call) of a minimal component **0.5–1.0 ms**; warm in-store invocation **5 µs p50, 10 µs p95**. Both are far inside the PERF_BUDGET rows (150 ms cold, 10 ms warm); a real SDK lens is larger and P2-18 re-measures it. TP2-15 measured again with a Rust guest and the cache warm on disk, end to end through the governor and the pool: cold p95 0.48 ms (Mac) and 1.15 ms (Fedora aarch64 VM), warm p95 36 µs and 46 µs ([testing/lens-host.md](../testing/lens-host.md)). Windows is not measured yet.

**Cache.** An entry is `ALC1 | wasm SHA-256 | Component::serialize()`, sealed as ASM1 content type `2` (`lens-component`, new in `aftersight-crypto`) under the lens key with the lens id bound into every chunk; its file name is the SHA-256 of the lens id, the wasm SHA-256, `WASMTIME_VERSION`, the architecture and `Engine::precompile_compatibility_hash` (compiler settings and detected CPU features). On load: ASM1 must authenticate, the embedded source hash must equal the wasm being loaded, then wasmtime's own checks run. Any failure deletes the entry and recompiles. Tests cover a flipped byte, another lens's entry, and an authentic entry for different wasm.

**`unsafe`.** Decision 8 assumed `#![forbid(unsafe_code)]`. `Component::deserialize` is an `unsafe fn` (wasmtime trusts the machine code it is given), so the crate is `#![deny(unsafe_code)]` with exactly one `#[allow(unsafe_code)]` function in `cache.rs`, enforced by `scripts/check-headers.sh`. The safety argument: the bytes were produced by `Component::serialize` in this process, and reach `deserialize` only after authenticated decryption under the lens's own key and a source-hash match, so nobody without the lens key can supply them.

**Runs and quarantine.** `LensRuntime::run` refuses without a row when lenses are disabled or the lens is quarantined; refuses with a `refused` row for `rate_limited` (rolling hour), `busy` (one invocation per lens), `governor` (no `WorkClass::Lens` permit within 60 s) and `pool`. A run executes on `MlPool::Lens` (one background-QoS thread) in a fresh `Store`. Outcomes: `ok` (also when `handle` returns its own `err`, recorded as `lens_error` with the text dropped), `trap` (with a code such as `unreachable`, `memory_out_of_bounds`, `stack_overflow`, `host_calls`, `random_len`), `fuel`, `timeout`, `memory`, and `refused`/`revoked` when the governor takes the permit back (capture or higher-priority work waiting), which is not the lens's failure. `aftersight-db` records the row and counts the streak in one transaction (`record_lens_run`): failures since the last `ok`, refusals neutral; the fifth sets `lenses.state = 'quarantined'`. The runtime also keeps the streak in memory, so a lens is quarantined even if the row cannot be written. `DbWriter::register_lens` writes the minimal `lenses` row (package id, version, wasm hash, `enabled`) that runs refer to; P2-16's installer extends it. `WorkClass::Lens` is the lowest priority and runs only when embeddings may (not on low battery, in Low Power Mode, under thermal pressure or shedding, or during a chat).

**Left for later prompts.** P2-16: packages, signatures, manifests (the `Capability` parser is here, `act:*` included), the import-vs-capability check, and the lens key's lifecycle. P2-17: the real `LensServices` (data scopes, scrubbing, persistence of received ids across runs, suggestion rate limits, egress through the outbound pipeline and ledger as `lens:<id>`), and wiring the runtime into the daemon; until then the host functions enforce only the coarse capability check and the size caps. The quarantine audit entry and its reason text come with P2-16's lens state handling.
