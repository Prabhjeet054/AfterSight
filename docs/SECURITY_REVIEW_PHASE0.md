# Phase 0 security review

Release under review: **0.1.0**. Review date: 2026-12-11. Machine: Apple
silicon, macOS 27.2, Rust per `rust-toolchain.toml`.

This is the repository's release checklist for Phase 0. Each item says what was
checked, how, and the result. **Items marked PENDING block the 0.1.0 release
until they are done and this file is updated.**

## Summary

| # | Item | Result |
| --- | --- | --- |
| 1 | Threat model re-check | Done. One threat updated (T26); no new threat class. |
| 2 | SECURITY_TEST_MATRIX | Every automated test passes. Live macOS checks: **PENDING** (rows T11, T24, T26 live parts). |
| 3 | Unsafe code listed and reviewed | Done. 93 unsafe blocks in 8 files, all with a `SAFETY` comment, now enforced by lint. One block reordered. |
| 4 | Entitlements | Done. None, on both binaries; hardened runtime on. |
| 5 | Dependency tree | Done. deny, audit, vet clean; daemon has no network client. Most crypto/capture/API crates exempted, not audited (residual). |
| 6 | Logs over a 1-day dogfood run | **PENDING**: needs an installed daemon on a tester machine. Tooling ready. |
| 7 | Privacy canary run | **PENDING** (live). Tooling ready; scrubber catches all 25 canary shapes offline. |
| 8 | Signed DMG, notarization, updater tamper/downgrade on a real release | **PENDING**: needs the Apple and updater secrets. Ad-hoc signing and the offline updater battery pass. |

## 1. Threat model re-check

Phase 0 work since the threat model was last revised added three surfaces.
Each was checked against [THREAT_MODEL.md](THREAT_MODEL.md):

| Change | Threat | Finding |
| --- | --- | --- |
| In-app updater (first network request in the product) | T26 | Covered. Mitigation and residual rewritten with the actual controls: user-initiated only, compiled-in minisign key, signed version, HTTPS on `github.com` only, strictly-newer comparator, `Info.plist` version check before install, webview has no `updater:` permission. New residual recorded: the updater does not check the downloaded bundle's Developer ID team (Phase 1). [PRIVACY.md](PRIVACY.md) now names the request. |
| Release pipeline with signing and updater secrets | T26 | Covered. Secrets only in the `release` environment, temporary keychain, `set -x` refused, draft releases, SHA-pinned actions. Rotation and compromise procedures in [SECURITY.md](SECURITY.md). |
| Pipeline counters in `/v1/health` and `status --json` | T14, T15 | No new information class. Counts by skip/drop reason were already exposed as `metrics.gate_skips`; the new `pipeline` object is the same kind of number, summed since start, with no timestamps, app names, or text. Read scope is required, and `/v1/mcp/*` does not serve it. |

No threat was found to be stale. T12's JPEG residual and T16/T29's same-user
and root residuals are unchanged and still stated in user-facing docs
([TESTERS.md](TESTERS.md) "Known limitations").

## 2. SECURITY_TEST_MATRIX

Full suites, run on 2026-12-11 after all Phase 0 changes:

| Suite | Command | Result |
| --- | --- | --- |
| Rust workspace, with the test keystore | `cargo test --workspace --all-targets --no-fail-fast --features aftersight-daemon/test-keystore` | 328 passed, 0 failed, 10 ignored (live, below) |
| CLI end to end | `cargo test -p aftersight-daemon -p aftersight-cli --features aftersight-daemon/test-keystore --test cli_e2e` | 19 passed |
| Desktop Rust (`src-tauri`) | `cargo test` | 30 unit + 7 IPC passed |
| Frontend | `bun run lint && bun run typecheck && bun run test && bun run build` | clean; 50 Vitest tests passed |
| Frontend e2e (Chromium, mock build) | `bun run e2e` | 32 passed (XSS, axe in both themes, flows, 10k-frame fps); 22 screenshot runs skipped by design |
| TypeScript client | `npm test` in `packages/client-ts` | passed |
| Release scripts | `just scripts-test` | 10 passed |
| Clippy, warnings denied, incl. `undocumented_unsafe_blocks` | `just lint`, src-tauri clippy | clean |

