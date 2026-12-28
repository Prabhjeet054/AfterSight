# ADR 0047: Opt-in cloud LLM providers, redact-first

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0025". Supersedes [ADR 0023](0023-no-cloud-in-phase1.md) for Phase 2 (the Phase 1 decision stands for Phase 1 builds and for the local-only flavor, [ADR 0055](0055-local-only-build-flavor.md)). Implemented by P2-12 (outbound pipeline, preview, grants, budget), P2-13 (providers), P2-26/27 (clients and UI). P2-13 records the verified endpoints, API versions and streaming formats of each provider in an "As built" section.

## Context

Local models on a laptop are slower and weaker than hosted ones. Some users will accept sending part of their history to a provider they already trust, for better answers. ADR 0023 set the bar for doing that: only re-scrubbed text, an exact preview, per-request opt-in, and never audio, images, embeddings or speaker data. A cloud provider is a third party whose retention, training use, breach exposure and legal process Aftersight cannot audit (T47).

## Decision

1. **Off by default, opt-in per provider.** Providers: Anthropic, OpenAI, and an OpenAI-compatible endpoint (HTTPS only; public host unless the user marks it a "private gateway", which the ledger shows). No default model is hard-coded; the user picks from the provider's model list; release-reviewed defaults live in a data file.
2. **Keys** are entered in the desktop UI or `aftersight cloud set-key --stdin` and stored only in `aftersight-secrets`; never in settings, environment variables, argv, logs or the ledger (S5). Key validation is ledgered with no user content.
3. **Payloads come only from the outbound pipeline** (`OutboundPayloadBuilder` in `aftersight-scrub`):
   - inputs are already-scrubbed DB text (frame text, transcripts, entity names, chat history) tagged with source ids and data classes;
   - refused: content from `cloud.local_only_bundle_ids` apps and `local_only_hosts` URLs; audio-derived text unless `cloud.send_audio_transcripts` is on **and** the caller has `read_audio`; images and any binary; vectors of any kind;
   - then the **OutboundScrubber** re-runs every detector at the strictest level plus an outbound set (emails, phone numbers, postal addresses, IBANs, national ids, IPs, internal hostnames, paths containing user names, the user's block list);
   - then **pseudonymization** (default on, [ADR 0048](0048-pseudonymization.md)).
4. **Approval:** a **preview** of the exact bytes to be sent (after scrub and pseudonymization), with data classes, counts, size and estimated cost; the user can remove items, approve or cancel. Or a **standing grant** the user created in the desktop UI, bounded by purpose, provider, data classes, max requests, max bytes and an expiry of at most 30 days; each use decrements and is ledgered; revocable at once. Grants never cover audio transcripts unless they say so.
5. **Routing:** cloud chat needs the `chat_cloud` scope, a configured provider and Offline mode off. Every request goes through the broker ([ADR 0046](0046-single-egress-broker.md)) and the ledger.
6. **No tools.** No function calling, web search, file upload or code execution; a unit test over the serialized request refuses fields that enable them. Same RAG engine, citation validation, inert links and output scrub as Phase 1.
7. **Budget:** estimated cost from a user-editable price table; `cloud.monthly_budget_usd = 0` (the default) refuses every request until the user sets a budget.
8. **Failures** (error, timeout, 429, budget) return stable codes and offer "retry with local model"; never auto-fallback to another cloud provider.
9. Settings link each provider's documented retention and training policy from a data file; we make no claims we cannot verify.

## Consequences

- Better answers for users who opt in, at the cost of a third party holding what was sent (T47). Forget cannot delete it; the forget dialog says so and links the provider's deletion page (P2-29).
- Scrubbing and pseudonymization reduce but do not remove what a provider learns; context can re-identify people (T48).
- The preview adds friction by design. Standing grants trade friction for bounded exposure.
- The local-only flavor removes all of this at compile time (S21).

## Alternatives

- **Cloud by default with an opt-out.** Rejected: contradicts S17 and the product promise.
- **Send embeddings instead of text.** Rejected: embeddings are invertible (T38), and providers need text.
- **Server-side redaction by a proxy we operate.** Rejected: it would put an Aftersight server in the data path.
- **Allow provider tools with confirmation.** Rejected for Phase 2: models must not be able to act (S8); acting agents are Phase 3.

## As built (P2-12)

- **Builder** (`aftersight_scrub::outbound`): `OutboundPayloadBuilder::new(policy, &key, request_nonce)`; `add(ContextSource)` takes frame text (with bundle id and URL), transcript segments, entity names and chat turns. `Image`, `Binary` and `Vector` variants exist only to be refused. Text holding a NUL, mostly control characters, or a `data:` URI is refused as binary or image. Refusals carry stable codes `AS-OUTBOUND-001`..`010` (local-only app, local-only host, audio not allowed, image, binary, vector, empty, too large, not text, unknown item). Bundle ids match without case; hosts match exactly, or `*.domain` matches the domain and its subdomains, read from the URL with user info and port removed. Audio-derived entities and chat turns are refused like transcripts.
- **OutboundScrubber**: every Phase 0/1 detector at `Strict` (the spoken set for transcripts and audio-derived turns), plus the outbound set:
  - postal addresses: street lines, PO Box, German street names, UK postcodes, US state + ZIP;
  - national ids: UK NINO, Canadian SIN (Luhn), Aadhaar, PAN, Spanish DNI (check letter), French NIR, spaced SSN;
  - IBANs in any grouping (mod-97);
  - international phones;
  - IPv4 and IPv6;
  - hosts on `.local`, `.internal`, `.corp`, `.lan`, `.intranet`, `.localdomain`, `.private`, `.home.arpa`;
  - home-directory paths (`/Users/x`, `/home/x`, `C:\Users\x`; not Shared or Public);
  - `cloud.block_list` (new setting, up to 1024 terms of 1 to 200 characters, `AS-CONFIG-070`), case-insensitive on word edges.
  
  Replacement repeats until stable, and a last pass after pseudonymization must find nothing.
- **Payload**: `OutboundPayload` has no public constructor (compile-fail case `payload_literal.rs`). `PayloadFormat` renders the items. Providers bring their own format in P2-13; `JsonFormat` is the neutral one, and no format ever receives source ids. `without(&[ItemId])` re-renders the payload without the given items.
- **Broker**: `EgressBroker::send_payload(CloudRequest)` is the only way a payload becomes a body (`OutboundBody::from_payload` is crate-private; compile-fail case `body_from_payload.rs`). Order of checks:
  1. the kill switch, then Offline mode;
  2. the budget (cloud purposes);
  3. a standing grant when `cloud.approval = "grant"`;
  4. otherwise the preview.
  
  Approval then mints a single-use token bound to the approved bytes' hash, carrying the estimated cost.
- **Preview**: `PreviewRequest { purpose, description, provider, payload_text, payload_sha256, data_classes, items, redaction/pseudonym counts, size, est_cost, expires }`. It waits at most 10 minutes, with at most 16 waiting. It is announced as `LiveEvent::Preview { id, phase }` and read at `GET /v1/previews/{id}`. `POST /v1/previews/{id}/trim` shows the exact bytes without some items. `approve` names the SHA-256 of the bytes shown, and any other hash is refused (409). Approve and cancel are accepted only from the desktop app's own bearer. The kill switch cancels waiting previews. A cancel or expiry is ledgered as `refused_preview`.
- **Grants**: stored in `egress_grants`. `POST /v1/cloud/grants` is accepted only from the desktop app's bearer, at most 30 days, with purpose, provider and data classes; a lens grant names no provider. Any admin can revoke a grant (`DELETE`), because revoking only narrows access. Each use is taken atomically by the DB writer: the grant must be unrevoked, unexpired, cover every data class, and have requests and bytes left. A transcript is covered only when the grant names class 2. When no grant covers a request, it falls back to the preview. Each use is ledgered as `grant:<id>`.
- **Budget**: `cloud_spend` (migration 0012) holds micro-dollars per UTC month. The broker reserves the estimate before sending and refuses with `AS-EGRESS-017` / `refused_budget` when it would pass `monthly_budget_usd`. A budget of 0 refuses every cloud request. The daemon copies the budget and approval mode from settings every second. `GET /v1/cloud/budget` reports spend.
- **Prices**: `aftersight_config::PriceTable` reads `data/prices.toml`, which ships **empty** until P2-13 verifies each price on the provider's page. A user `prices.toml` in the config directory overrides it. An unknown price gives no estimate, which P2-13 must refuse as over budget. Estimate: one token per 3 input bytes plus the output limit, rounded up.
- **Evals**: `evals/outbound` holds 300 payloads and 50 QA cases. Result: 0 secrets leaked, PII at most 0.33% in every category, 50/50 answers correct. Names the pipeline cannot know leak, and the report shows that. See `evals/outbound/report.md`. Fuzz target: `outbound_scrub`.
- **Not in P2-12**: the desktop preview and grant UI (P2-27), provider request formats and calling `send_payload` from chat (P2-13), lens payloads (P2-16).

## As built (P2-13)

Cloud chat providers, behind the `cloud-providers` feature of `aftersight-llm` (default on; the `local-only` flavor compiles them out, ADR 0055).

### Provider facts, checked 2026-12-28

Each row was read from the provider's own documentation on 2026-12-28. Recheck them for every release, the same way as `prices.toml`.

- **Anthropic, Messages API.**
  - `POST https://api.anthropic.com/v1/messages`, headers `x-api-key`, `anthropic-version: 2026-10-21`, `content-type: application/json`.
  - Body: `model`, `max_tokens`, `system`, `messages: [{role: "user", content}]`, `stream: true`. No `temperature`: version `2026-10-21` refuses sampling parameters.
  - Stream: server-sent events with named events `message_start`, `content_block_start`, `content_block_delta` (`text_delta`; thinking deltas are ignored), `content_block_stop`, `message_delta` (`stop_reason`), `message_stop`, `ping`, `error`.
  - Models: `GET /v1/models?limit=1000`, `{"data": [{"id": ...}]}`.
- **OpenAI, Responses API.** OpenAI recommends it over Chat Completions for new text generation.
  - `POST https://api.openai.com/v1/responses`, `Authorization: Bearer`.
  - Body: `model`, `instructions`, `input: [{role: "user", content: [{type: "input_text", text}]}]`, `max_output_tokens`, `stream: true`, `store: false`.
  - Stream: `response.output_text.delta`, `response.completed`, `response.incomplete` (`incomplete_details.reason = "max_output_tokens"`), `response.failed`, `error`.
  - Models: `GET /v1/models`, `{"data": [{"id": ...}]}`.
  - **Not confirmed in the docs**: whether the stream ends with `data: [DONE]`, and the exact error envelope. The parser accepts the stream with or without `[DONE]`, and reads an error's `code` from `response.error`, `error` or the event itself. No message text is kept.
- **OpenAI-compatible (Chat Completions)**, for Azure OpenAI and self-hosted gateways.
  - `POST <base>/chat/completions`, `GET <base>/models`.
  - Stream: `data:` lines with `choices[0].delta.content` and `finish_reason`, ending with `data: [DONE]`.
  - Azure OpenAI's v1 API: base `https://<resource>.openai.azure.com/openai/v1`, header `api-key`, no `api-version` parameter. The provider's `auth_header` is `bearer` or `api_key`.
  - The output limit is sent as `max_completion_tokens`. This is a choice, not a verified fact for every gateway: some older gateways only know `max_tokens`.
- **Retention and training policies** are in `data/cloud-providers.toml`:
  - Anthropic: `platform.claude.com/docs/en/manage-claude/api-and-data-retention` and the privacy-centre article on how long organization data is stored.
  - OpenAI: `developers.openai.com/api/docs/guides/your-data`.
  - An OpenAI-compatible gateway has no URL: its policy is whoever runs it. Settings shows the links and makes no claim of its own.
- **Prices**: `data/prices.toml` now holds 22 prices, each checked on the provider's pricing page on 2026-12-28. OpenAI-compatible gateways have none. A user adds one to their own `prices.toml`, and until then an unpriced model is refused (`cloud_no_price`) before anything is sent.

### Design

- **Its own trait.** `aftersight_llm::cloud::CloudLlm` is a sibling of `LlmProvider`, not an implementation of it.
  - Its input is the approved `OutboundPayload`, through the provider's `PayloadFormat` (`anthropic-messages`, `openai-responses`, `openai-chat-completions`).
  - It has no access to the DB, the read pool or captured text. A source-scan test fails if a provider file names `aftersight_db`, `DbReader`, `HistorySource`, `ContextHit`, `rusqlite`, an HTTP client or `tracing::`.
  - It sends only through `CloudTransport`, which the broker implements: `send_payload` for answers, and `cloud_account_get` for the key check and the model list.
- **No tools.** A unit test serializes each provider's request and fails on any field that enables tools, function calling, web search, file upload, code execution, `tool_choice`, `parallel_tool_calls`, `include` or `attachments`, at any depth. It also pins the exact top-level fields. OpenAI requests carry `store: false`.
- **Same engine as Phase 1.** `AnswerEngine::cloud` runs the same retrieval, the same answer validation (citations checked against what was sent, links and images made inert, scrubbing on output) and the same versioned system prompt, plus `prompts/ask_cloud_addendum_v1.txt`. The prompt version is `ask-v1+cloud-v1`.
- **Ids.**
  - Block ids are local to the request (`F1`, `T1`, `C1`), so no history id leaves the device. The engine maps cited ids back to frame and transcript ids.
  - Text is cut into pieces that never split a bracket. Each piece has its pseudonyms restored and its citations mapped before validation.
  - The output limit is `CLOUD_MAX_OUTPUT_TOKENS = 4096`.
- **What leaves.**
  - Each item is the item's header (time, app, meeting, speaker) and its normalized, scrubbed text, wrapped in an escaped `untrusted_*` block.
  - A frame whose URL cannot be read stays local, because the host rule cannot be checked.
  - A transcript leaves only when `cloud.send_audio_transcripts` and the caller's `read_audio` both allow it.
  - With nothing left to send, the answer is "not found" and nothing is sent.
  - Speaker names the user gave are known names for pseudonymization.
- **Errors are stable codes and never fall back.**
  - The codes are `cloud_offline`, `cloud_budget`, `cloud_not_approved`, `cloud_rate_limited` (HTTP 429), `cloud_timeout`, `cloud_auth` (401 and 403), `cloud_rejected` (400, 404, 413, 422), `cloud_provider_error` (5xx), `cloud_protocol`, `cloud_refused`, `cloud_no_price`, `cloud_not_configured` and `cloud_nothing_to_send`.
  - Each failure is one attempt. There is no retry and no other provider. The chat error event carries `retry_local: true` when the local model is available, and the client may then ask again with `local: true`.
- **Keys.**
  - Keys are entered through `PUT /v1/cloud/providers/{id}/key` (admin; the desktop UI, or `aftersight cloud set-key`, which reads the terminal with echo off or one line of stdin with `--stdin`, never argv or the environment).
  - A key is 8 to 512 printable ASCII characters, held in `CloudKey` (zeroized, `Debug` prints `CloudKey(..)`). Header values built from it are marked sensitive.
  - The daemon stores a key in `secrets.db` under the provider row's `secret_ref` only after the provider's model list accepted it.
- **The key check and the model list.**
  - Both are `GET`s with an empty body and no data class, sent as `ApprovalToken::system`.
  - The broker allows a system approval only for `cloud_llm`, `GET`, an empty body and no data class.
  - They are ledgered as `cloud_llm` with approval `system` and are not charged against the budget. Offline mode and the kill switch refuse them.
- **Model choice.**
  - The chosen model must be in the provider's own list.
  - No model is hard-coded: `data/cloud-providers.toml` holds a reviewed suggestion per kind, and none for gateways.
  - `GET …/models` reports which listed models have a price.
- **Endpoints.**
  - Anthropic and OpenAI use fixed bases.
  - An OpenAI-compatible base must be `https`, name a host rather than an IP address, and carry no credentials, query or fragment.
  - A private host resolves only when the user marked the provider `private_gateway`.
  - Every request to such a gateway is ledgered with `private_gateway = 1`. The flag is in the ledger chain and shown in `/v1/egress/ledger`.
  - Endpoints are registered with the broker at start and when a provider is added. Deleting a provider removes its key, its endpoint and (cascade) its grants.
- **Chat routing.**
  - `chat_sessions.provider` (migration 0013) is `local` or `cloud:<id>`.
  - A cloud session is created, and each question in it answered, only with the `chat_cloud` scope (403), `cloud.llm_provider` naming the provider's kind (409), and Offline mode off (409).
  - The `done` event's `answered_by.summary` is "Answered by <provider>/<model>. Sent: N items, M redactions, K pseudonyms. View in ledger."
- **Local-only build.**
  - The provider routes exist and answer 503 ("not part of this build").
  - `scripts/ci/local-only-strings.sh` (CI job `local-only`) fails if the local-only daemon binary contains a provider host, the Anthropic version header, a payload format name or the cloud addendum.

### Not in P2-13

- **Desktop screens.** The settings screen for providers, keys and retention links, the chat provider picker, the "Answered by" line and the "Retry with local model" button are P2-27. The API they need exists.
- **Live provider calls.** Nothing in P2-13 or TP2-13 sent a request to a real provider; every test uses a local HTTPS host or a fake transport. The `#[ignore]` live tests (`aftersight-daemon/tests/live_cloud.rs`) and the cloud injection run are written; before a release, run them with real keys.

### TP2-13 changes

The run sheet is [testing/cloud-providers.md](../testing/cloud-providers.md).
- **Stream ends are read.** After the provider's end event the engine reads the rest of the stream (≤ 64 KiB, ≤ 5 s) before dropping it, so a complete answer is ledgered `ok`, not `cancelled`. An error body is read the same way.
- **Seed phrases with list words beside them are found.** A run of up to 32 BIP-39 words is searched for any 12- or 24-word window with a valid checksum.
- **The crash-message redactor covers cloud key shapes:** `sk-ant-`, `sk-svcacct-`, `sk-admin-`, `sk-proj-` with `-`/`_`, `sk_live_`/`sk_test_`.
- **Chat 409s carry `cloud_code`:** `cloud_offline` and `cloud_not_configured`.
