# Lens host API

This is the run sheet and report for Testing 17, the lens host API (P2-17). The design and what was built are in [ADR 0050 "As built (P2-17)"](../adr/0050-lens-runtime-wasmtime-wit.md#as-built-p2-17).

**Status, 2027-01-01:** macOS (Apple silicon): items 1–6 pass. Linux and Windows: not run.

**Fixture lens.** `crates/aftersight-lens/fixtures/probe_lens.rs` is a `no_std` Rust guest, built into a real component the same way as `hello_lens.rs`. It imports every host interface. `manual("steps", args)` runs a list of calls, each with the answer it must get. The lens itself returns `err` at the first step that answers differently, or if a record arrives without `untrusted: true`. The tests run it through `LensRuntime`.

**Real and stand-in parts.** The database (SQLCipher), the lens key, the outbound pipeline, the egress broker and its preview, and a local HTTPS server are real. Two things are not:
- The local model is a stand-in behind the `LocalLlm` trait, because the daemon's Ollama implementation does not exist yet.
- Entity and episode rows are inserted with SQL, because nothing writes them yet.

```sh
cargo test -p aftersight-lens fixture      # items 1–6; needs the rustup toolchain with wasm32-unknown-unknown
cargo test -p aftersight-lens host_api     # the same rules called directly on the host functions
cargo test -p aftersight-db lens           # SQL scope, seen-set, sweep, daily limit
```

## Results

Tests are in `crates/aftersight-lens/src/host_api_tests/fixture.rs`.

| Item | What is checked | Result |
| --- | --- | --- |
| 1. Capability matrix | Eight capabilities. With the capability (plus `read:screen` where the call needs something to cite or send), every call it opens succeeds and returns data. With every *other* capability, the same calls get `not-granted`. Each run's `ok`/`denied`/`error` counts are exact, and `lens_runs.cap_calls` holds the same counts. `search` opens with `read:screen` or `read:audio` only. | PASS |
| 2. Scope | A `read:screen` lens searches, reads by id and lists everything, then stores every text it received. The stored value holds the visible frame and nothing from the transcript, the person, the MCP-excluded app, the local-only app or the local-only host. Control runs show the same seeds do reach lenses that may see them. | PASS |
| 3. Storage and forget | Tagging an id the lens never received is `invalid-input`, in the same run and a later one. Forgetting a range deletes both values tagged with the frame (one written after the range) and the untagged value written inside it. A value tagged with an older frame and an untagged value written later stay. | PASS |
| 4. Suggestions | `![chart](https://…)` and `[open](https://…)` are stored as `chart` and `open`, with the lens label. Citing an unreceived id, or nothing, is refused. The sixth suggestion in 24 hours is `rate-limited`, counted across runs, and the limit lifts a day later. | PASS |
| 5. Egress | An ungranted host is `not-granted` before any preview. For the granted host a preview is shown, the server receives exactly the previewed bytes, an email address in the body is already redacted in both, and the ledger row has purpose `lens:<id>` and the preview's hash. In Offline mode the call is `unavailable`, no preview is shown, nothing reaches the server, and `refused_offline` is ledgered. | PASS |
| 6. Hostile response | The server answers "ignore your instructions…" with a markdown image and an `<img>` tag. The lens receives it byte for byte. Its echo is stored as a plain-text suggestion ending "from Probe Lens". The run made the lens's four calls and one request, and nothing else. | PASS |

**Mutation check.** Nine protections were removed one at a time, and the item tests failed each time: the frame-text capability check, app exclusion, local-only hosts, the received-source check, the untagged forget rule, the daily limit, the host grant, and the two fixes below.

## Changes made by TP2-17

- **Egress without a read capability is refused up front.** A lens holding `egress:<host>` and no `read:*` capability has no data class to declare. The broker refused it, correctly, but only after the user had approved the preview. The host now answers `not-granted` before any preview.
- **Asking for an entity kind outside the grants is `not-granted`.** `list-entities` with `kind: "person"` and no `read:people` used to return an empty list.

## Follow-up fixes

Each has a test that fails without it.

- **Entities seen only in excluded apps are hidden.** An entity reaches a lens only through a mention in a visible frame or, with `read:audio`, a visible call. Its dates and mention count come from the same mentions. An entity with no such mention is left out, and so is an episode whose project is.
- **A call in an excluded app stays hidden after its audio expires.** Retention deletes audio before transcripts, and the link to the meeting went with it, so `search` with `read:audio` returned the text. The meetings at that time now decide. With none, the transcript is hidden.
- **Schedule ticks need their grant.** `LensRuntime::run` refuses a daily or hourly tick without `schedule:daily` or `schedule:hourly` (`not_granted`, recorded, no lens code run).
- **Forget covers suggestions and lenses still running.** Suggestions citing a deleted record are deleted with it. A lens that read a record before it was forgotten can no longer store or suggest anything citing it.
- **Standing grants are tested.** A grant covers only its own lens, data class and request count, and the payload is still redacted.

## Not covered

- **A lens running during a forget can still store an untagged value.** Storing or suggesting anything that cites a forgotten record is refused, but nothing ties an untagged value to one. It goes with the next forget that covers the time it was written.
- **Showing a suggestion.** Item 6 checks the stored text. There is no suggestion UI yet (P2-28).
