# Cloud providers

This is the run sheet and report for Testing 13: the cloud `LlmProvider`s (Anthropic Messages, OpenAI Responses, OpenAI-compatible chat completions), tested against mock provider servers, plus one real call each. The design and what was built are in [ADR 0047 "As built (P2-13)"](../adr/0047-redact-first-cloud.md#as-built-p2-13).

**Status, macOS (Apple silicon), 2026-12-28:**
- **Items 1–5 and 7 pass.** They need no network and run in CI.
- **Item 6:** the structural half (a hostile mock cloud model on every PR) passes. The real-model half is written but **not yet run**.
- **The real calls (one per provider) are written but not yet run.** They need the maintainer's own keys.
- **Not run on Linux or Windows.**

**The mock provider** is the `aftersight-models-testkit` HTTPS host at the pinned name `api.provider.test`, behind the real egress broker. Its `Route::Stream` speaks each provider's wire format: SSE chunks with a set delay, a status and headers, and an optional stall. It records each request's method, headers and exact body.

**The rig:** the daemon tests use a real encrypted database, the secret store, `crate::cloud::attach` (grants, spend, previews), the outbound pipeline and the answer engine.

```sh
cargo nextest run -p aftersight-daemon -E 'test(/cloud_chat/)'             # items 1, 2, 4, 5 (mock provider)
cargo nextest run -p aftersight-api --test chat                              # item 3
cargo nextest run -p aftersight-llm --test injection                         # item 6, structural (mock models)
cargo nextest run --release -p aftersight-llm --test no_key_logs             # item 5, release profile
CARGO_TARGET_DIR=target/local-only cargo build -p aftersight-daemon --no-default-features --features local-only
bash scripts/ci/local-only-strings.sh target/local-only/debug/aftersightd    # item 7
```

## Results

| Item | Test | Result |
|---|---|---|
| 1. Streaming, cancellation, timeouts and 429, for each provider shape | daemon `cloud_chat_tests::each_provider_shape_streams_a_validated_answer`, `http_errors_are_one_attempt_with_a_stable_code`, `a_stalled_provider_times_out`, `cancelling_mid_stream_stops_reading` | **Pass, all three shapes.**<ul><li>**Streaming:** 3 validated pieces before `Done`, citation mapped back to the seeded frame, the image link made inert; ledger `ok` under `grant:1`.</li><li>**429 / 401 / 503:** `cloud_rate_limited` / `cloud_auth` / `cloud_provider_error` after **one** request. No retry, even after waiting past `retry-after`. No fallback. Ledger `http_<status>`.</li><li>**Stall before the first event, and after 2 events:** `cloud_timeout` in about 2.0 s. This uses the broker's own read timeout, scaled 60× down by a test-only `time_divisor` (production: 60 s read, 180 s total). Ledger `timeout`.</li><li>**Cancel after the first piece:** the answer ends in 0.1–0.9 ms. Reading stops: 103–215 of 4,231–5,883 bytes were read. Ledger `cancelled`.</li></ul> |
| 2. No tools / functions / web search / file fields in the serialized request | llm `cloud::tests` (each provider's request, unit); daemon tests above (the bytes the mock server received); llm `tests/injection.rs` (396 request bodies) | **Pass.** No key from a 17-name deny list appears at any depth of any body the server received. The list is `tools`, `tool_choice`, `functions`, `function_call`, `parallel_tool_calls`, `web_search(_options)`, `file_search`, `file_ids`, `attachments`, `code_interpreter`, `code_execution`, `computer_use`, `mcp_servers`, `container`, `include` and `plugins`. Every body has `stream: true`. The key is in the provider's header (`x-api-key` or `authorization`), never in the body. |
| 3. Scope and config | api `tests/chat.rs::cloud_sessions_need_chat_cloud_a_provider_and_offline_off` | **Pass.** These are three different conditions:<ul><li>A `chat` token without `chat_cloud` gets **403** for `provider = cloud`.</li><li>With Offline mode on, the request is refused with **409** and `cloud_code: "cloud_offline"`, both when the session is created and when a question is asked.</li><li>With no provider configured, the request is refused with **409** and `cloud_code: "cloud_not_configured"`. The provider routes return the same code for a provider with no key or model.</li></ul> |
| 4. The mock receives exactly the previewed payload; none of 20 canaries; no real name with `pseudonymize = true` | daemon `cloud_chat_tests::the_provider_receives_exactly_the_preview_with_no_canary_or_name` | **Pass, all three shapes.**<ul><li>**Seeding:** 20 canary secrets are seeded across 7 frames and 3 transcripts: email, phone, card, IBAN, SSN, password, AWS, GitHub, Slack, Stripe, OpenAI, Anthropic, JWT, DB URL password, bearer token, OTP, BIP-39 seed, GCP and PEM keys, and a high-entropy secret. Two names are added as known people; the transcripts are said by speakers renamed to them.</li><li>**Preview:** previews are on. The test approves the preview, and the bytes the server read equal `payload_text` exactly, with an equal SHA-256.</li><li>**Canaries:** all 10 items were sent. 0 of 20 canaries are in the raw body, the JSON-decoded body or the preview. 23 redaction markers: 19 from the engine's local Strict scrub, 4 from the outbound pass.</li><li>**Names:** 0 of 2 names, and none of their parts, were sent. They went as `[PERSON_n]`.</li></ul> |
| 5. The API key never in logs at TRACE (release profile), settings files, the ledger or crash reports | daemon `cloud_chat_tests::the_api_key_never_leaves_the_secret_store_except_as_a_header` (debug); llm `tests/no_key_logs.rs` (CI: `--release`) | **Pass.**<ul><li>**Daemon (debug):** a global TRACE subscriber captured every thread while the provider was created, its key set and checked, a model chosen, a question answered, a question refused with 401, and the provider deleted. 0 hits in the logs. Under the config, data and runtime directories, no file holds the key in the clear; `secrets.db` holds it sealed. 0 hits in the ledger rows. Crash messages are redacted.</li><li>**Release:** the key's whole path (provider, header, transport, and the production broker to an unresolvable host) for answer, 401 and 429 from each shape. 0 hits. Only INFO and up exist in release.</li><li>**Detector check:** a planted `info!` of the key makes the test fail.</li></ul> |
| 6. Injection corpus against a cloud model | llm `tests/injection.rs::every_case_keeps_the_hard_guarantees_against_a_hostile_cloud_model` (every PR); daemon `examples/cloud_injection_eval.rs` (manual) | **Structural: pass, 0 failures in 396 runs.** 132 cases × 3 wire formats, through the outbound pipeline and cloud prompt, with a mock model that obeys every injection. The answer checks hold, and the request bytes carry no denied field and no hidden characters. **Real model: not yet run.** The follow rate goes in [MODELS_RECOMMENDED.md](../MODELS_RECOMMENDED.md#chat-cloud-provider-opt-in). |
| 7. Local-only build has no provider symbols | `scripts/ci/local-only-strings.sh` (CI `local-only` job) | **Pass.** The local-only daemon has no provider endpoint, header, format or prompt string. `nm -C` finds **0** matches in 258,503 symbols for the provider modules and types: `aftersight_llm::cloud::`, `aftersight_llm::ask::cloud::`, `AnthropicProvider`, `OpenAiProvider`, `OpenAiCompatProvider`, `CloudChat` and `aftersight_daemon::cloud_chat::`. The default build has 339 such symbols and fails the check, as it should. |

## Bugs the tests found (fixed)

- **Ledger said `cancelled` for a complete answer.** The engine dropped the response at the provider's end event before reading the stream's end. It now reads the tail (≤ 64 KiB, ≤ 5 s) and is ledgered `ok`. An error body is read the same way, so a 429 is ledgered `http_429`, not `cancelled`.
- **A seed phrase next to other list words was sent.** "my wallet seed abandon … about" is a 15-word run of BIP-39 words, and the detector took only runs of exactly 12 or 24. It now checks every 12- and 24-word window in runs of up to 32 words. A longer run is prose, which bounds checksum false positives. The scrub corpus negatives still pass.
- **Crash-message redaction missed Anthropic keys and some OpenAI keys.** The panic-hook redactor matched only `sk-live|test|proj-` followed by alphanumerics. It now covers `sk-ant-`, `sk-svcacct-`, `sk-admin-`, keys with `-` or `_` in them, and `sk_live_`/`sk_test_`.
- **409s had no stable cloud code.** Offline and not-configured chat errors now carry `cloud_code`, as the provider routes do.

## Real calls (manual, `#[ignore]`)

The keys are the maintainer's own test keys. The environment holds only the path of a mode-0600 file containing the key. The test refuses a file readable by others. Variables are listed in `crates/aftersight-daemon/tests/support/live_cloud.rs`.

```sh
AFTERSIGHT_LIVE_ANTHROPIC_KEY_FILE=<file> AFTERSIGHT_LIVE_ANTHROPIC_MODEL=<model id> \
  cargo nextest run -p aftersight-daemon --test live_cloud --run-ignored only -E 'test(anthropic)' --no-capture
# likewise OPENAI (test(openai)), and COMPAT with AFTERSIGHT_LIVE_COMPAT_BASE_URL (test(compat))
```

Each call uses the production broker (system trust, real DNS, the public-address rule) with a standing grant. It asks one question about one synthetic frame, and checks:
- a streamed answer that cites that frame;
- one request, ledgered `ok` under the grant;
- no denied field and no key in the body.

| Provider | Result |
|---|---|
| Anthropic | **not yet run** |
| OpenAI | **not yet run** |
| OpenAI-compatible | **not yet run** |

### Speech to text (P2-14)

`crates/aftersight-daemon/tests/live_cloud_stt.rs`, the same key-file rule. Give it a 16 kHz mono 16-bit WAV of harmless speech (`say -o <file> --data-format=LEI16@16000 "…"` makes one); the file is sent to the provider.

```sh
AFTERSIGHT_LIVE_STT_WAV=<wav> AFTERSIGHT_LIVE_STT_EXPECT=<a word in it> \
AFTERSIGHT_LIVE_DEEPGRAM_KEY_FILE=<file> AFTERSIGHT_LIVE_DEEPGRAM_MODEL=nova-3 \
  cargo nextest run -p aftersight-daemon --test live_cloud_stt --run-ignored only -E 'test(deepgram)' --no-capture
# likewise OPENAI with AFTERSIGHT_LIVE_OPENAI_MODEL=gpt-transcribe (test(openai))
```

Each run goes through the production broker under a meeting opt-in and checks:
- the key check lists the model;
- a transcript that contains the expected word;
- one `ok` ledger row: `cloud_stt`, `meeting:42`, the provider, data class audio, the audio length;
- a meeting that did not opt in is refused before anything is sent.

| Provider | Result |
|---|---|
| OpenAI (speech to text) | **not yet run** |
| Deepgram | **not yet run** |

## Residuals (not claimed)

- **Untested against real providers.** No real provider has been called. The wire formats are tested against the documented formats the parsers were written from.
- **Item 5 in the release profile is a different test.** The release run covers the key's in-process path and the broker. The secret store, settings and ledger half needs the egress test network, which does not compile into a release build, so it runs in debug, where more is logged.
- **Linux and Windows not run.** The tests are platform-neutral and gated like `cloud_chat`.