Every row T01–T30 whose named test is automated passes. The ignored tests are
the ones that need a real screen, real apps, and TCC grants, and were **not
run** for this review:

| Row | Live test not run | What it proves |
| --- | --- | --- |
| T11 | `ax_live::live_c_safari_private_persists_nothing`, `live_d_chrome_incognito_persists_nothing`, `live_e_safari_password_drops_the_frame` | private windows and password fields persist nothing on a real Mac |
| T11, T20 | `ax_live::live_a_textedit_text_matches`, `live_b_walk_median`, `live_f_hung_app_times_out_and_the_pipeline_continues`, `trigger_mac::tests::live_app_switch_and_safari_tabs` | real accessibility text, walk timing, hung-app deadline, real triggers |
| T11 | `sck::tests::screen_capture_kit_backend`, `mac::tests::request_screen_recording_is_manual` | ScreenCaptureKit grab; permission prompt is never automatic |
| T24 | `crypto::tests::keychain_item_is_created_loaded_and_not_synchronizable` | the master key is `ThisDeviceOnly` and not synchronizable |
| T26 | signed DMG `codesign`/`spctl`/`stapler`; updater tamper and downgrade over local HTTPS | the shipped artifact, not just the code |

**PENDING:** run on a machine with Screen Recording and Accessibility granted
to the test runner:

```sh
cargo test -p aftersight-capture-macos -- --ignored --test-threads=1
cargo test -p aftersight-crypto -- --ignored
```

and record the result here.

## 3. Unsafe code

`#![forbid(unsafe_code)]`: `aftersight-api`, `-capture`, `-cli`, `-config`,
`-core`, `-daemon` (lib and main), `-db`, `-fs`, `-scrub`, `-secrets`; and
`-capture-macos` when not building for macOS.

Unsafe code exists only where Rust calls Apple frameworks, and in three
test-only allocators. Every block has a `SAFETY` comment, and as of this review
`#![deny(clippy::undocumented_unsafe_blocks)]` is set in all three crates that
contain unsafe code, so a new undocumented block fails CI. `aftersight-crypto`
now also has `#![deny(unsafe_code)]` with `#[allow]` only on `keychain` and
`tests`, matching `src-tauri`, which allows it only in `service.rs`.

| File | Blocks | Other | What it does | Review |
| --- | --- | --- | --- | --- |
| `capture-macos/src/sck.rs` | 20 | — | ScreenCaptureKit: shareable content, filter, configuration, one screenshot | Objects are `Retained` from objc2; the configuration is created locally and not shared before its setters run; each grab has a deadline (2 s by default from `ScreenOptions::new`). OK. |
| `capture-macos/src/text_mac.rs` | 12 | 1 extern | Accessibility tree walk: attribute copies, array iteration | +1 copies taken over once with `CFRetained::from_raw`; borrowed array elements retained before the array drops. **Changed:** the child loop made a `&AXUIElement` before checking the type id; it now borrows as `CFType`, checks, then casts. Messaging timeout 0.25 s bounds every call. |
| `capture-macos/src/trigger_mac.rs` | 39 | 3 extern, 1 `unsafe impl NSObjectProtocol`, 1 `extern "C-unwind" fn` | Workspace notifications, AX observers, window list, lock state, front process | `on_focus` dereferences the `Arc<Bridge>` refcon: the source is removed from the run loop on the same thread before the arc drops (`AxWatch::drop`), and the callback only sets an atomic and wakes. Window-list values are type-checked before cast; window names are never read. `notify_*` token is cancelled once. OK. |
| `capture-macos/src/ocr_mac.rs` | 9 | 1 extern | Vision text recognition on a `CGImage` over owned pixels, on a side thread (at most two in flight, with a deadline); `deny_outbound_network` (`sandbox_init` with a default-deny profile that omits `network-outbound`) | The pixels outlive the `CGImage` and the request; the sandbox error string is copied before `sandbox_free_error`. `deny_outbound_network` is used by the OCR test to prove Vision works with outbound network denied; the daemon does not call it. OK. |
| `capture-macos/src/mac.rs` | 1 | — | `CGPreflightScreenCaptureAccess` | No arguments; never calls the request variant. OK. |
| `crypto/src/keychain.rs` | 6 | 1 extern | `SecItem*` add/copy/update/delete on the master key | Query dictionaries built from owned CF objects; the returned item is type-checked as `CFData` before reading, copied out, and the copy is zeroized after parsing; `ThisDeviceOnly`, not synchronizable. OK. |
| `crypto/src/tests.rs` | 1 | — | test: key bytes are zeroed on drop | Unique `Box::into_raw` allocation, `drop_in_place` then one `dealloc`. Test only. OK. |
| `src-tauri/src/service.rs` | 5 | — | `SMAppService` register/unregister/status for the daemon | Plain method calls on a retained object; errors mapped to codes. OK. |
| `capture/tests/grab_diff_alloc.rs`, `capture/benches/grab_diff.rs` | 3 + 3 | `unsafe impl GlobalAlloc` | counting allocator for the zero-allocation diff test and bench | Forwards to `System`; test and bench only, not linked into any shipped binary. OK. |
| `capture-macos/tests/sck_live.rs` | 4 | 1 extern | live test helpers | Test only. OK. |

