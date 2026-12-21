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
