# ADR 0049: Cloud speech-to-text, opt-in per meeting only

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0027". Implemented by P2-14. P2-14 records the chosen providers (at most two at launch), their verified APIs, accepted audio formats and documented retention terms in an "As built" section.

## Context

Local STT ([ADR 0022](0022-stt-engine-choice.md), [ADR 0032](0032-stt-engines-and-guards.md)) is too slow on some machines and weak in some languages. Cloud STT fixes both, but audio is the one data class that **cannot be redacted before it is sent**: a spoken card number, password or diagnosis is inside the waveform. It also carries other people's voices, who consented, if at all, to being recorded ([ADR 0021](0021-audio-off-by-default-and-consent.md)), not to a third-party processor.

## Decision

1. Local STT stays the default and the fallback.
2. Cloud STT is opt-in **per meeting**, from the meeting banner ("Transcribe this meeting in the cloud with <provider>"). There is no global switch, and it is never available in `always` or `mic_only` modes outside a detected meeting.
3. It requires the meeting consent notice to have been acknowledged, and the copyable consent message names the provider (S13). In all-party jurisdictions the opt-in is unavailable until the user confirms "Recording OK".
4. A one-time warning states that spoken secrets will reach the provider.
5. Only VAD speech chunks of that meeting are sent: no silence, nothing before or after the meeting. Chunks are decrypted and re-encoded in memory only; no plaintext audio file is written.
6. Requests go through the broker as purpose `CloudStt` with data class `Audio`, one ledger row per chunk (bytes, duration, provider), no content.
7. Returned transcripts go through the Phase 1 scrub-before-persist path; the row records `engine = cloud:<provider>`.
8. Provider failure leaves the chunk `transcribe_pending` for the local engine; never retried against another cloud provider.
9. Compiled out of the local-only flavor.

## Consequences

- The provider receives raw voices, including other people's and any spoken secret (T47). The scrubber only protects what we store afterwards.
- Users in strict jurisdictions get more friction; that is intended.
- The per-meeting choice is easy to understand and easy to audit in the ledger.

## Alternatives

- **A global "use cloud STT" setting.** Rejected: would send non-meeting audio and make consent per conversation impossible.
- **Send only the user's own voice.** Rejected for Phase 2: diarization runs after STT, so separation before upload is not reliable.
- **Redact audio by bleeping detected secrets first.** Rejected: detection needs a transcript first, which is what we are outsourcing.
