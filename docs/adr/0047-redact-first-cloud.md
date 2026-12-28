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