## 4. Entitlements

Reviewed on the ad-hoc signed release build (`scripts/release/macos-sign.sh --adhoc`):

```
$ codesign -d --entitlements - --xml Aftersight.app
<plist version="1.0"><dict></dict></plist>
Identifier=com.aftersight.app     flags=0x10002(adhoc,runtime)
$ codesign -d --entitlements - --xml Aftersight.app/Contents/MacOS/aftersightd
<plist version="1.0"><dict></dict></plist>
Identifier=com.aftersight.daemon  flags=0x10002(adhoc,runtime)
```

No entitlements; hardened runtime on both. `otool -L` on both binaries lists
only `/System/Library` and `/usr/lib`. Why none is needed:
[ADR 0020](adr/0020-release-signing-and-updates.md). The Developer ID build
uses the same script and the same entitlements file; the script fails if any
Mach-O ends up with a non-empty set or without the runtime flag.

## 5. Dependency tree

- `cargo deny check`, both workspaces: clean (duplicate-version warnings only in the desktop tree).
- `cargo audit`, both lockfiles: no vulnerabilities. Allowed warnings:
  RUSTSEC-2026-0441 `pin-utils` unmaintained (via axum), RUSTSEC-2026-0543
  `chrono` unmaintained (via tauri).
- `cargo vet --locked`: `Vetting Succeeded (106 fully audited, 1 partially audited, 239 exempted)`.
  Scope and backlog in [SUPPLY_CHAIN.md](SUPPLY_CHAIN.md). **Residual:** the
  core crypto crates are exemptions, not audits.
- **The daemon cannot reach the network.** Its normal dependency tree
  (233 crates) has no TLS library (`rustls`, `native-tls`), no DNS resolver,
  no TCP connector, and no HTTP client crate. hyper's `client` feature is on
  because `aftersight-api` contains the Unix-socket client the CLI and the app
  use (`client.rs`, HTTP/1 over `UnixStream`); the daemon never calls it.
  `tokio-tungstenite` is the server side of the local live-events WebSocket.
  No crate source calls `TcpStream::connect`, `UdpSocket`, or `lookup_host`.
  OpenSSL is present only as SQLCipher's cipher backend (`openssl-sys`,
  vendored).
- The desktop app's only network path is `tauri-plugin-updater` (reqwest with
  rustls), reachable only through `check_for_update` / `install_update`.

## 6. Logs over a 1-day dogfood run — PENDING

Not done: no daemon is installed on the review machine, so there are no
dogfood logs. Procedure:

1. Install the release candidate, finish onboarding, and use the Mac normally
   for one working day with capture on: include a password manager, a private
   browser window, a terminal with a fake token, and an app switch storm.
2. Run `just log-review --out log-review.md` (`scripts/security/log_review.py`).
   It flags any log line the scrubber would change, any content-named field
   (`text`, `window_title`, `url`, `snippet`, `query`, ...) with a value, any
   string over 200 characters, and any API token prefix, printing locations
   only.
