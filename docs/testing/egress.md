# Egress broker

This is the run sheet and report for Testing 11. It checks `aftersight-egress`, the only way the daemon reaches the network: Offline mode, allowlists, address checks, proxy policy, the type gate on request bodies, the ledger, and the kill switch. The design and what was built are in [ADR 0046 "As built (P2-11)"](../adr/0046-single-egress-broker.md#as-built-p2-11).

**Status: all seven items pass** on macOS (Apple silicon), 2026-12-26. The daemon and egress tests also pass on Linux (Fedora 45 VM, aarch64). Every test runs in CI; none needs a network or a desktop session.

## How the tests reach "the network"

Each test starts a local HTTPS server with a certificate signed by a CA created for that run (`crates/aftersight-egress/tests/support/server.rs`, and the `aftersight-models-testkit` host). Only a broker built with `EgressBroker::for_test_network` trusts that CA. The allowlisted host names are pinned to the server's loopback address in that test broker; the production address check, which refuses loopback, still runs for every name that is not pinned. A test resolver maps `internal.test` to `10.0.0.5` and `loop.test` to `127.0.0.1`. `for_test_network` and the `testing` helpers exist only with the `test-network` feature, which a release build refuses to compile.

```sh
cargo test -p aftersight-egress                      # items 1-4, 6 and the backstops
cargo test -p aftersight-daemon --lib egress         # item 5 in the real database, the controls, the update shim
cargo test -p aftersight-models-testkit              # item 7: Phase 1 model installs through the broker
cargo test -p aftersight-api --test contract         # the /v1/egress/* and /v1/update/* routes
bash scripts/ci/single-egress.sh                     # item 7
```

## Results

| Item | Test | Result |
|---|---|---|
| 1. Offline mode on: CloudLlm and Lens refused, ledgered `refused_offline`; a user-started ModelDownload still works | `e2e.rs`: `offline_mode_refuses_cloud_and_lens_but_not_a_user_model_download`. A background download is refused too. | **Pass.** Outcomes are `refused_offline` ×3 (cloud LLM, `lens:3`, a background download), then `ok`. The server had 0 connections before the user download. |
| 2. CloudLlm to another host refused; cross-host redirect refused; `10.0.0.5` and `127.0.0.1` refused before connecting | `e2e.rs`: `hosts_redirects_and_private_addresses_are_refused_before_connecting` | **Pass.** `refused_host` ×4 (another host, another port, `http`, an IP literal), `refused_address` ×2 (`internal.test`, `loop.test`), `refused_redirect` ×2 (off the provider host, off the model CDNs), then an allowed CDN hop recorded as `redirect` and `ok`. The server had 0 connections after the host and address refusals, and never saw `evil.example`. |
| 3. `HTTPS_PROXY` set to a mock proxy: it receives nothing. The settings proxy carries the traffic | `tests/env_proxy.rs`: `proxy_environment_variables_are_ignored` (sets `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` in both cases); `e2e.rs`: `an_explicit_proxy_carries_the_traffic_with_its_credentials` | **Pass.** The mock proxy saw 0 tunnels with only the environment set. With `settings.egress.proxy` it saw `CONNECT api.provider.test:443` with Basic credentials. |
| 4. Compile-fail: code outside the crate cannot build an `OutboundBody` from a `String` or a frame's text | `tests/compile_fail.rs` (trybuild, `tests/ui/*.rs`) | **Pass.** `String` (E0308), `&str` with `.into()` (E0277), struct update syntax (E0451), `no_user_content` and `from_pipeline` (E0624). Minting an `ApprovalToken` (E0624) and cloning one (not `Clone`) fail too. |
| 5. 100 requests make 100 rows; the chain verifies; the payload is not in the DB (raw-byte grep after a checkpoint); `payload_sha256` matches what the server got | Daemon `egress.rs`: `a_hundred_requests_make_a_hundred_verified_rows_without_the_payload` (real encrypted `CaptureDb`, `DbLedger`); also `e2e.rs`: `every_request_is_one_record_with_the_hash_of_what_the_server_got` (memory ledger) | **Pass.** 100 `cloud_stt` rows, `verify_egress_chain` gives `None`, and the sorted ledger hashes equal the sorted hashes of the bodies the server read. After `flush_and_checkpoint` and closing the database, no file under the data directory holds any of the 100 payloads, the `PAYLOAD-CANARY` marker or the URL path. No row field holds them either. |
| 6. `panic_stop` during a 50 MB download cancels within 1 s; Offline mode set | `e2e.rs`: `panic_stop_cancels_a_50_mb_download_within_a_second`, `the_kill_switch_survives_a_restart`; daemon `egress.rs`: `the_controls_stop_and_resume_and_are_audited` | **Pass.** The body ends with `Cancelled` in well under 1 s and the ledger records `cancelled`. Status is `{offline: true, stopped: true}`; downloads are refused; the stop marker survives a new broker. An admin `offline: false` clears it. The audit rows are `egress.panic_stop`, `egress.stop_cleared`, `egress.offline_off` and `egress.offline_on`, each with the admin token id. |
| 7. `single-egress.sh` passes; Phase 1 model and updater tests still pass through the broker | `scripts/ci/single-egress.sh`; `aftersight-models-testkit` `tests/https.rs` (13 tests); daemon `the_update_shim_fetches_only_from_the_updater_host`; desktop `update.rs` tests | **Pass.** "single egress path ok (29 crates, 461 source files)". `aftersight-models` has no HTTP client and no exemption. 13/13 install, resume, tamper and redirect tests pass, with the Phase 1 error messages. The update shim fetches only from `github.com` and its release CDN. |

Also covered: approvals bound to the body and purpose and accepted once; per-purpose rate limits and the hourly ceiling; response caps; a ledger failure stops the broker; non-2xx and dropped bodies are recorded; resumed downloads send only `Range`; grants are labelled `grant:<id>`.

## Not covered here

- **A real corporate proxy and real provider hosts.** The proxy is a local CONNECT mock, and the cloud host is `api.provider.test`. P2-13 and P2-14 add the providers; the canary run (P2-30) covers real traffic.
- **The updater against GitHub.** The shim is tested against the local host. A real update needs the release key, which is a maintainer step.
- **The routes and the tray on a running app.** They are covered by the API contract test and the tray model's unit tests, not by clicking the tray.

## Known failures not caused by P2-11

In a full `cargo test --workspace` on macOS:

- `aftersight-models`: `the_bundled_manifest_is_refused_until_the_maintainer_key_is_set` fails until the maintainer re-signs `models/manifest.json`.
- `aftersight-audio-macos` live microphone, `aftersight-capture-macos` OCR timing, `aftersight-capture-linux` focus debounce and `aftersight-db` 50,000-frame search load are timing-sensitive. They sometimes fail under the parallel run, and each passes when run alone.
