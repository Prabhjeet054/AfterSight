# Lens host

This is the run sheet and report for Testing 15, the lens host (P2-15). The design and what was built are in [ADR 0050 "As built (P2-15)"](../adr/0050-lens-runtime-wasmtime-wit.md#as-built-p2-15).

**Status, 2026-12-30:**
- **macOS (Apple silicon): items 1–8 pass.** All 40 lens tests pass; the measurement is `#[ignore]` and was run by hand in a release build.
- **Linux (Fedora 45, aarch64 VM): items 1–7 pass**, run with `cargo test --test-threads=1` because the VM has no nextest. That is the 40 lens tests, the 4 DB lens tests, and the release measurement.
- **Windows: not run.** The lens and DB crates and their tests type-check for `x86_64-pc-windows-msvc`.

**Fixture components.** Every test runs a real component that wasmtime type-checks against the WIT. Nothing mocks the runtime.

- **WAT:** components written in the text format by a builder in `crates/aftersight-lens/src/tests.rs`:
  - a "libc" core module that owns the memory and `realloc`;
  - each import under test lowered with `canon lower`;
  - `handle` lifted with the world's signature.
- **Rust guest:** `crates/aftersight-lens/fixtures/hello_lens.rs`, a `no_std` lens that uses the canonical ABI by hand (no `wit-bindgen`).
  - The tests compile it once per test binary with `rustc --target wasm32-unknown-unknown`.
  - They then make it a component against `lenses/wit` with `wit-component` 0.264, already in the tree through wasmtime's bindgen.
  - `rust-toolchain.toml` and the CI Rust jobs install the `wasm32-unknown-unknown` target. Without it, the test fails and says so; it does not skip.
  - The guest's `manual(command)` picks what it does: `hello`, `alloc`, `spin`, `emit-many`, `clock` or `trap`.

**Fakes.** Only the data source (`LensServices`: frame 5's text, recorded emits and puts) is a stand-in. Item 6 runs against the real encrypted database (`CaptureDb`, SQLCipher) through `DbRunRecorder`. The other items use an in-memory recorder that counts streaks the way the database does.

```sh
cargo nextest run -p aftersight-lens                                   # items 1–6, 8 and everything from P2-15
cargo nextest run -p aftersight-db lens                                # lens_runs, quarantine, register_lens
cargo test --release -p aftersight-lens --lib measure -- --ignored --nocapture   # item 7
bash scripts/check-headers.sh                                          # item 8
```

## Results

| Item | Test | Result |
| --- | --- | --- |
| 1. A hello lens handles `manual(command)` and emits a suggestion draft | `the_rust_hello_lens_reads_a_frame_and_emits_a_suggestion`: the Rust guest reads frame 5 and emits `{title "hello", body = frame 5's text, sources [frame(5)]}`. Without `suggest` the emit gets a typed refusal, so the lens returns `err` (recorded `ok`/`lens_error`) and nothing is emitted. `the_wat_hello_lens_handles_manual_hello_and_emits_a_suggestion` is the same with a hand-written WAT component, which checks the command bytes itself. | PASS |
| 2a. An infinite loop is stopped within the timeout | `rust_guest_limits_loop_memory_and_emits`: `spin` with the default fuel ends as `fuel` in about 0.27 s. With fuel set to last minutes and a 250 ms wall limit, it ends as `timeout`, well under 2 s. The WAT tests `a_runaway_loop_stops_on_fuel` and `…_at_the_wall_clock_limit` do the same. | PASS |
| 2b. A 200 MB allocation is trapped by the limiter | The Rust guest's `alloc` (`memory.grow` of 3,200 pages) and the WAT `memory.grow 3200` both end as `memory`/`memory_limit`. The recorded peak never passes 64 MiB. | PASS |
| 2c. 10,000 suggestion emits are capped | `ten_thousand_suggestion_emits_are_capped_per_run`: a WAT lens calls `emit` 10,000 times. The host accepts 16 (`SUGGESTIONS_PER_RUN_MAX`, new in TP2-15) and answers `rate-limited` to the other 9,984; any other answer traps. The next run gets its own 16. The Rust guest's `emit-many` stops at the first refusal, after 16. 10,000 is also exactly the per-run host-call budget, and a 20,000-call loop traps `host_calls`. | PASS |
| 2d. The storage quota is enforced | `storage_needs_its_capability_and_enforces_value_and_quota_caps` (P2-15): a value over 64 KiB is `too-large`; a put that would take usage past 10 MiB is `quota-exceeded`. | PASS |
| 3. A component importing `wasi:filesystem` or `wasi:sockets` is refused | `a_component_that_imports_anything_unlinked_never_runs` imports each of the following and must fail to load with `UnknownImport`:<br>• `wasi:filesystem/types`, `/preopens`;<br>• `wasi:sockets/tcp`, `/tcp-create-socket`, `/udp`, `/ip-name-lookup`;<br>• `wasi:cli/*`, `wasi:clocks/*`, `wasi:http`, `wasi:random/insecure`;<br>• other versions of our interfaces, and known interfaces with a wrong signature or an extra function.<br>The filesystem and sockets imports are tested both as empty instances and with real functions. | PASS |
| 4. `now-coarse` has 1 s resolution | `now_coarse_never_leaks_sub_second_time`: at 0, 1, 499, 500 and 999 ms into one second the lens reads that second; at the next second it reads +1. Importing `wasi:clocks/monotonic-clock` or `wall-clock` is refused. Changing the host to round instead of truncate fails this test; the older P2-15 clock test passed with that change. | PASS |
| 5a. One tampered byte of a cached artifact is rejected and recompiled | `any_flipped_byte_of_a_cached_component_is_rejected_and_recompiled`: the Rust guest's entry is flipped at the header, the first chunk, the middle of the compiled code and the last tag byte. Each time the outcome is `Rejected`, the recompiled component runs `hello`, and the next load is a `Hit`. `a_tampered_foreign_or_mismatched_entry_is_never_loaded` (P2-15) adds another lens's entry and an authentic entry for other wasm. | PASS |
| 5b. Cache files contain no plaintext wasm | `cache_files_hold_no_plaintext_wasm_or_compiled_code`. Markers: `\0asm`, `aftersight:lens`, `get-frame-text`, `cabi_realloc`, `emit-many`, `wasmtime`. Each is first shown to be in the wasm or in wasmtime's serialized artifact, then must be absent from the cache file. The file starts `ASM1` with content type 2 and is under 2% zero bytes. | PASS |
| 6. 5 consecutive traps quarantine the lens; `lens_runs` rows present | `five_traps_quarantine_the_lens_in_the_database`:<br>• registers a lens in a real `CaptureDb` (new `DbWriter::register_lens`);<br>• runs `clock` once (`ok`), then `trap` five times; the fifth report says `quarantined`;<br>• the database has `lenses.state = 'quarantined'` and six `lens_runs` rows (`ok` then five `trap`/`unreachable`), each with trigger, fuel and peak memory;<br>• a further run is refused without a row. | PASS |
| 7. Cold start and warm invocation against PERF_BUDGET.md | `measure_against_the_perf_budget` (`#[ignore]`, release); see below. | PASS |
| 8. `#![forbid(unsafe_code)]` holds | `scripts/check-headers.sh` passes (30 files). The crate is `#![deny(unsafe_code)]`, not `forbid`: by the maintainer's decision for P2-15 ([ADR 0050 "As built"](../adr/0050-lens-runtime-wasmtime-wit.md#as-built-p2-15)), one function in `src/cache.rs` may `#[allow(unsafe_code)]` for `Component::deserialize` of an authenticated entry. The script fails if any other file allows it or if `cache.rs` allows it more than once. `grep unsafe` finds exactly that one block. | PASS (as `deny` + one audited exception) |

### Item 7: measurements

Release build, the 3,186-byte Rust guest, its `clock` command (two host calls). Cold start means invocation to `handle` running with the cache warm on disk: open the cache, decrypt and deserialize, check the imports, then a governed run. Warm means `LensRuntime::run` timed end to end: the rate limit, the governor permit, the hop to the lens pool thread, a fresh `Store`, and recording the run.

| Machine | Cold start p50 / p95 (budget 150 ms) | Warm end to end p50 / p95 (budget 10 ms) | In the store p50 / p95 | Fuel 1e9, tight loop |
| --- | --- | --- | --- | --- |
| Phase 1 Mac (load average ~10 during the run) | 0.30 / 0.48 ms | 23 / 36 µs | 9 / 12 µs | 0.27 s |
| Fedora 45 aarch64 VM, 4 vCPU | 0.98 / 1.15 ms | 38 / 46 µs | 7 / 11 µs | 0.27 s |

The first compile of the guest (no cache) took 14 ms on the Mac and 5 ms in the VM. A real SDK lens is larger; P2-18 measures again with one. The Windows and Linux reference laptops in PERF_BUDGET.md were not measured.

## Changes made by TP2-15

- **`SUGGESTIONS_PER_RUN_MAX` = 16** (`limits.rs`). Item 2c found that nothing but the 10,000-call budget limited emits in one run. The host now answers `rate-limited` after 16 accepted emits. P2-17's services add the per-hour and per-day limits.
- **`DbWriter::register_lens`** (`aftersight-db`) writes the minimal `lenses` row (package id, version, wasm hash, `enabled`). Item 6 needs a real row, and P2-16's installer will extend it.
- **The `wasm32-unknown-unknown` target** is in `rust-toolchain.toml` and the CI Rust jobs. `wit-component` and `wit-parser` (=0.264.0) are new dev-dependencies of `aftersight-lens`. No new crate entered `Cargo.lock`, and `cargo vet` is unchanged.
