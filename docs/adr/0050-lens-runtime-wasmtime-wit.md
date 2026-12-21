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
