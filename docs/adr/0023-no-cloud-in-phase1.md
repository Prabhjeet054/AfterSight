# ADR 0023: No cloud models or services in Phase 1

## Status

Accepted (Phase 1). Plan number: "ADR 0013". The `cloud-providers` feature of `aftersight-llm` points here.

Superseded for Phase 2 by [ADR 0047](0047-redact-first-cloud.md) (opt-in, redact-first cloud providers) and [ADR 0055](0055-local-only-build-flavor.md) (the local-only flavor keeps this decision at compile time). Since Phase 2 Prompt 01 the `cloud-providers` feature is the default and holds an empty `cloud` module; the `compile_error!` described below is now `local-only` + `cloud-providers` together.

## Context

Phase 1 adds three things that cloud services do well: transcription, embeddings, and chat. Each would send captured content (screen text, other people's speech, questions about both) to a third party whose retention and training policies Aftersight cannot audit. The product promise is that captured data never leaves the device. Phase 2 may add opt-in cloud providers, but only with redact-first processing and a preview of exactly what leaves the machine. Building the cloud path now, even disabled, would create code that one config change could switch on.

## Decision

1. Every ML inference in Phase 1 runs on the device: VAD, STT ([ADR 0022](0022-stt-engine-choice.md)), diarization, embeddings, and the chat model, which is reached only on loopback ([ADR 0027](0027-local-llm-via-ollama.md)).
2. There is no code path in Phase 1 that sends captured content off the machine. The only network code in the daemon is model download in `aftersight-models` (to manifest URLs only, carrying no captured content) and the API's loopback TCP listener. A test greps the workspace for HTTP client usage outside `aftersight-models` and `aftersight-llm`'s loopback client.
3. `aftersight-llm` has an `LlmProvider` trait with a cloud slot that is compiled out. The cargo feature `cloud-providers` contains only `compile_error!("Cloud providers are not allowed in Phase 1. See ADR 0023.")`, and CI asserts that `cargo build -p aftersight-llm --features cloud-providers` fails.
4. Settings have no field for a cloud endpoint or an API key. `llm.provider` accepts only `"ollama"`, and `llm.ollama_url` must be loopback.
5. The design note for Phase 2: a cloud provider will receive only text that passed the scrubber again at the strictest level, will show the user a preview of the exact payload, will be per-request opt-in, and will never receive audio, images, embeddings, or speaker data.

## Consequences

- Answers and transcripts are limited by what runs on a laptop. Users with 8 GB of RAM get smaller models and slower answers.
- Users who already use a cloud AI client can still point it at Aftersight through MCP. That transfer is the MCP client's, not Aftersight's (T14 in the [threat model](../THREAT_MODEL.md)).
- Adding cloud support in Phase 2 requires a new ADR that supersedes this one, not a settings change.

## Alternatives

- Ship cloud providers behind a default-off setting. Rejected: a dormant path is one config edit, one env var, or one bug away from exfiltration.
- Allow a user-supplied OpenAI-compatible URL. Rejected: indistinguishable from a cloud provider; and loopback-only already covers local servers that speak that API via Ollama.
- Remove the trait slot entirely. Rejected: Phase 2 needs the seam, and a compiled-out slot documents the intended shape.