3. It must print "Nothing flagged". Paste the summary here with the date and
   the number of lines reviewed. Anything flagged is a release blocker under
   T15.

## 7. Privacy canary run — done, one finding

Run live on 2026-12-11 against a release `aftersightd` with capture on, an
isolated data root, and the real scrubber, with
`scripts/security/canary.sh --ocr-images` (three runs; reports kept outside the
repository). Every run's control word was captured and searchable on all three
surfaces, so the runs were conclusive.

| Where searched | Result (25 canaries, every run) |
| --- | --- |
| Search API (`aftersight search` per canary) | 0 hits |
| Decrypted export: text, titles, URLs | 0 matches (whole value or any 10-character run) |
| Raw `capture.db`, `-wal`, `-shm`, `secrets.db`, media, run folder | 0 matches |
| Logs | 0 matches |
| Redaction markers | present for every kind (the IBAN was redacted under another label in the first run) |

**Image residuals (documented T12, Phase 1):** with OCR of the stored JPEGs,
22 of 25 kinds were readable in 1–8 screenshots each: the text was scrubbed,
the pixels were not. This is the accepted Phase 0 limit.

**Finding F1 — private key kept in a screenshot (open).** The PEM key, which
T12 said never keeps a screenshot, was readable in 2–3 screenshots per run.
All were TextEdit frames: the screenshot is the whole display, the Terminal
window behind TextEdit showed the key, and the text (from TextEdit's
accessibility tree) did not contain it, so the drop-the-image rule never fired.
Every Terminal frame with the key correctly dropped its image. The threat
model, PRIVACY.md, TESTERS.md, and CHANGELOG now state this limit. Options: OCR
the JPEG for key and seed markers before sealing (CPU cost per frame), capture
only the focused window, or accept it for 0.1.0 as documented.
**Maintainer decision needed before release.**

A first run reported no image residuals at all because the scanner's OCR
helper failed to compile and was read as "no text". That is fixed: an OCR
failure now makes the run INCONCLUSIVE.

## 8. Release artifacts

**Updater tamper and downgrade, local HTTPS — done.**
`scripts/release/updater-local-test.sh` runs the app's real
`check_for_update` and everything `install_update` does before `install`
(`update::verify_pending`) against a local HTTPS server. It uses throwaway keys
and the release `Aftersight.app` packaged as 0.1.0 and 0.1.1. 10/10 cases
matched on 2026-12-11:

| Case | Result |
| --- | --- |
| Good 0.1.1 update (control) | verified, would install |
| Tampered bytes, same manifest and signature | refused: signature |
| Downgrade to 0.0.9 | not offered |
| Same version 0.1.0 | not offered |
| Pre-release 0.2.0-rc.1 offered to stable | not offered |
| Old 0.1.0 build signed as 0.1.1 | refused: package is not the announced version |
| Manifest says 0.1.2, signature says 0.1.1 | refused: signature |
| Signed by another key | refused: signature |
| Package over plain http | refused at check: not on the release server |
| Package from 127.0.0.1 instead of the allowed host | refused at check |

Limits: the harness accepts its self-signed certificate (TLS is not under
test; the shipped config does not set that flag), and it stops before
`install`, which re-verifies the signature. The installed-app version of this
test is in RELEASING.md.

**Signing — PENDING (needs Apple credentials).** This machine has no
Developer ID Application identity and no notary credentials. On the ad-hoc
signed release build: `codesign --verify --deep --strict` passes;
`spctl -a -t install` and `-t execute` reject it, and `stapler validate` finds
no ticket, as expected for an unnotarized build; `codesign -d --entitlements -`
prints an empty dictionary for the app and for `aftersightd`. Run the same
commands on the CI-built DMG (RELEASING.md, "Verifying a draft").

## Sign-off

| Role | Name | Date |
| --- | --- | --- |
| Reviewer (automated items 1–5) | prepared with Claude Code | 2026-12-11 |
| Maintainer (items 2 live, 6, 7, 8) | | |
