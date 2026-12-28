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

## As built (P2-14)

### Providers

Two at launch, both rows in `cloud_providers` (`stt_openai`, `stt_deepgram`) with their keys in `secrets.db` (`cloud.stt.<ms>.<n>`), set up through the same `/v1/cloud/providers` routes as the chat providers. `settings.cloud.stt_provider` (`none` / `openai` / `deepgram`, default `none`) chooses which one the banner offers. Checked against the providers' own documentation on 2026-12-28:

| | OpenAI | Deepgram |
|---|---|---|
| Request | `POST https://api.openai.com/v1/audio/transcriptions`, `Authorization: Bearer <key>`, `multipart/form-data`: `model`, `response_format=json`, optional `languages[]`, `file` | `POST https://api.deepgram.com/v1/listen?model=…&language=<code or multi>&punctuate=true&smart_format=true&utterances=true&mip_opt_out=true`, `Authorization: Token <key>`, the WAV as the body |
| Model (suggested in `data/cloud-providers.toml`; the user confirms one from the provider's list) | `gpt-transcribe` (`whisper-1` and the `gpt-4o-*-transcribe` models are deprecated, shutting down 2027-02-26) | `nova-3` |
| Size | at most 25 MB a file (we cap a chunk's payload at 24 MiB) | WAV is accepted; the same 24 MiB cap |
| What we send | 16 kHz mono 16-bit PCM WAV | the same |
| Answer | JSON with `text`: no timestamps, so one segment over the speech sent | `results.utterances[]` (`start`, `end`, `transcript`); `results.channels[0].alternatives[0].transcript` as one segment without them |
| Retention and training (the provider's documentation; shown as links in settings, the app makes no claim of its own) | the transcription endpoint: not used for training, no abuse-monitoring or application-state retention, eligible for zero data retention | by default requests join the Model Improvement Program and are kept; every request sets `mip_opt_out=true`, with which no audio or transcript is kept after the response (usage metadata is kept 90 days) |
| Price (`data/prices.toml`, per minute of audio sent) | $0.0045 | $0.0052 (Nova-3 multilingual pay-as-you-go; the pricing page heads it "Promo pricing") |
| Key check | `GET /v1/models`, speech-to-text ids listed | `GET /v1/models`, `stt[].canonical_name` and `architecture` |

The key check is a `GET` with nothing of the user's in it, ledgered `cloud_stt` / approval `system` (`EgressBroker::stt_account_get`). A key is stored only after the provider accepted it.

### The switch

- `POST /v1/meetings/current/cloud-stt {meeting, enabled, warning_acknowledged}` (admin, audited `meeting.cloud_stt`, 503 in the local-only build). The body names the meeting the banner shows; another meeting in progress is refused (`meeting_changed`). `GET /v1/audio` carries the banner's view (`cloud_stt`): the provider, whether it is on, whether it can be turned on and why not, the warning and the consent message, both naming the provider.
- Turning it on is refused (409 with a `cloud_code`) unless the chosen provider has a key and a model (`cloud_not_configured`), Offline mode is off (`cloud_offline`), the monthly budget is above zero (`cloud_budget`), a price is known (`cloud_no_price`), and the meeting's consent notice was acknowledged (`consent_required`): "Recording OK" where everyone must agree; elsewhere the meeting must have been recorded under an acknowledged notice. The first time for each provider `warning_acknowledged` must be true (`cloud_stt_warning`); it is recorded in `cloud_providers.audio_warning_acked_at`.
- While a meeting is sent, the banner's copyable consent message is "I'm using a note-taker that sends this call's audio to <provider> to transcribe it. Let me know if you'd prefer I turn it off." The local message ("…transcribes this call on my device…") would no longer be true.
- The opt-in is held in memory by the daemon and by the egress broker (`set_meeting_stt`), and recorded in `meetings.cloud_stt_provider_id` before any audio goes. Switching it off stops at once; the meeting row keeps the provider its audio went to. A restart forgets it: chunks left pending are transcribed locally. Deleting the provider withdraws every meeting's opt-in to it.

### The path of one chunk

1. The STT worker (a plain thread, never a runtime worker) asks the pipeline's `CloudSttRouter` for a client for the chunk's meeting and start time. A chunk with no meeting (`always`, `mic_only` outside a meeting) never has a client. Neither has a chunk recorded before the opt-in: the router keeps the time the switch was turned on and offers a client only for chunks that start at or after it. So a backlog waiting on a slow machine (including the time before "Recording OK") stays local, and so does audio recorded while the switch was off. The backfill loads the meeting from `audio_chunks.meeting_id`, so a chunk recorded after the opt-in and deferred while the queue was full still goes to the provider the meeting chose.
2. The outbound pipeline (`aftersight_scrub::outbound::build_audio`) takes the decrypted samples and the VAD spans, refuses a chunk with no meeting (`AS-OUTBOUND-011`) or no speech, cuts the audio to the first and last span with 200 ms of padding, silences every sample outside a span and its padding, and encodes PCM WAV in memory (as the body, or one part of a `multipart/form-data` body with a boundary derived from the audio's hash). The bytes are wiped when the payload drops. No file is written.
3. `EgressBroker::send_audio` checks, in order: the kill switch, Offline mode, that the meeting is opted in to *this* provider, and the budget; each refusal is one ledger row. It mints a single-use `meeting:<id>` approval; `check_approval` accepts it only for `cloud_stt`, `POST`, an audio body, data class audio alone, and a registered opt-in. Audio is never previewed or granted, and a preview or grant token never carries audio.
4. The ledger row: purpose `cloud_stt`, data class audio (16), approval `meeting:<id>`, `provider_id`, `audio_ms`, bytes out and in, the payload's SHA-256, never the content, URL path or a header value.
5. The answer is parsed into segments on the chunk's clock and goes through `scrub_spoken` and the overlap dedupe like any local transcript; the row records `engine = cloud:openai` or `cloud:deepgram` and the model id. Cloud segments carry no log-probability (stored as 0), so the low-confidence guard passes them; the stock-phrase and non-speech guards still apply.
6. Any failure (refused, offline, timeout, 4xx, 5xx, unreadable answer) leaves the chunk `transcribe_pending`, and the chunk id is remembered so the local engine transcribes it from the backfill. It is never sent again, to that provider or another. A transcript that fails to store after a cloud answer is not re-sent either.

### Compiled out

The provider clients live in `aftersight-audio`'s `cloud` module behind its `cloud-providers` feature, which only the daemon's `cloud-providers` feature turns on. The local-only build has the routing trait and no client; the route answers 503 and the banner offers nothing. `scripts/ci/local-only-strings.sh` checks the binary for the providers' hosts and paths.

### Not yet run

No real provider was called while building P2-14: everything above was tested against a local HTTPS host speaking each provider's wire format. Testing 14 ([testing/cloud-stt.md](../testing/cloud-stt.md)) runs a scripted meeting end to end over the real store, VAD, meeting controller, switch and broker. The live check (one call per provider with the user's own test key) belongs to its testing prompt; `docs/testing/cloud-providers.md` is the run sheet.
