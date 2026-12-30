# Architecture

Aftersight is a single-user macOS daemon, `aftersightd`, with a CLI, an MCP server, and a Tauri app. Phase 0 records the screen; Phase 1 adds audio, transcription, semantic search, and local chat ([Phase 1](#phase-1)). Captured frames, text, and audio are more sensitive than a password manager, and audio includes the voices of people who never agreed to be recorded. This document is the contract for every later prompt. Code that disagrees with it is a bug.

Related documents: [threat model](THREAT_MODEL.md), [privacy](PRIVACY.md), [performance budget](PERF_BUDGET.md), [security policy](SECURITY.md), [audio consent law](LEGAL_AUDIO.md), [license](adr/0001-license.md).

## Pipeline

This is the Phase 0 screen pipeline. Phase 1 keeps it unchanged and adds the audio, ML, and chat paths shown in the [Phase 1 pipeline](#phase-1-pipeline).

```
┌──────────────────────────── aftersightd (daemon) ────────────────────────────┐
│                                                                              │
│  Triggers (NSWorkspace app/window switch, idle tick, manual)                 │
│        │                                                                     │
│        ▼                                                                     │
│  PrivacyGate ── paused? locked? excluded app? private window? DRM? disk OK?  │
│        │ pass                                                                │
│        ▼                                                                     │
│  CaptureBackend (ScreenCaptureKit, timeout) ──► FrameDiff (dHash, skip same) │
│        │ changed                                                             │
│        ▼                                                                     │
│  TextSource: AX tree (pw fields excluded) ──► if empty: OCR worker (Vision)  │
│        │                                                                     │
│        ▼                                                                     │
│  Scrubber (regex + Luhn + entropy + key-block) ──► redaction spans           │
│        │                                                                     │
│        ▼                                                                     │
│  MediaWriter: JPEG ─► XChaCha20-Poly1305 ─► atomic write (0600)              │
│        │                                                                     │
│        ▼                                                                     │
│  DbWriter actor (single writer) ──► SQLCipher: frames, frame_text, FTS5      │
│                                                                              │
│  Supervisor: liveness by progress, watchdog, disk pressure, fail-closed      │
│  Retention: segment keys, crypto-shred, forget-last-N                        │
│                                                                              │
│  API (axum): UDS 0600 (default) + optional 127.0.0.1 TCP                     │
│    auth (scoped bearer) · Host check · limits · audit log · OpenAPI          │
└───────────────┬──────────────────────┬──────────────────────┬────────────────┘
                ▼                      ▼                      ▼
         aftersight CLI         aftersight mcp (stdio)   Tauri desktop app
                                 (untrusted-data framing)  (onboarding, timeline,
                                                           search, pause, forget)
```

Capture is the hot path. The OS callback never blocks on OCR, the database, disk, or the network. Stages connect with bounded channels. When a processing channel is full, the oldest pending processing work is dropped and a metric is incremented. The compare loop does not allocate per frame. See [ADR 0004](adr/0004-single-db-writer.md), [ADR 0005](adr/0005-a11y-first-ocr-fallback.md), and [ADR 0006](adr/0006-scrub-before-persist.md).

Health is the timestamp of the last frame that was persisted, not a live thread. On permission loss, a full disk, a missing key, or a database fault, capture stops and stays stopped until recovery is explicit.

## Key hierarchy

```
Master Key (256-bit, random)  ── stored in macOS Keychain (kSecAttrAccessibleWhenUnlockedThisDeviceOnly)
   │  HKDF-SHA256(info = "aftersight/v1/<class>")
   ├── db_key           → SQLCipher PRAGMA key (raw key form)
   ├── media_root_key   → HKDF(info="media/<segment_id>") → per-segment media key  (crypto-shredding)
   ├── secrets_key      → encrypted credential store
   ├── token_hmac_key   → hashing API tokens
   └── audit_key        → HMAC chain over audit log entries (tamper evidence)
```

The master key is 32 bytes from the OS RNG. It is stored as a generic password, service `com.aftersight.master`, with accessibility `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`, and it is not iCloud-synchronizable. Callers outside `aftersight-crypto` never see raw key bytes; they use a `with_key` closure. Key types have no `Debug` and no `Serialize`.

Prompt 07 stores a wrapped per-segment media key (random key encrypted under `media_root_key`) so a segment can be crypto-shredded by deleting the wrapped key. Derivation info is `aftersight/v1/<class>/<context>`. A non-secret key-check value, `HMAC(master, "aftersight-kcv")`, distinguishes a wrong key from a corrupt file. Startup then fails closed and does not create a fresh database over an existing file.

Encryption is always on. See [ADR 0002](adr/0002-encryption-at-rest.md).

## Data model

Phase 0 SQLite tables, inside the SQLCipher capture database:

| Table | Purpose |
|---|---|
| `schema_meta` | schema version, created_at, app version |
| `capture_sessions` | daemon run id, started/stopped, stop reason |
| `segments` | 1-hour retention buckets; `key_id`, `shredded_at` |
| `apps` | bundle id, display name (deduped) |
| `frames` | id, ts, segment_id, monitor_id, app_id, window_title (scrubbed), url (scrubbed), media_path, phash, text_source (`ax`/`ocr`/`none`), redaction_count |
| `frame_text` | frame_id, text (scrubbed), char_len |
| `frame_text_fts` | FTS5 external-content index over `frame_text.text` + window title + app |
| `api_tokens` | id, name, scope, hmac_hash, created_at, last_used_at, revoked_at |
| `audit_log` | ts, actor_token_id, action, target, result, prev_hmac, hmac |
| `forget_requests` | from_ts, to_ts, requested_at, completed_at |

Indexes: `frames(ts)`, `frames(app_id, ts)`, `frames(segment_id)`.

`frame_text_fts` uses tokenizer `unicode61 remove_diacritics 2` and `prefix='2 3'`. It is updated inside the same write transaction as the frame insert, not by triggers. Prompt 14 adds `segments.wrapped_key` for the wrapped per-segment media key. The credential store is a separate SQLCipher file, `secrets.db`, owned by `aftersight-secrets`, not this schema.

Timestamps are UTC milliseconds (`i64`). Identifiers are opaque newtypes (`FrameId`, `SegmentId`, `SessionId`, `AppId`, `TokenId`).

## Phase 1

Phase 1 ("Hear & Understand") adds audio capture, on-device transcription, meetings, consent controls, local semantic and hybrid search, local LLM chat, image-region redaction, and a verified model supply chain. Every Phase 0 rule still holds. Audio is off by default ([ADR 0021](adr/0021-audio-off-by-default-and-consent.md)), and no Phase 1 code path sends captured content off the device ([ADR 0023](adr/0023-no-cloud-in-phase1.md)).

### Phase 1 pipeline

```
┌─────────────────────────────── aftersightd (daemon) ───────────────────────────────┐
│                                                                                     │
│  SCREEN (Phase 0, unchanged)                AUDIO [P1]                              │
│  Triggers ─► PrivacyGate ─► SCK grab        AudioGate: consent? audio on? paused?   │
│  ─► FrameDiff ─► AX text / Vision OCR       meetings-only & no meeting? excluded?   │
│  (+ OCR boxes [P1])                               │ pass                            │
│        │                                          ▼                                 │
│        │                                    AudioSource: CoreAudio mic │ process    │
│        │                                    taps (system audio)  ──► SPSC ring      │
│        │                                          │ (RT callback: copy only)        │
│        │                                          ▼                                 │
│        │                                    Resample 16 kHz mono ─► VAD (Silero)    │
│        │                                    ─► speech chunks (≤ 30 s, overlap)      │
│        │                                          │                                 │
│        │                                          ├─► Opus ─► ASM1 encrypt ─► disk  │
│        │                                          ▼                                 │
│        │                                    STT worker (whisper.cpp / Parakeet)     │
│        │                                    ─► Diarizer (seg + speaker embeds)      │
│        ▼                                          ▼                                 │
│  Scrubber (text) + RegionRedactor (image) ◄── Scrubber (transcript text)            │
│        │                                          │                                 │
│        ▼                                          ▼                                 │
│  MediaWriter (ASM1)              MeetingStateMachine (app + mic-in-use + title)     │
│        │                                          │                                 │
│        └──────────────► DbWriter actor (single writer) ◄──────┘                     │
│                         SQLCipher: frames, frame_text, ocr_boxes, audio_chunks,     │
│                         transcripts, speakers, meetings, chunks, vec index, chat    │
│                                    ▲                                                │
│  Background (via Governor):        │                                                │
│   EmbedIndexer: chunk ─► embed (ONNX/CoreML) ─► sqlite-vec    (yields to capture)   │
│   Retention/forget: now covers audio, transcripts, embeddings, chat                 │
│                                                                                     │
│  Governor: power/battery/thermal aware; budgets for STT, embeddings, LLM            │
│  Supervisor: screen + per-audio-device liveness, disk, faults (fail closed)         │
│  ModelStore: signed manifest, SHA-256 verified, 0444, re-verified at load           │
│                                                                                     │
│  RAG engine ─► LlmProvider (Ollama @ 127.0.0.1 only, digest-pinned) ─► cited answer │
│                                                                                     │
│  API (axum): UDS 0600 + optional 127.0.0.1 TCP · scopes: read, read_audio, chat,    │
│              control, admin · audit · OpenAPI                                       │
└──────────────┬────────────────────────┬────────────────────────┬────────────────────┘
               ▼                        ▼                        ▼
        aftersight CLI           aftersight mcp (stdio)     Tauri desktop app
        (audio, meetings,        (+ transcripts, meetings,  (meetings, transcripts,
         ask, models)             semantic search; read-     chat w/ citations,
                                  only, untrusted framing)   models, audio consent)
```

Phase 1 rules that every prompt inherits:

- The audio device callback is real-time: no allocation, no blocking locks, no syscalls, no logging. It only copies into a lock-free SPSC ring.
- Heavy ML (STT, diarization, embeddings, LLM) runs in background workers that yield to capture through `aftersight-governor`. Capture always wins.
- No write transaction is held across STT, embedding, or LLM calls.
- Health is progress: last audio chunk persisted per device. A device delivering silent buffers is healthy; a device delivering no buffers is not.
- Every CoreAudio device start/stop and process-tap create/destroy has a timeout.
- Transcripts are scrubbed before persistence, exactly like screen text. Screenshot regions whose text was redacted are painted solid before encryption ([ADR 0028](adr/0028-image-region-redaction.md)).
- Audio files use ASM1 with `KeyClass::AudioSegment`. Vectors and chat live inside SQLCipher, never in side files ([ADR 0024](adr/0024-vector-index-in-sqlcipher.md)). Embeddings are treated like the text they came from.
- Every model is verified against the signed manifest before it is loaded ([ADR 0025](adr/0025-model-supply-chain.md)). Ollama is reached only on loopback and pinned by digest ([ADR 0027](adr/0027-local-llm-via-ollama.md)).
- Transcripts, speaker names, prompts, and LLM outputs are never logged at info level or above, and content debug logging is compiled out of release builds.

### Phase 1 key hierarchy

Additions are marked **[P1]**. Phase 0 classes are unchanged and must derive byte-identical keys (golden test in Prompt P1-03).

```
Master Key (256-bit, random)  ── macOS Keychain (kSecAttrAccessibleWhenUnlockedThisDeviceOnly)
   │  HKDF-SHA256(info = "aftersight/v1/<class>")
   ├── db_key             → SQLCipher PRAGMA key (also protects vectors + chat history)
   ├── media_root_key     → wrapped per-segment screen media keys   (crypto-shredding)
   ├── audio_root_key     → [P1] wrapped per-segment audio keys     (crypto-shredding,
   │                         shorter default retention than screen)
   ├── secrets_key        → encrypted credential store
   ├── token_hmac_key     → hashing API tokens
   ├── audit_key          → HMAC chain over audit log entries
   ├── model_manifest_pk  → [P1] NOT derived: Ed25519 PUBLIC key compiled into the binary
   │                         to verify models/manifest.json signatures
   └── (reserved)         → sync_root_key (Phase 3), lens_key (Phase 2)
```

- `KeyClass::AudioRoot` derives `audio_root_key`. `KeyClass::AudioSegment(SegmentId)` is a random per-segment key wrapped under it and stored in `audio_segments.wrapped_key`, the same pattern as screen media ([ADR 0010](adr/0010-retention-and-forget.md)). Audio segments are 1-hour buckets independent of screen segments, so audio can be kept for fewer days (`keep_audio_days`, default 7) than screens.
- ASM1 version 2 adds a `content_type` byte (0 = JPEG, 1 = Opus; 2 = a compiled lens component and 3 = a stored lens package, each sealed with the lens key and bound to the lens id, P2-15 and P2-16) that is part of the AAD. Header: magic `ASM1` | version `2` | content_type | key id (16) | nonce base (19) | chunk size u32 = 45 bytes (version 1 is 44 bytes, no content type, JPEG only). The AAD is the whole header plus the 8-byte big-endian object id (`FrameId` or `AudioChunkId`). New files are always written as version 2; version 1 files still decrypt. A reader that expects audio refuses a JPEG file before decrypting, and vice versa.
- `KeyClass::SyncRoot` and `KeyClass::Lens` exist and return `CryptoError::Reserved`. (Phase 2, P2-03: `Lens` became `Lens(LensId)` and derives a key; `PolicyRoot` is now the second reserved class.) `derive_key` is therefore fallible (`Result<DerivedKey, CryptoError>`); `CryptoError` converts to `CoreError` of kind `Crypto`.
- Wrapped audio segment keys use their own AAD domain (`aftersight/v1/wrapped-audio-segment/`), so a wrapped screen key never unwraps as an audio key even under the same root bytes.
- The model-manifest key is a public verification key, not a secret, and is not part of the master-key hierarchy. Its private half lives only in CI secrets and offline backup, separate from the updater key.
- Text and speaker embeddings, and chat history, are protected by `db_key` because they live inside SQLCipher.

### Phase 1 data model

Migration `0004_phase1` (schema version 4) adds these tables to the SQLCipher capture database. Phase 0 already uses 0001–0003 (`0001_phase0`, `0002_fts`, `0003_lifecycle`). `chunk_vec` and the rest of the semantic index are migration `0007_semantic` (Prompt P1-16, [ADR 0024](adr/0024-vector-index-in-sqlcipher.md#implementation-prompt-16)). Migration `0006_speakers` (Prompt P1-10, [ADR 0033](adr/0033-local-diarization-and-speakers.md)) adds speaker scopes to `speakers`. Child rows of Phase 0 tables (`ocr_boxes`) cascade on delete so forget and retention keep working; `transcripts.chunk_id` is set to NULL when audio is pruned, because transcripts outlive audio. A Phase 0 v0.1.0 data directory fixture (`crates/aftersight-db/tests/fixtures/phase0-v0.1.0`) is upgraded in place by `tests/upgrade_v0_1_0.rs`.

| Table | Purpose |
|---|---|
| `ocr_boxes` | frame_id, block_idx, x, y, w, h (normalized 0..1), text (scrubbed), redacted (bool) |
| `audio_devices` | id, kind (`mic` / `system`), stable uid hash, display name, last_seen |
| `audio_segments` | 1-hour retention buckets for audio; `wrapped_key`, `shredded_at` |
| `audio_chunks` | id, device_id, segment_id, start_ts, end_ts, media_path, codec, vad_speech_ms, meeting_id (nullable) |
| `transcripts` | id, chunk_id, start_ts, end_ts, text (scrubbed), engine (`whisper` / `parakeet`, or `cloud:openai` / `cloud:deepgram` from migration 0014, P2-14), model_id, avg_logprob, redaction_count |
| `transcript_fts` | FTS5 external-content index over `transcripts.text` |
| `speakers` | id, label (user-given, scrubbed, nullable), is_self, created_at; from `0006_speakers`: meeting_id, source (`mic` / `system`), scope, ordinal ("Speaker N"), remembered |
| `speaker_embeddings` | speaker_id, vector (BLOB, inside SQLCipher), source_chunk_id |
| `diarization_turns` | transcript_id, speaker_id, start_ts, end_ts, confidence |
| `meetings` | id, app_bundle_id, title (scrubbed), started_at, ended_at, consent_ack_id, detection_reason, cloud_stt_provider_id (the speech-to-text provider the user sent this meeting to from its banner, migration 0014, P2-14; kept when switched off, NULL when the provider is deleted) |
| `consent_acks` | id, kind (`audio_enable` / `meeting_notice`), jurisdiction, text_version, acked_at |
| `chunks` | id, source (`frame` / `transcript`), source_id (first member), ts (newest member), text (scrubbed, with app and title for a frame), token_count, embedded_at, model_id; from `0007_semantic`: skip (`refused` / `capped`), next_embedded_at |
| `chunk_members` | chunk_id, source, source_id: every frame or transcript a chunk was made from (`0007_semantic`) |
| `chunk_vec`, `chunk_vec_next` | sqlite-vec `vec0` tables (chunk_id, embedding float[384]): the search model's vectors, and a new model's while it is built (`0007_semantic`) |
| `index_state` | one row: search model, model being built, chunker position, vectors capped (`0007_semantic`) |
| `chat_sessions` | id, created_at, title (scrubbed first question, ≤ 60 chars), model_id, provider (`local` or `cloud:<id>`, migration 0013, P2-13) |
| `chat_messages` | id, session_id, role, content (scrubbed question / validated answer), citations (JSON ids `"F12"`/`"T7"`), sources_forgotten, grounded, used_screen, used_audio, created_at (migration 0009) |
| `models_installed` | model_id, kind, version, sha256, path, licence, verified_at |

Indexes: `audio_chunks(start_ts)`, `audio_chunks(meeting_id)`, `transcripts(start_ts)`, `chunks(source, source_id)`, `chunks(embedded_at)`, `meetings(started_at)`. Migrations stay forward-only, checksummed, and transactional. `transcript_fts` uses the same tokenizer and query sanitizer as `frame_text_fts`. Audio files live at `media/audio/<yyyy>/<mm>/<dd>/<segment_id>/<chunk_id>.asm` (`0600`).

Lifecycle: deleting a frame or transcript deletes every chunk it is a member of, with the chunk's `chunk_vec` and `chunk_vec_next` rows, in the same transaction (`index_sql::drop_chunks_for`, called from the frame and meeting delete paths). `speaker_embeddings` are deleted at meeting end unless `audio.remember_speakers` is on. Vectors and speaker embeddings are never exported or returned by any API. Chat messages store citation ids, not copied content. Retention order is described in Prompt P1-29: audio is crypto-shredded key-first after `keep_audio_days`; transcripts last until `keep_transcripts_days`; chunks and vectors follow their source; chat follows `keep_days`.

### Phase 1 ADR numbers

The Phase 1 plan names its ADRs 0011–0018, but those numbers were already used by Phase 0. The Phase 1 ADRs are numbered 0021–0028. When a Phase 1 prompt says "ADR 00NN", use this table.

| Plan says | File |
| --- | --- |
| ADR 0011 | [0021-audio-off-by-default-and-consent.md](adr/0021-audio-off-by-default-and-consent.md) |
| ADR 0012 | [0022-stt-engine-choice.md](adr/0022-stt-engine-choice.md) |
| ADR 0013 | [0023-no-cloud-in-phase1.md](adr/0023-no-cloud-in-phase1.md) |
| ADR 0014 | [0024-vector-index-in-sqlcipher.md](adr/0024-vector-index-in-sqlcipher.md) |
| ADR 0015 | [0025-model-supply-chain.md](adr/0025-model-supply-chain.md) |
| ADR 0016 | [0026-token-scope-split.md](adr/0026-token-scope-split.md) |
| ADR 0017 | [0027-local-llm-via-ollama.md](adr/0027-local-llm-via-ollama.md) |
| ADR 0018 | [0028-image-region-redaction.md](adr/0028-image-region-redaction.md) |

New ADRs written during Phase 1 take the next free number from 0029: [0029](adr/0029-microphone-capture-via-auhal.md) is the microphone capture choice (P1-06); [0030](adr/0030-system-audio-via-process-taps.md) is system audio through process taps (P1-07); [0034](adr/0034-meeting-detection.md) is meeting detection (P1-11); [0035](adr/0035-consent-flow-and-audio-controls.md) is the consent flow and audio controls (P1-12); [0036](adr/0036-embedding-engine.md) is the embedding engine (P1-15); [0037](adr/0037-ask-your-history-engine.md) is the "ask your history" engine (P1-20); [0038](adr/0038-phase1-daemon-wiring-and-audio-supervision.md) is the Phase 1 start order, audio supervision and health v2 (P1-23).

## Phase 2

Phase 2 ("Everywhere & Extensible") runs the Phase 0/1 product on macOS, Windows and Linux, and adds an egress firewall, opt-in redact-first cloud providers, lenses (WebAssembly plugins), structured memory, per-app adapters, visual search and suggestions. Everything below is the plan; each crate section says which prompt builds it. Phase 2 rules are marked [P2] in the master context (`.cursor/rules/aftersight.mdc`).

### Phase 2 pipeline

```
┌──────────────────────────────── aftersightd (daemon) ─────────────────────────────────┐
│                                                                                        │
│  PLATFORM LAYER [P2]: KeyStore · SecurePerms · IpcTransport · SessionState · Power     │
│     macOS: Keychain, UDS     Windows: CNG/TPM+DPAPI, named pipe   Linux: Secret        │
│                                                                   Service, UDS        │
│                                                                                        │
│  SCREEN: Triggers ─► PrivacyGate ─► Grab ─► Diff ─► Text (AX | UIA | AT-SPI) / OCR     │
│          (SCK | WGC | portal+PipeWire / X11)       (Vision | Windows.Media.Ocr |       │
│                                                     Tesseract)                         │
│  AUDIO:  AudioGate ─► (CoreAudio | WASAPI | PipeWire) ─► ring ─► VAD ─► STT ─► diarize │
│                │                                                                       │
│                ▼                                                                       │
│  Scrubber + RegionRedactor ─► ASM1 media ─► DbWriter (single writer, SQLCipher)        │
│                                               ▲                                        │
│  Background (via Governor):                   │                                        │
│   AppAdapters [P2] ─► frame_context ─────────►│                                        │
│   EntityExtractor [P2] ─► entities, mentions ►│                                        │
│   EpisodeBuilder [P2] ─► episodes ───────────►│                                        │
│   EmbedIndexer (text) · VisionIndexer [P2] (redacted images ─► image_vec)              │
│   SuggestionEngine [P2] (rules + optional local LLM) ─► suggestions (in-app only)      │
│   LensHost [P2]: wasmtime components ─► capability broker ─► host fns                  │
│        (query · storage(lens_key) · suggest · egress via broker)                       │
│                                                                                        │
│  RAG engine ─► LlmProvider: Ollama (loopback) │ Cloud [P2] (Anthropic, OpenAI, compat) │
│                                     │                                                  │
│  OUTBOUND PIPELINE [P2]:            ▼                                                  │
│   payload builder (scrubbed only) ─► OutboundScrubber ─► Pseudonymizer ─► Preview /    │
│   standing grant ─► EGRESS BROKER (allowlist, Offline mode, TLS policy) ─► Ledger      │
│        ▲ also used by: ModelStore downloads, updater, cloud STT, lens egress           │
│                                                                                        │
│  API (axum): UDS 0600 | named pipe (owner SID) + optional 127.0.0.1 TCP               │
│  scopes: read, read_audio, read_memory, chat, chat_cloud, control, admin · audit       │
└──────────────┬──────────────────────────┬──────────────────────────┬───────────────────┘
               ▼                          ▼                          ▼
        aftersight CLI             aftersight mcp (stdio)      Tauri desktop app
        (+ lens, memory,           (+ entities, episodes,      (macOS / Windows / Linux;
         egress, cloud)             visual search; read-only)   memory, lenses, egress
                                                                ledger, cloud preview)
```

Rules the diagram encodes:

- Adapters run inline in the capture pipeline after scrub and before persist (≤ 2 ms per frame); everything else in "Background" yields to capture through the governor.
- The only way captured content becomes an outbound request is payload builder → outbound scrubber → pseudonymizer → preview or grant → broker → ledger. Ollama is loopback and outside the broker.
- Lenses see only what host functions return; their egress goes through the same outbound pipeline.
- As built (P2-12): `aftersight_scrub::outbound::OutboundPayloadBuilder` is the only constructor of an `OutboundPayload`, and `EgressBroker::send_payload` is the only place one becomes a request body (budget, then a standing grant or the preview, then a single-use token bound to the approved bytes). Previews are served at `/v1/previews/*` and announced as `LiveEvent::Preview`. Grants are created at `/v1/cloud/grants` (desktop app only), and the budget is reported at `/v1/cloud/budget`. Pseudonym tokens use a per-request key, so they cannot be linked across requests. See ADR 0047 and ADR 0048 "As built", and `evals/outbound/report.md`.

### Phase 2 key hierarchy

```
Master Key (256-bit, random)
   │  stored by OS keystore [P2]:
   │    macOS   Keychain (kSecAttrAccessibleWhenUnlockedThisDeviceOnly)
   │    Windows non-exportable TPM key (Microsoft Platform Crypto Provider) wraps it;
   │            fallback DPAPI (user scope, CRYPTPROTECT_UI_FORBIDDEN, app entropy)
   │    Linux   Secret Service item (attributes: app=aftersight, v=1);
   │            opt-in passphrase mode: Argon2id(passphrase) wraps it
   │  HKDF-SHA256(info = "aftersight/v1/<class>")
   ├── db_key             → SQLCipher (vectors, chat, [P2] entities, episodes, image_vec)
   ├── media_root_key     → wrapped per-segment screen media keys
   ├── audio_root_key     → wrapped per-segment audio keys
   ├── secrets_key        → credential store ([P2] cloud provider API keys, portal token)
   ├── token_hmac_key     → hashing API tokens
   ├── audit_key          → HMAC chain over audit log ([P2] and egress ledger)
   ├── lens_root_key      → [P2] activated: wrapped per-lens keys (KeyClass::Lens(LensId));
   │                         uninstall = crypto-shred that lens's key
   ├── pseudonym_key      → [P2] HMAC key for stable outbound pseudonyms ([PERSON_7])
   ├── model_manifest_pk  → Ed25519 PUBLIC key compiled in (models)
   ├── lens_publisher_pk  → [P2] Ed25519 PUBLIC key compiled in (first-party lenses);
   │                         user-trusted publisher keys stored in SQLCipher
   └── (reserved)         → sync_root_key (Phase 3), policy_pk (Phase 3)
```

P2-03 activates `KeyClass::LensRoot` and `KeyClass::Lens(LensId)`, adds `KeyClass::Pseudonym`, keeps `SyncRoot` reserved and adds `PolicyRoot` as reserved. Every Phase 0/1 derived key stays byte-identical (golden tests: Phase 0 values from v0.1.0, Phase 1 values `AudioRoot`/`AudioSegment` recorded by running the v0.2.0 code; Phase 2 classes are pinned too). Per-lens storage keys are random keys sealed under the lens root (`wrap_lens_key`, associated data `aftersight/v1/wrapped-lens/<id>`), the MediaSegment pattern, so a lens key never opens as a media or audio key. Keystore choices: [ADR 0042](adr/0042-windows-keystore.md) (Windows), [ADR 0043](adr/0043-linux-keystore-and-passphrase-mode.md) (Linux).

### Phase 2 data model

Migration `0010_phase2` (P2-03; the plan calls it "0004", but Phase 1 already used 0004–0009) creates every table below except `image_vec`, which is migration `0011` (P2-23; the plan's "0005"). It runs in the migrator's single transaction and is checksummed like every migration. A v0.2.0 data directory upgrades in place (`crates/aftersight-db/tests/upgrade_v0_2_0.rs`, fixture `tests/fixtures/phase1-v0.2.0`, written by the v0.2.0 code). All are inside SQLCipher. Derived tables (marked †) are rebuildable from source data and deleted when their sources are forgotten or expire (P2-29).

| Table | Purpose |
|---|---|
| `platform_info` | os, os_version, capture_backend (`sck` / `wgc` / `portal` / `x11`), keystore_kind, recorded_at |
| `frame_context` † | frame_id, adapter_id, kind (`browser` / `editor` / `chat` / `email` / `issue` / `doc` / `terminal` / `meeting`), fields (JSON, scrubbed), confidence |
| `entities` † | id, kind (`person` / `org` / `project` / `repo` / `ticket` / `doc` / `site` / `product`), canonical_name (scrubbed), aliases (JSON), first_seen, last_seen, mention_count, user_confirmed, hidden, source_classes (`screen` / `audio` bitmask) |
| `entity_mentions` † | id, entity_id, source (`frame` / `transcript`), source_id, ts, span_start, span_end, extractor, confidence |
| `entity_fts` † | FTS5 over entity canonical_name + aliases |
| `episodes` † | id, started_at, ended_at, title (template, scrubbed), summary (nullable, local LLM, scrubbed), primary_app_id, project_entity_id, meeting_id, frame_count, boundary_reason |
| `episode_entities` † | episode_id, entity_id, weight |
| `image_vec` † | sqlite-vec virtual table (frame_id INTEGER PRIMARY KEY, embedding float[dim]) |
| `image_index_state` † | frame_id, model_id, embedded_at, skipped_reason |
| `suggestions` † | id, kind, created_at, expires_at, title (scrubbed), body (scrubbed), citations (JSON ids), source (`engine` / `lens:<id>`), state (`new` / `seen` / `dismissed` / `snoozed`), snoozed_until, feedback (`useful` / `not_useful`) |
| `egress_ledger` | id, ts, purpose (`model_download` / `update_check` / `cloud_llm` / `cloud_stt` / `lens:<id>`), host, bytes_out, bytes_in, data_classes (bitmask), redaction_count, pseudonym_count, payload_sha256, approval (`preview` / `grant:<id>` / `system` / `meeting:<id>` for cloud speech to text of an opted-in meeting, migration 0014; NULL when refused before approval), outcome, private_gateway (1 when sent to a provider the user marked as a private gateway, migration 0013; in the chain only when set), provider_id and audio_ms (the cloud provider, and the milliseconds of audio sent, migration 0014; each in the chain only when set), prev_hmac, hmac (chained under the audit key, like `audit_log`). Never the payload. |
| `egress_grants` | id, purpose, provider_id, data_classes, max_requests, max_bytes, used_requests, used_bytes, created_at, expires_at (at most 30 days after created_at, enforced by a CHECK), revoked_at |
| `cloud_spend` | month (`yyyymm`, UTC), micro_usd: estimated cloud spend counted against `cloud.monthly_budget_usd` (migration 0012, P2-12) |
| `cloud_providers` | id, kind (`anthropic` / `openai` / `openai_compat` / `stt_*`), base_url, model, secret_ref, enabled, created_at, private_gateway, auth_header (`bearer` / `api_key`; the last two from migration 0013, P2-13), audio_warning_acked_at (`stt_*` only: when the user acknowledged that spoken secrets reach this provider, migration 0014, P2-14). The key itself is in `aftersight-secrets` under `secret_ref`, stored only after the provider accepted it (ADR 0047, As built P2-13). |
| `lenses` | id (the `LensId` bound into `KeyClass::Lens`), package_id (manifest reverse-DNS id, unique), publisher_key_id (NULL when unsigned), version, manifest (JSON), wasm_sha256, granted_caps (JSON), state (`enabled` / `disabled` / `quarantined`), state_reason (`installing` / `user` / `failures` / `revoked:<code>`, migration 0015), installed_at, wrapped_key (73 bytes, sealed under the lens root; NULL after uninstall) |
| `lens_storage` † | lens_id, key, value (encrypted with the per-lens key), source_refs (JSON), updated_at |
| `lens_runs` | id, lens_id, trigger, started_at, duration_ms, fuel_used, mem_peak, outcome, error_code |
| `trusted_publishers` | key_id, public_key, display_name, added_at, added_by (`builtin` / `user`), revocation_url (HTTPS) and revocation_seq (highest applied revocation-list sequence; migration 0015) |

Indexes (P2-03): `entity_mentions(entity_id)`, `entity_mentions(source, source_id)`, `episodes(started_at)`, `frame_context(frame_id)`, `suggestions(state, created_at)`, `egress_ledger(ts)`, `lens_runs(lens_id, started_at)`.

Settings schema 3 (P2-03) adds the sections `egress`, `cloud`, `lenses`, `memory`, `vision`, `mcp` and `platform`. Env and CLI overrides stay stricter-only: they can turn Offline mode on, never off, and can never enable a cloud provider, unsigned lenses, suggestions or `mcp.share_people`. Token scopes add `read_memory` and `chat_cloud`; no existing token gains a scope.

Settings schema 4 (P2-09) adds `platform.linux.capture_mode` (`window` or `monitor`, X11) and `platform.linux.skip_while_excluded_visible` (default on, Wayland), and its migration adds the Linux default exclusions (password managers, keyring and pinentry prompts, the polkit agent, settings apps). Database migration 0011 adds the model kind `ocr`; the daemon now writes `platform_info` (migration 0010) at start, a new row only when the OS, its version, the backend or the key store changed.

### Phase 2 ADR numbers

The Phase 2 plan names its ADRs 0019–0033, but those numbers were already used by Phases 0 and 1. The Phase 2 ADRs are numbered 0041–0055. When a Phase 2 prompt says "ADR 00NN", use this table. New ADRs written during Phase 2 take the next free number from 0056.

| Plan says | File | Built by |
| --- | --- | --- |
| ADR 0019 | [0041-platform-abstraction-and-conformance.md](adr/0041-platform-abstraction-and-conformance.md) | P2-04, P2-05, P2-08 |
| ADR 0020 | [0042-windows-keystore.md](adr/0042-windows-keystore.md) | P2-05 |
| ADR 0021 | [0043-linux-keystore-and-passphrase-mode.md](adr/0043-linux-keystore-and-passphrase-mode.md) | P2-08 |
| ADR 0022 | [0044-windows-capture-api.md](adr/0044-windows-capture-api.md) | P2-06, P2-07 |
| ADR 0023 | [0045-linux-capture-wayland-x11.md](adr/0045-linux-capture-wayland-x11.md) | P2-09, P2-10 |
| ADR 0024 | [0046-single-egress-broker.md](adr/0046-single-egress-broker.md) | P2-01, P2-11 |
| ADR 0025 | [0047-redact-first-cloud.md](adr/0047-redact-first-cloud.md) | P2-12, P2-13 |
| ADR 0026 | [0048-pseudonymization.md](adr/0048-pseudonymization.md) | P2-12 |
| ADR 0027 | [0049-cloud-stt-per-meeting.md](adr/0049-cloud-stt-per-meeting.md) | P2-14 |
| ADR 0028 | [0050-lens-runtime-wasmtime-wit.md](adr/0050-lens-runtime-wasmtime-wit.md) | P2-15 |
| ADR 0029 | [0051-lens-signing-and-capabilities.md](adr/0051-lens-signing-and-capabilities.md) | P2-16, P2-17 |
| ADR 0030 | [0052-entity-extraction-local-only.md](adr/0052-entity-extraction-local-only.md) | P2-21 |
| ADR 0031 | [0053-visual-search-model.md](adr/0053-visual-search-model.md) | P2-23 |
| ADR 0032 | [0054-suggestions-never-act.md](adr/0054-suggestions-never-act.md) | P2-22 |
| ADR 0033 | [0055-local-only-build-flavor.md](adr/0055-local-only-build-flavor.md) | P2-01, P2-13, P2-30 |

Careful: the Phase 2 plan's "ADR 0023" (Linux capture) is file 0045. File [0023](adr/0023-no-cloud-in-phase1.md) is the Phase 1 "no cloud" decision, superseded for Phase 2 by 0047.

### Platform traits per OS

Which OS API backs each `aftersight-platform` trait and each capture/audio trait. These are the planned APIs; each implementing prompt verifies names and minimum versions against the vendor's current documentation and records them in its ADR's "As built" section. See [PLATFORM_SUPPORT.md](PLATFORM_SUPPORT.md) for OS versions and limits.

| Trait | macOS (moved in P2-04) | Windows (P2-05 – P2-07) | Linux (P2-08 – P2-10) |
| --- | --- | --- | --- |
| `KeyStore` | Keychain, `WhenUnlockedThisDeviceOnly` | Microsoft Platform Crypto Provider (TPM, CNG) wraps the key; DPAPI user scope fallback | Secret Service (D-Bus; Secret portal in Flatpak); opt-in Argon2id passphrase mode |
| `SecurePerms` | POSIX `0700`/`0600`, symlink and owner checks | Protected owner-only DACL (+ SYSTEM); refuses network shares and OneDrive-synced folders | POSIX `0700`/`0600`; refuses NFS/CIFS/FUSE (statfs) and world-writable parents |
| `IpcTransport` | Unix socket `0600`, peer uid via `peer_cred` | Named pipe `\\.\pipe\aftersight-<hash(SID)>`, `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, owner-SID DACL; client checks server image and signer | Unix socket in `$XDG_RUNTIME_DIR/aftersight/`, `SO_PEERCRED` |
| `SessionState` | `NSWorkspace` / distributed notifications (lock, sleep, display sleep) | `WTSRegisterSessionNotification` (lock, unlock, remote connect, console disconnect) | logind `LockedHint`, `Lock`/`Unlock`, `PrepareForSleep`; `org.freedesktop.ScreenSaver` / `org.gnome.ScreenSaver` fallback |
| `PowerSource` | IOKit power sources, Low Power Mode, thermal state | `GetSystemPowerStatus`, suspend/resume notification, battery saver; thermal usually unknown | UPower over D-Bus; `/sys/class/thermal` best effort |
| `ProcessIdentity` | libproc + code signature (team id) | `QueryFullProcessImageNameW` + `WinVerifyTrust` signer | `/proc/<pid>/exe`; no code signer (package ownership instead) |
| `Autostart` | `SMAppService` login item (plist in the app bundle) | HKCU `Run` key (default) or Task Scheduler logon task; never a service | systemd `--user` unit (hardened) + XDG autostart for the tray app |
| `ScreenSource` | ScreenCaptureKit (`SCScreenshotManager`), `SCContentFilter` exclusion | Windows.Graphics.Capture, per-window default; monitor mode skips when an excluded window is visible | xdg-desktop-portal ScreenCast + PipeWire (Wayland); x11rb XComposite + XShm (X11) |
| `TextSource` | Accessibility (AX), secure fields never read | UI Automation, `IsPassword` never read | AT-SPI2, `ROLE_PASSWORD_TEXT` never read |
| `OcrEngine` | Vision `VNRecognizeTextRequest` | `Windows.Media.Ocr` | Tesseract (traineddata in the signed manifest) |
| `TriggerSource` | `NSWorkspace` notifications, AX observers, idle from event source | `SetWinEventHook` (foreground, name change, minimize end), `GetLastInputInfo` | X11 `PropertyNotify`; AT-SPI focus events (Wayland); ScreenSaver idle time / idle-notify |
| `AudioSource` (mic) | CoreAudio AUHAL ([ADR 0029](adr/0029-microphone-capture-via-auhal.md)) | WASAPI shared mode, `IMMNotificationClient` | PipeWire capture stream on the default source |
| `AudioSource` (system) | Core Audio process taps ([ADR 0030](adr/0030-system-audio-via-process-taps.md)) | WASAPI process loopback (include meeting app / exclude own tree); pause while an excluded app plays | PipeWire links to individual app output nodes (never the sink monitor) |
| Meeting signals | Known apps, browser URL, mic-in-use by others | Known exes/AUMIDs, browser URL, other capture sessions on the endpoint | Known binaries/app ids, AT-SPI URL, other input streams on the default source |

No implementation installs a keyboard hook, reads raw input, or opens `/dev/input` ([ADR 0012](adr/0012-no-keystroke-logging.md)).

## Dependency direction

Ranks increase toward the composition root. A workspace crate may depend on a crate of strictly lower rank. An edge to the same rank or a higher rank is forbidden. Phase 2 (Prompt 01) inserted `aftersight-platform` and `aftersight-egress` and moved `aftersight-llm` above the new memory crates; every Phase 1 edge still points down.

| Rank | Crate |
| --- | --- |
| 0 | `aftersight-core` |
| 1 | `aftersight-config` |
| 2 | `aftersight-fs` |
| 3 | `aftersight-platform` (Phase 2) |
| 4 | `aftersight-crypto` |
| 5 | `aftersight-secrets` and `aftersight-scrub` (siblings) |
| 6 | `aftersight-egress` (Phase 2) |
| 7 | `aftersight-models` (Phase 1) |
| 8 | `aftersight-db` |
| 9 | `aftersight-governor` (Phase 1) |
| 10 | `aftersight-capture`, `aftersight-audio`, `aftersight-embed`, and `aftersight-vision` (siblings; audio and embed are Phase 1, vision Phase 2) |
| 11 | `aftersight-capture-macos`, `-capture-windows`, `-capture-linux`, `aftersight-audio-macos`, `-audio-windows`, `-audio-linux` (siblings; the Windows and Linux crates are Phase 2) |
| 12 | `aftersight-adapters` (Phase 2) |
| 13 | `aftersight-memory` (Phase 2) |
| 14 | `aftersight-llm` (Phase 1) |
| 15 | `aftersight-lens` (Phase 2) |
| 16 | `aftersight-api` |
| 17 | `aftersight-daemon` |
| 8 (test only) | `aftersight-models-testkit`: the local HTTPS model host for tests. `scripts/check_deps.py` fails any edge to it that is not a dev-dependency. |

Written with the arrow pointing at the dependency:

```
core <- config <- fs <- platform <- crypto <- secrets/scrub <- egress <- models <- db
  <- governor <- capture/audio/embed/vision <- capture-*/audio-* <- adapters <- memory
  <- llm <- lens <- api <- daemon
```

`aftersight-cli` is not on this stack. It depends only on API client types (the client module of `aftersight-api`) and on `aftersight-core` for ids, clocks, and error codes. It does not depend on the daemon, the database, capture, audio, models, crypto, or the secrets store. The desktop app's `src-tauri` crate follows the same rule.

Extra edges the rank rule would allow and this document still forbids:

- `aftersight-api` does not depend on any OS backend (`aftersight-capture-{macos,windows,linux}`, `aftersight-audio-{macos,windows,linux}`). The daemon is the only composition root that names an OS backend.
- `aftersight-llm` does not depend on `aftersight-audio`, `aftersight-capture`, or any OS backend. It may depend on `aftersight-db` (read-only types) and `aftersight-embed`: the model runtime reads stored, scrubbed text, never live capture.
- `aftersight-memory` never depends on `aftersight-llm` (the rank rule already forbids it). Episode summaries go through a `Summarizer` trait defined in `aftersight-memory` and implemented in `aftersight-llm`; the daemon wires the two.
- `aftersight-adapters` and `aftersight-memory` do not depend on any OS backend: they read stored, scrubbed data and behave identically on every OS.
- `aftersight-lens` does not depend on `aftersight-capture`, `aftersight-audio`, `aftersight-platform`, or any OS backend. Lenses see data only through host functions the daemon wires.
- `aftersight-db` does not depend on `aftersight-secrets`. The capture database and the credential database stay apart.
- `aftersight-api` depends on `aftersight-scrub` only for the second scrub pass on MCP output.
- `aftersight-core` does not depend on `aftersight-scrub`. Core defines a `Redactor` trait; scrub implements it.
- Siblings at one rank do not depend on each other (`secrets`/`scrub`, `capture`/`audio`/`embed`/`vision`, the six OS backends).
- `aftersight-llm` does not depend on `aftersight-models`: Ollama models are pinned by digest, not by the model manifest ([ADR 0027](adr/0027-local-llm-via-ollama.md)).
- `aftersight-models`, `aftersight-audio`, `aftersight-embed`, and `aftersight-llm` do not depend on `aftersight-secrets`. Until cloud providers land (Phase 2 Prompt 13) there are no provider API keys to store.

`scripts/check_deps.py` enforces all of this from `cargo metadata` for the root workspace and `apps/desktop/src-tauri`: an edge to the same or a higher rank, a banned edge, a client depending on anything outside `{aftersight-core, aftersight-api}`, or a workspace crate with no rank fails CI. Its unit tests are `scripts/test_check_deps.py`. A new crate is added to the table here and to `RANKS` in the script in the same change.

Dev-dependencies follow the same direction. `proptest` is a dev-dependency only.

### Phase 2 source checks

Two more CI checks, run on every OS of the matrix (`scripts/ci/`):

- `no-cfg-os.sh`: `aftersight-capture`, `-audio`, `-embed`, `-vision`, `-adapters`, `-memory`, `-llm`, `-lens` and `-api` contain no OS conditional (`target_os`, `target_family`, `cfg(unix)`, `cfg(windows)`) in any `.rs` file or `Cargo.toml`. OS code lives in the `*-macos`, `*-windows` and `*-linux` crates, the per-OS modules of `aftersight-platform`, and the daemon. Four Phase 1 files that predate the rule are listed in the script with their exact hit counts (the CoreML/Metal build features of audio and embed, the CoreML provider choice in `embed/src/onnx.rs`, and an API test helper that lists listening sockets); one more conditional in any of them still fails.
- `single-egress.sh`: no crate but `aftersight-egress` depends on an HTTP client (`reqwest`, `ureq`, `isahc`, hyper or hyper-util with a client feature, and the rest of the Phase 1 list) or uses an outbound socket API (`TcpStream`, `UdpSocket`, `ToSocketAddrs`, `lookup_host`, hyper's client) in `src/`. Exempt by path: the API listener (`aftersight-api/src/listen.rs`) and the API's Unix-socket client; the loopback-only Ollama client (`aftersight-llm/src/http.rs`, which never goes through the broker); the test-only model host. Since Prompt 11 `aftersight-models` has no exemption: model downloads go through the broker. This replaces the Phase 1 grep test in `aftersight-models/tests/network_boundary.rs`.

## Crates

### aftersight-core

Shared types, errors, identifiers, time, and redacting tracing. No capture, storage, or network knowledge.

Public API sketch:

```rust
struct FrameId(/* newtype */); // same pattern for SegmentId, SessionId, AppId, TokenId
trait Clock { fn now_ms(&self) -> i64; }
struct SystemClock;
struct TestClock; // advanced only by tests

struct Sensitive<T>; // Debug and Display print "[REDACTED]"
enum CoreError { Config, Io, Crypto, Db, Permission, Capture, Api, Integrity }
// each variant carries a stable code ("AS-CRYPTO-001") and a user-safe message

trait Redactor: Send + Sync { fn scrub_log_field(&self, value: &str) -> String; }
fn init_tracing(cfg: TracingConfig);
struct Metrics; // atomic counters; fn snapshot(&self) -> MetricsSnapshot
struct HealthReport; // state, reasons, last_frame_persisted_at, metrics, disk, db, permissions
```

Dependencies allowed: none in the workspace.

Dependencies forbidden: every other Aftersight crate.

### aftersight-config

Typed settings, validation, and secure defaults. Unknown keys are errors. There is no setting that disables API authentication or encryption.

Public API sketch:

```rust
struct Settings { schema_version, capture, privacy, retention, api, ui }
impl Settings {
    fn validate(&self) -> Vec<Violation>; // all violations, not the first
    fn load(paths: &AppPaths, env: &Env, cli: &Overrides) -> Result<Settings, CoreError>;
    fn to_toml(&self) -> String;
}
```

Load order is defaults, then the file, then `AFTERSIGHT_*` for non-security keys, then CLI overrides. Environment and CLI overrides can only make privacy settings stricter. Removing a default exclusion is a file or audited API edit, not an env var.

Dependencies allowed: `aftersight-core`.

Dependencies forbidden: `aftersight-fs` and everything above it. Atomic save is `aftersight-fs::atomic_write` called by the daemon with bytes this crate produced.

### aftersight-fs

Secure paths, permissions, and atomic writes.

Public API sketch:

```rust
struct AppPaths { data_dir, config_dir, logs_dir, media_dir, runtime_dir }
fn ensure_private_dir(path: &Path) -> Result<(), CoreError>;       // 0700
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), CoreError>; // 0600, fsync, rename
fn secure_open_read(path: &Path) -> Result<File, CoreError>;       // refuse symlink, wrong uid
fn disk_free_bytes(path: &Path) -> Result<u64, CoreError>;
fn cleanup_stale_tmp(dir: &Path, older_than: Duration) -> Result<(), CoreError>;
```

`data_dir` resolves to `~/Library/Application Support/Aftersight`. `logs_dir` is `~/Library/Logs/Aftersight`. The Unix socket directory is `data_dir/run`, not `/tmp`. A data directory under `~/Documents` or `~/Desktop` is refused. `data_dir` and `media_dir` get the Time Machine exclusion xattr.

Dependencies allowed: `aftersight-core`, `aftersight-config`.

Dependencies forbidden: `aftersight-crypto` and everything above it.

### aftersight-crypto

Key hierarchy, Keychain access, and the ASM1 AEAD file format. This crate may contain `unsafe` only with a `// SAFETY:` comment and a test.

Public API sketch:

```rust
struct MasterKey; // no Debug, no Serialize; zeroized on drop
trait KeyStore {
    fn load_or_create_master(&self) -> Result<MasterKey, CoreError>;
    fn rotate_master(&self) -> Result<(), CoreError>;
    fn destroy_master(&self) -> Result<(), CoreError>;
}
enum KeyClass { Db, MediaRoot, MediaSegment(SegmentId), Secrets, TokenHmac, Audit }
fn derive(master: &MasterKey, class: KeyClass, context: &[u8]) -> Zeroizing<[u8; 32]>;
fn with_key<T>(key: &MasterKey, f: impl FnOnce(&[u8; 32]) -> T) -> T;

fn encrypt_to_file(key, frame_id, plaintext, dest) -> Result<(), CoreError>;
fn decrypt_stream(key, frame_id, src) -> Result<impl Read, CoreError>;
```

`MacKeychainStore` is the production store. `InMemoryStore` exists only behind `test` or the `test-keystore` feature. The release daemon fails to compile if that feature is on.

ASM1 layout: magic `ASM1`, version, segment id, XChaCha nonce base, chunk size, then 64 KiB STREAM chunks. AAD for every chunk is the header plus `frame_id`. Chunk size above 1 MiB is rejected. Parsing never panics.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`.

Dependencies forbidden: `aftersight-secrets`, `aftersight-scrub`, and everything above them.

### aftersight-secrets

Encrypted credential store. Phase 0 holds the desktop app's admin-token reference and, later, provider API keys. Values are `secrecy::SecretString`. Names match `^[a-z0-9_.-]{1,64}$`.

Public API sketch:

```rust
fn put(name: &str, value: SecretString) -> Result<(), CoreError>;
fn get(name: &str) -> Result<Option<SecretString>, CoreError>;
fn delete(name: &str) -> Result<(), CoreError>;
fn list_names() -> Result<Vec<String>, CoreError>;
struct SecretRef; // resolved only at the point of use
```

The file is `secrets.db`, SQLCipher with `KeyClass::Secrets`, and each value is additionally sealed with XChaCha20-Poly1305 and a name-bound AAD. Wipe destroys the wrapping key and deletes the file. Overwriting bytes on APFS is not the wipe mechanism.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto`.

Dependencies forbidden: `aftersight-scrub` and everything above rank 4.

### aftersight-scrub

Secret and PII detectors and redaction. It runs inline, before persistence, and it is deterministic.

Public API sketch:

```rust
fn scrub(text: &str, level: ScrubLevel) -> Scrubbed; // text, spans, counts
fn scrub_url(url: &str) -> String;   // strip userinfo; strip query values except a harmless allowlist
fn scrub_title(title: &str) -> String; // scrub, then truncate to 512 chars
trait Detector { fn detect(&self, text: &str) -> Vec<Span>; }
```

Labels include passwords, API keys, JWTs, private-key blocks, cards (Luhn), IBANs, email, phone, SSN, OTP, high-entropy tokens, well-known vendor key shapes, connection strings, and BIP-39 seed phrases. Replacement text is `[REDACTED:<LABEL>]`. Overlapping spans merge. The function does not panic on Unicode. Output is idempotent.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto`. In practice this crate should need only `aftersight-core`.

Dependencies forbidden: `aftersight-secrets` and everything above rank 4.

### aftersight-db

SQLCipher capture database, migrations, the single writer, FTS5 search, and retention. See [ADR 0004](adr/0004-single-db-writer.md).

Unsafe code: only `src/vec_ext.rs`, which registers the statically linked sqlite-vec on each connection in one FFI call with `// SAFETY:` comments and a test (Phase 1 Prompt 16, [ADR 0024](adr/0024-vector-index-in-sqlcipher.md)). The crate root denies `unsafe_code` and `clippy::undocumented_unsafe_blocks`. Index writes (`index_chunks`, `index_vectors`, `index_refuse`, `index_activate`, `index_reset`) go through the writer like every other write.

Public API sketch:

```rust
struct DbWriter; // one task, bounded mpsc of 1024 WriteCmd values
enum WriteCmd { InsertFrame, UpsertApp, StartSession, EndSession, InsertAudit,
                ForgetRange, ShredSegment, TokenCreate, TokenRevoke, TokenTouch }
struct DbReader; // pool of 4, PRAGMA query_only=ON, cancellable
fn search(q: SearchQuery) -> Result<SearchPage, CoreError>;
fn forget(from_ts: i64, to_ts: i64) -> Result<(), CoreError>;
fn forget_last(minutes: u32) -> Result<(), CoreError>;
```

Open with `PRAGMA key` using the raw `db_key` hex form, then `cipher_memory_security=ON`. A wrong key or a corrupt file returns `WrongKeyOrCorrupt` and does not replace the file. Pragmas: WAL, `synchronous=NORMAL` (`FULL` for schema and meta), `foreign_keys=ON`, `busy_timeout=5000`, `secure_delete=ON`, `temp_store=MEMORY`, `trusted_schema=OFF`.

Migrations are embedded SQL, forward-only, transactional, and checksummed. SQL uses bound parameters only. The writer batches up to 64 inserts or 250 ms. Capture uses `try_send` and treats `Full` as backpressure. `SQLITE_IOERR`, `CORRUPT`, `FULL`, and `NOTADB` move the writer to a terminal `Faulted` state. A lock file in the data directory keeps a second writer from opening the database.

Search never passes raw user text to FTS5 `MATCH`. A forget writes `forget_requests` first so a crash can resume, then deletes rows, FTS entries, and media, and shreds a segment key when the whole segment is covered.

Speakers ([ADR 0033](adr/0033-local-diarization-and-speakers.md)): a transcript is stored with its speakers, their voiceprints, and one `diarization_turns` row per segment, in one transaction. The writer has `rename_speaker` (names scrubbed with `aftersight-scrub`'s `scrub_title`), `merge_speakers`, `reassign_turn`, `delete_speaker`, `end_speaker_scope`, and `forget_speaker_embeddings`. Only `speaker_sql.rs` has SQL naming `speaker_embeddings`, and a test enforces it.

Dependencies allowed: ranks 0 through 4, except `aftersight-secrets` (stricter ban). It uses `aftersight-scrub` (rank 4) for speaker names.

Dependencies forbidden: `aftersight-secrets`, `aftersight-capture`, and everything above capture.

### aftersight-capture

Platform-neutral pipeline and the traits a backend implements. No ScreenCaptureKit, Accessibility, or Vision calls in this crate. See [ADR 0005](adr/0005-a11y-first-ocr-fallback.md) and [ADR 0007](adr/0007-macos-first.md).

Public API sketch:

```rust
trait ScreenSource { fn list_monitors(&self) -> Vec<Monitor>;
                     fn capture(&self, id: MonitorId, deadline: Instant) -> Result<Frame, CoreError>; }
trait TextSource { fn focused_text(&self, deadline: Instant) -> Result<AxSnapshot, CoreError>; }
trait OcrEngine { fn recognize(&self, image: &Image, deadline: Instant) -> Result<Vec<TextBlock>, CoreError>; }
trait TriggerSource { fn triggers(&self) -> impl Stream<Item = Trigger>; }
trait SystemState { fn is_screen_locked(&self) -> bool; fn is_paused(&self) -> bool; fn is_sleeping(&self) -> bool; }

enum CaptureState { Stopped, Starting, Running, Paused, Degraded, Faulted }
// Faulted -> Running requires an explicit resume
```

Stages are tasks: Trigger, Gate, Grab, Diff, Text, Scrub, Encode+Encrypt, DbWriter. OCR uses a pool of two threads. Triggers inside 300 ms coalesce. Each monitor keeps `min_interval_ms` between captures. A stage that misses its deadline drops that frame from processing and counts the drop. Mock trait implementations are part of this crate's test surface.

The gate drops a frame when capture is paused, the screen is locked or sleeping, the app is excluded, the window title matches an exclusion glob, the window is private, a secure field is focused, ScreenCaptureKit reports DRM, or the disk is under pressure. Metadata decisions happen before any pixels are captured.

Frame diff downscales in place to 64×36 grayscale and skips when the dHash Hamming distance is at most 4 and the accessibility text hash is unchanged.

Dependencies allowed: ranks 0 through 5.

Dependencies forbidden: `aftersight-capture-macos`, `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-capture-macos

macOS implementations of the capture traits: ScreenCaptureKit, the Accessibility API, Vision OCR, NSWorkspace, and permission checks. Every OS call that can hang has a timeout. `unsafe` requires a `// SAFETY:` comment and a test.

Public API sketch:

```rust
struct MacScreenSource;      // SCScreenshotManager, hard timeout 2s, rebuild after a wedge
struct MacTextSource;        // AX walk, messaging timeout 0.25s, total deadline 300ms
struct MacOcrEngine;         // VNRecognizeTextRequest, on device, deadline 3s
struct MacTriggerSource;    // NSWorkspace, AXObserver, idle tick; no CGEventTap
struct PermissionMonitor;    // polls every 5s; at most one pipeline restart per 30s
```

Screen Recording is requested only when the user asks during onboarding, never at daemon startup. Accessibility revoked moves the pipeline to `Degraded(NoAx)` and OCR continues. Screen Recording revoked moves it to `Faulted(PermissionRevoked)` until the user re-grants and something calls resume.

Excluded bundle ids are applied on the `SCContentFilter` so those pixels never enter the process. Password fields (`AXSecureTextField`) are never read. A focused secure field sets `contains_secure_field` and the gate drops the whole frame. Private and incognito windows set `is_private_window`.

Dependencies allowed: ranks 0 through 7: `aftersight-governor` (Phase 1) for the input traits its governor readers implement (power, thermal, CPU, thread `QoS`; `libc` for `getrusage` and `pthread_set_qos_class_self_np`).

Dependencies forbidden: `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-api

Authenticated local HTTP API. See [ADR 0003](adr/0003-local-api-transport.md), [ADR 0014](adr/0014-api-token-and-peer.md), [ADR 0015](adr/0015-phase0-routes.md), and [ADR 0016](adr/0016-cli-session-doctor-export.md).

Public API sketch:

```rust
fn serve(cfg: ApiConfig, deps: ApiDeps) -> Result<RunningApi, CoreError>;
// client module, the only surface the CLI may use:
struct SearchQuery { q, from, to, app, limit, cursor }
struct SearchHit { frame_id, ts, app, window_title, snippet, rank }
struct FrameMeta { /* scrubbed fields, no key material */ }
struct TokenSummary { id, name, scope, created_at, last_used_at } // no secret
```

Default transport is a Unix socket at `runtime_dir/aftersight.sock` (Linux: `$XDG_RUNTIME_DIR/aftersight/api.sock`), mode `0600`, parent `0700`. The peer uid must match the daemon. Optional TCP binds `127.0.0.1` only and rejects a Host header other than `127.0.0.1:<port>` or `localhost:<port>`.

Every route requires a scoped bearer token except `GET /v1/ping`, which returns `{"ok":true}` and no captured data. On the Unix socket, `POST /v1/tokens` with no `Authorization` header is the local user: the peer uid was checked at accept. TCP still requires an admin bearer for that route. Scopes are `read`, `control`, and `admin` in Phase 0; Phase 1 adds `read_audio` and `chat`, and existing tokens keep exactly their Phase 0 scope ([ADR 0026](adr/0026-token-scope-split.md)). Tokens are stored as HMAC-SHA256 under `token_hmac_key` and compared in constant time. Control and admin requests, frame image fetches, and MCP calls append to `audit_log` with an HMAC chain under `audit_key`.

`GET /v1/search`, `/v1/timeline`, `/v1/frames/{id}`, and `/v1/apps` return scrubbed captured data labeled `untrusted`. `GET /v1/frames/{id}/image` decrypts one JPEG at a time per token. `GET /v1/events` is a websocket. The bearer is a `Sec-WebSocket-Protocol` value, and the server selects the protocol `aftersight`. A `token` query parameter is rejected. Event payloads are ids, times, and static reasons. `PATCH /v1/settings` refuses a weaker privacy, retention, or capture setting unless `confirm_weaken` is true, and that change is audited by field name. The daemon stores the desktop admin bearer in the secrets store and hands it to a same-uid peer that asks `POST /v1/session` with `client: "desktop"` ([ADR 0018](adr/0018-desktop-app.md)). `aftersight token create` prints a new bearer once and does not write it to a file.

Bodies are at most 64 KB. Request timeout is 10 s, search timeout 5 s, concurrency 32, per-token rate 20 rps with burst 40. Responses send `Cache-Control: no-store` and a CSP of `default-src 'none'`. Error JSON is `{code, message}` and contains no paths, SQL, or captured text. CORS is not permissive. A foreign `Origin` is rejected. Non-JSON content types on bodies are rejected.

Captured content returned to clients is data. The MCP server wraps it again as untrusted.

`GET /v1/permissions`, `POST /v1/permissions/request`, and `POST /v1/capture/test` serve the desktop app's onboarding through an `Onboarding` trait the daemon implements: live permission state, a prompt shown by the daemon (the process macOS grants), and one test frame through the full privacy pipeline. `GET /v1/health` includes the user pause. See [ADR 0018](adr/0018-desktop-app.md).

`GET /v1/storage` reports data-folder usage against the storage cap. `POST /v1/data/delete-all` (admin, exact confirmation phrase, audited before it acts) holds capture, destroys the master key, removes the data and log folders, and exits so launchd starts a fresh daemon with capture off. The daemon fills it through a `DataEraser` trait. The desktop app pages a whole day of the timeline in Rust (`timeline_day`) for its scrubber and filmstrip. See [ADR 0019](adr/0019-phase0-screens-storage-delete-all.md).

`POST /v1/mcp/search`, `/v1/mcp/frame-text`, `/v1/mcp/recent-activity`, and `/v1/mcp/apps` serve `aftersight mcp`, plus `/v1/mcp/transcripts`, `/v1/mcp/meetings`, and `/v1/mcp/meetings/transcript` for a token that also holds `read_audio`. They accept a read-only bearer and nothing else: control and admin get 403. A read token that calls an audio route gets 403 and no transcript, and the call is still audited. Each applies the MCP bounds (limit clamped to 20, default window 24 h, window clamped to 30 days, 8 KiB of frame text, 16,000 characters of one meeting transcript, 240 minutes of activity), drops apps in `mcp.excluded_bundle_ids` and meetings held in those apps, scrubs text again at the current scrub level, and appends an `mcp.<tool>` audit row with an argument hash and a result count. Speaker names the user gave are replaced with `Speaker N` unless `mcp.share_speaker_names` is on. A failed audit write fails the call. See [ADR 0017](adr/0017-mcp-server.md).

The OpenAPI 3.1 document is built from the handlers with utoipa. Request and response bodies are typed structs in `wire.rs`, and handlers serialize those, so the schema and the wire format share one definition. A finishing pass adds what the route table and `ErrorCode` own: `x-aftersight-scope` and the bearer requirement on each operation, its audit action and deadline, and every error response it can return, each pointing at a per-code error schema. `GET /v1/openapi.json` (read scope) serves it. `packages/client-ts/openapi.json` is a committed copy written by `just openapi`, and a test fails when the copy is stale. `tests/contract.rs` calls every operation against a real server, probes bounds on both sides, and validates every response against the document with the `jsonschema` crate. An undocumented status or field fails the test.

Dependencies allowed: ranks 0 through 6. The client types live in this crate.

Dependencies forbidden: `aftersight-capture-macos`, `aftersight-daemon`, `aftersight-cli`.

### aftersight-daemon

The `aftersightd` binary. It constructs the Keychain store, the databases, the macOS backends, the pipeline, the supervisor, and the API. It is the only crate that names `aftersight-capture-macos`.

Public API sketch: process entry, plus `HealthReport` filled for `GET /v1/health`. On a first run (no `settings.toml`) it writes the defaults with capture off; the app turns capture on at the end of onboarding. It never captures the app's own bundle, `com.aftersight.app`. The supervisor watches `last_frame_persisted_at` and `last_trigger_at`. Triggers arriving with nothing persisted for 120 s while `Running` mark `Degraded(Stalled)` and restart the pipeline once, with backoff. Below 5 GB free the daemon degrades (lower JPEG quality, idle captures off). Below 2 GB it enters `Faulted(DiskFull)` and stops. A database fault is `Faulted(DbFault)`. Three crashes within 10 minutes start the next process in `Stopped(CrashLoop)`. `SIGTERM` stops triggers, drains for at most 5 s, flushes the writer, checkpoints the WAL, and ends the session row.

Phase 1 ([ADR 0038](adr/0038-phase1-daemon-wiring-and-audio-supervision.md)) adds the following.

- **Start order.** `startup_plan()`: keys → database → model store verification → governor → screen → audio → meeting detector → indexer → LLM → API. Only keys, database, screen and API are required; any other phase that fails degrades only itself.
- **When audio starts.** Audio needs:
  - `audio.enabled`;
  - an `audio_enable` acknowledgement of the current notice;
  - microphone permission already `Authorized`, read without prompting;
  - verified VAD and STT models;
  - no audio or ML crash loop.
- **Supervision.** `AudioSupervisor` runs beside the screen supervisor, with the same 1 s tick.
  - Per device, a device with no buffers for 10 s is restarted once, with a 30 s → 5 min backoff; it stays `Stalled` until a buffer arrives.
  - Enabled audio that cannot start (no consent, permission or models) is `Degraded` with that reason; the index and LLM sections carry a `reason` too, and the LLM is probed at start and every 60 s (loopback only, no prompt).
  - Transcription lag over 15 min is `Degraded`; indexer lag over 1 h is `lagging`.
  - Below 5 GB free, audio narrows to `meetings_only` and the indexer pauses. Below 2 GB, audio is `Faulted(DiskFull)`.
  - Audio faults clear on `POST /v1/capture/resume`.
- **Shutdown.** Audio stops first: release the devices, flush the partial chunk, then stop STT (remaining chunks stay pending; the next start puts chunks left `queued` back to `pending` for the backfill). Then the screen steps run.
- **Seam.** The orchestration lives in `phase1.rs` behind the `AudioBackend` trait; `boot_mac.rs` supplies the macOS backend (Core Audio, the permission read, the model loader), and `phase1_tests.rs` runs the same code over mocks.
- **Crash loop.** The panic hook records each crash site's class (`audio`, `ml`, `other`). Three audio or ML crashes in a row, within 24 h, start the next process with audio `Disabled(crash_loop_audio)` and screen running. When those crashes also meet the 10-minute screen rule, the audio rule wins once (`supervisor.audio-off`); a further crash stops capture.
- **Health.** `/v1/health` is `version: 2`: it adds `audio`, `llm` (with `reason`), `index.lag_ms`, `index.paused`, `index.lagging`, `index.reason` and `components_healthy`. `aftersight status --json` includes `audio`, `llm` and `components_healthy`.

Dependencies allowed: every workspace crate except `aftersight-cli`.

Dependencies forbidden: `aftersight-cli`.

### aftersight-cli

The `aftersight` binary, including `aftersight mcp`. It talks to the daemon only over the Unix socket, through `LocalClient` in the API client module. Tokens are not accepted on argv. The bearer is `AFTERSIGHT_TOKEN` when that is set. Otherwise it is the CLI session the daemon returns to a same-uid peer from `POST /v1/session` (see [ADR 0016](adr/0016-cli-session-doctor-export.md)). Commands, `--json` shapes, and exit codes (0 ok, 1 error, 2 usage, 3 daemon unavailable, 4 permission) are documented in [CLI.md](CLI.md). The MCP server uses a read-scoped token and wraps every text result in `untrusted_screen_content`. It has no tool that writes, deletes, pauses, exports, or fetches images.

Commands: `status`, `start`, `stop`, `restart`, `pause`, `resume`, `forget`, `search`, `token`, `doctor`, `mcp`, `export`. Export writes mode `0600`, warns that the output is unencrypted, and writes an audit row through `POST /v1/export` before it reads any frame. `doctor` combines local socket and directory checks with `GET /v1/doctor`. It is read-only unless `--repair`, and repair never deletes data. `start`, `stop`, and `restart` drive the launchd agent `com.aftersight.daemon`. `forget` asks for confirmation unless `--yes`. Captured text printed to a terminal has control characters replaced. `mcp` serves the MCP tools on stdio. See [ADR 0017](adr/0017-mcp-server.md) and [CLI.md](CLI.md#mcp-server).

Dependencies allowed: `aftersight-core`, and the client module of `aftersight-api`.

Dependencies forbidden: `aftersight-daemon`, `aftersight-db`, `aftersight-capture`, `aftersight-capture-macos`, `aftersight-crypto`, `aftersight-secrets`, `aftersight-scrub`, `aftersight-fs`, `aftersight-config`.

### Phase 1 crates

Prompt 01 created these as skeletons (crate header and unsafe-code attributes only). The sections below are the contract the Phase 1 prompts implement. Rank numbers refer to the [dependency table](#dependency-direction). "Allowed" lists what a crate may use; the rank rule still forbids anything at its own rank or above.

| Crate | Rank | Unsafe code |
| --- | --- | --- |
| `aftersight-models` | 5 | forbidden |
| `aftersight-governor` | 7 | forbidden |
| `aftersight-audio` | 8 | only in the `ffi` module; the crate root denies it and every other module has `#[forbid(unsafe_code)]`. ONNX Runtime (`ort`), libopus (`opus`) and whisper.cpp (`whisper-rs`) come through safe wrappers, so `ffi` is still empty |
| `aftersight-embed` | 8 | forbidden (ONNX Runtime is used through the safe `ort` API) |
| `aftersight-audio-macos` | 9 | allowed on macOS with `unsafe_op_in_unsafe_fn` and `undocumented_unsafe_blocks` denied; forbidden elsewhere (empty library) |
| `aftersight-llm` | 10 | forbidden |

Platform helpers that need `unsafe` and that a lower-ranked crate consumes (thread QoS, power and thermal sources, the process that owns a TCP port) are defined as traits in the consuming crate or in `aftersight-core`, implemented in a `-macos` crate, and injected by the daemon. This keeps `unsafe` in the `-macos` crates and keeps the arrows pointing down.

#### aftersight-models

Responsibility: the signed model manifest, verified download, and the verified model store. Every Phase 1 model file passes through this crate before any loader sees it. It is, with the API's loopback listener, the only network code in the daemon; `tests/network_boundary.rs` greps the workspace to keep it so. See [ADR 0025](adr/0025-model-supply-chain.md).

Public API:

```rust
Manifest::bundled() -> Result<Manifest, ModelError>       // models/manifest.json + .sig compiled in, verified with models/manifest.pub
Manifest::verify(json, sig, &ManifestKey) -> Result<Manifest, ModelError> // nothing parsed before the signature verifies
struct ModelEntry { id: ModelId, kind: ModelKind, version, licence, min_ram_mb, notes, optional, files: Vec<ModelFile> } // files[0] = weights
struct ModelFile { name, url, sha256, size_bytes, format: FileFormat }
enum ModelKind { Vad, Stt, DiarizeSeg, SpeakerEmbed, TextEmbed, Reranker }

impl ModelStore {
    fn new(data_dir, Manifest, Arc<dyn Clock>, Arc<EgressBroker>) -> Result<Self, ModelError>; // BrokerTransport (P2-11); installs nothing on its own
    async fn download(&self, &ModelId, InstallReason, &dyn ProgressSink, &CancellationToken)
        -> Result<InstalledModel, ModelError>;   // licence + reason + disk (size + 2 GB) checks, Range resume, full hash, 0444/0500
    fn open(&self, &ModelId) -> Result<VerifiedModelPath, ModelError>; // re-hash unless dev+ino+size+mtime+ctime matched within 7 days
    fn remove(&self, &ModelId) -> Result<(), ModelError>;
    fn verify_all(&self) -> Vec<(ModelId, Result<(), ModelError>)>;
}
enum InstallReason { UserAction, AudioConsent }      // AudioConsent only for the VAD model
struct VerifiedModelPath { /* private */ }            // only built here; the only type loaders accept
enum ModelError { Signature, Manifest, Integrity, Licence, Network, DiskSpace, NotInManifest, NotInstalled, Cancelled, NotAllowed, Io }
```

Progress: `ModelEvent { model: ModelTag, phase, done_bytes, total_bytes }` is defined in `aftersight-core`; the daemon passes a sink that calls `Pipeline::publish_model`, which sends `PipelineEvent::Model`, forwarded to `/v1/events` as `kind: "model"`.

Install records: `aftersight_daemon::install_model` downloads, re-opens the verified model, and only then writes the `models_installed` row through `DbWriter::record_model_installed`.

Tests: `aftersight-models-testkit` runs the production broker (`EgressBroker::for_test_network`) against a local TLS server whose CA (made per run) only the test broker trusts, with the allowlisted host names pinned to it. That constructor exists only with `aftersight-egress/test-network` (pulled in by `test-https`), which a release build refuses to compile. `tests/compile_fail.rs` (trybuild) proves `VerifiedModelPath` cannot be built outside the crate.

Never: download from a URL not in the signed manifest, follow a redirect off the allowlist, use a proxy other than `settings.egress.proxy` (through the broker), accept a licence outside the allowlist, accept pickle or archive content, read captured data, or download at daemon startup.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto`, and `aftersight-scrub` (the documented chain permits them; Prompt 04 uses only `core` and `fs`). External: `ed25519-dalek`, `sha2`. Since P2-11 no HTTP or TLS client: downloads go through `aftersight-egress`. With the `onnx` feature (audio and embeddings), `ort`, for `onnx_environment()`: ONNX Runtime's one environment per process, shared by every ONNX model.

Dependencies forbidden: `aftersight-secrets`, `aftersight-db` and everything above it. Install records (`models_installed`) are written by the daemon through `DbWriter`, not by this crate.

#### aftersight-governor

Responsibility: decide when heavy ML may run, so that capture always wins and the battery is respected. Owns the ML worker pools (STT, diarization, embedding) and hands out revocable permits.

Public API sketch:

```rust
enum WorkClass { Llm, Stt, Diarize, Backfill, Embed, Lens }    // priority order; Lens (P2-15) runs only when Embed may
struct Governor;
impl Governor {
    fn new(cfg: GovernorConfig, sources: GovernorSources, metrics: Arc<Metrics>) -> Arc<Self>;
    async fn acquire(&self, class: WorkClass, cost: Cost) -> Permit;
    fn acquire_until(&self, class: WorkClass, cost: Cost, deadline: Instant) -> Option<Permit>;
    fn spawn_on(&self, pool: MlPool, job: impl FnOnce() + Send + 'static) -> Result<JobHandle, GovernorError>;
    fn set_meeting_active(&self, active: bool);
    fn state(&self) -> GovernorState;              // aftersight_core::GovernorHealth: no content
    fn subscribe(&self) -> watch::Receiver<GovernorState>;   // decisions, not every sample
    fn start(self: &Arc<Self>) -> Result<Poller, GovernorError>;
}
struct Permit; impl Permit { fn should_yield(&self) -> bool; }   // revocable
enum MlPool { Stt, Diarize, Embed, Lens }                       // one thread each; Lens (P2-15) background QoS
trait PowerSource { fn snapshot(&self) -> PowerSnapshot; }       // AC/battery %, Low Power Mode
trait ThermalSource { fn state(&self) -> ThermalLevel; }         // nominal/fair/serious/critical
trait CpuSource { fn cpu_time(&self) -> Option<Duration>; }      // this process, user + system
trait ThreadQos { fn set_current(&self, qos: QosClass); }        // utility for STT and diarization, background for embed
```

The macOS readers (`IOKit` power sources, `NSProcessInfo` thermal state and Low Power Mode, `getrusage`, `pthread_set_qos_class_self_np`) are in `aftersight-capture-macos` (`governor_sources()`), not in the audio backend, which the daemon names only in its consent flow; the daemon injects them. The LLM client takes `Llm` permits (one at a time, no CPU pool: the model runs in Ollama).

Policies (stricter-only via env: the battery threshold can only go up, `max_ml_cores` only down, `thermal_backoff` only on): on battery below `pause_ml_on_battery_below` (30%, resume at +5 points) and in Low Power Mode, embeddings and backfill pause and STT runs only in an active meeting; thermal serious/critical pauses embeddings and backfill and switches STT to the smallest installed model, until fair or better for 60 s; capture p95 (trigger to persisted, 10 s window, read every second) over 2.5 s sheds background ML at once, then STT outside meetings after 10 s more, then all STT and diarization after another 10 s, stepping back down one level per 10 s at or under 80% of the budget; this process above `(max_ml_cores + 1) × 100%` CPU sheds background ML; `max_ml_cores` caps the cores held by permits, and a waiting higher class goes first. Power, thermal, and CPU are polled every 10 s on the governor's thread; capture latency every second (atomics only). Work the governor holds back is never lost: audio chunks wait as `transcribe_pending`.

Never: block or slow the screen or audio capture path; run inference itself; read captured content.

Dependencies allowed: `aftersight-core`, `aftersight-config`. (Ranks 0–6 are permitted, but nothing below `config` is needed.) External: `tokio` (sync), `tracing`, `thiserror`.

Dependencies forbidden: the `-macos` crates (implementations are injected), `aftersight-capture`, `aftersight-audio`, `aftersight-embed`, `aftersight-llm`, and everything above.

#### aftersight-audio

Responsibility: the platform-neutral audio pipeline. Traits for sources and engines, the real-time ring buffer, resampling, VAD, chunking, Opus encoding and ASM1 encryption, the STT worker and backfill, diarization and speaker clustering, the `AudioGate`, the meeting state machine, and per-device health. No OS types.

Public API sketch:

```rust
trait AudioSource { fn list_devices(&self) -> Vec<AudioDeviceInfo>;           // uid_hash, kind Mic|System, name, rate, channels
                    fn start(&self, dev: &AudioDeviceId, sink: RingProducer, deadline: Instant) -> Result<(), AudioError>;
                    fn stop(&self, dev: &AudioDeviceId, deadline: Instant) -> Result<(), AudioError>; }
trait Vad { fn process(&mut self, frame_16k_30ms: &[f32]) -> VadDecision; }
trait SttEngine { fn transcribe(&self, chunk: &AudioChunk16k, opts: &SttOptions, deadline: Instant)
                    -> Result<Vec<TranscriptSegment>, AudioError>; }   // start_ms, end_ms, text, avg_logprob, no_speech_prob
trait Diarizer { fn diarize(&self, chunk: &AudioChunk16k, deadline: Instant) -> Result<Vec<Turn>, AudioError>; }
trait AudioSystemState { fn mic_in_use_by_others(&self) -> bool; fn is_screen_locked(&self) -> bool; fn is_paused(&self) -> bool; }
trait MeetingSignals { fn poll(&self) -> MeetingSignalSnapshot; }      // apps, mic-in-use, title patterns, browser host (fed by daemon)
trait AudioStore { fn persist(&self, &AudioChunk16k) -> Result<AudioChunkId, AudioError>;      // P08: Opus + ASM1 + InsertAudioChunk
                   fn mark_transcribe_pending(&self, AudioChunkId); fn next_pending(&self) -> Option<AudioChunkId>;
                   fn load(&self, AudioChunkId) -> AudioChunk16k;                            // backfill: decrypt + decode
                   fn store_transcript(&self, &ChunkTranscript); }                           // P13: scrubbed segments + turns

struct AudioPipeline;   // per device: Ring -> Resample(16 kHz mono) -> VAD -> Chunker -> [Encode+Encrypt, STT queue] -> Diarize -> Scrub -> DbWriter
struct AudioGate;       // paused / locked / muted / excluded / no meeting in meetings_only / no consent -> counted drop
struct MeetingStateMachine; // Idle -> Candidate -> Active -> Ending -> Idle; pure, TestClock-driven; manual override wins
enum AudioEvent { ChunkPersisted, ChunkTranscribed, DeviceStalled, DeviceChanged, Overrun, MeetingStarted, MeetingEnded } // never text
struct WhisperEngine; struct ParakeetEngine; struct SileroVad; struct OnnxDiarizer;  // all load from VerifiedModelPath
```

Implemented in Prompt 05 (traits, ring, resampler, chunker, STT queue and backfill, health, events, mocks in `aftersight_audio::mock`). `AudioPipeline` has three stages that tests drive step by step (`pump`, `persist_ready`, `transcribe_next`) or `spawn_workers` runs on threads; stages are joined by a bounded channel (capture to persist, full means a counted drop, never a wait) and the bounded STT queue. The ring is lock-free with exact overrun accounting: the producer moves the shared read index by compare-and-swap past the samples it overwrites and counts exactly those. Chunk timestamps follow the 16 kHz sample timeline from the device start, including discarded stretches (overrun, pause, lock); a discarded stretch also closes the open chunk and clears its pre-roll, so audio heard while paused or locked is never part of a chunk. Storage stays behind `AudioStore`; since Prompt 09, `transcribe_pending` is the `audio_chunks.transcribe_state` column.

Implemented in Prompt 08 ([ADR 0031](adr/0031-vad-runtime-and-opus-storage.md)):
- **`SileroVad`.** Runs through `ort` on pyke's static ONNX Runtime, `CoreML` first with CPU fallback. It is opened only from a `VerifiedModelPath` of kind `vad`. One session is shared by all devices; each device keeps its own recurrent state. The defaults come from `evals/vad`.
- **`codec`.** Ogg/Opus (RFC 7845): 16 kHz mono, 24 kbps VBR, the `audio` application, built in a zeroed-on-return `BufferPool`.
- **`AudioGate`.** Replaces `AudioParts.system`. It is checked before resampling, before persisting, and in the store before encrypting. Every drop is counted in milliseconds in `Metrics` (`audio_dropped_*`).
- **`DbAudioStore`.** Opus, then ASM1 under the hour's audio segment key, then an atomic `0600` write to `media/audio/<yyyy>/<mm>/<dd>/<segment_id>/<chunk_id>.asm`, then `InsertAudioChunk`. On a failed row the file is deleted.
- **`decrypt_audio_stream`.** Playback for the API.

On the writer side:
- New commands: `OpenAudioSegment`, `UpsertAudioDevice`, `OpenAudioChunk`, and `InsertAudioChunk`, which is batched with frames.
- `WriterSecrets.audio_root` wraps the audio segment keys.
- The orphan sweep covers `audio_chunks`.

Implemented in Prompt 09 ([ADR 0032](adr/0032-stt-engines-and-guards.md)):
- **`WhisperEngine`.** whisper.cpp through `whisper-rs`, Metal on macOS, built with `GGML_NATIVE=OFF` (`.cargo/config.toml`) so a release runs on every Apple Silicon Mac. One decoding template per loaded model: no translation, temperature 0 with 0.2 fallback, token timestamps, blank and non-speech tokens suppressed, no initial prompt and no context between chunks. The 4x deadline is enforced inside whisper.cpp by its abort callback. whisper.cpp's logging is routed into `whisper-rs` and dropped.
- **`ParakeetEngine`.** Parakeet TDT 0.6B v3 (sherpa-onnx int8 export) on the shared ONNX Runtime environment, CPU provider. `mel` is NeMo's log-mel front end (pre-emphasis, centred 512-point STFT, Slaney mel, per-feature normalization); decoding is TDT greedy search.
- **`WarmSlot`.** Both engines load on first use or `warm()`, unload after 10 minutes idle (`idle()`, called by idle STT workers) and on `release()` (workers stopping = audio off).
- **`select_stt`.** `audio.stt_engine` picks the engine; a missing or unusable Parakeet model falls back to Whisper with `SttFallback`, which maps to `HealthReason::SttFallback`. Nothing falls back off the device.
- **`stt_guard`.** Drops segments with `no_speech_prob > 0.6` and `avg_logprob < -1.0`, stock silence hallucinations over under 300 ms of VAD speech (`AudioChunk16k.speech_spans`, stored as `audio_chunks.vad_spans` for the backfill), and annotations such as `[BLANK_AUDIO]`; `dedupe_overlap` removes words the next chunk repeats from the 500 ms overlap.
- **Scrubbing.** `aftersight_scrub::scrub_spoken` adds `SpokenDetector` (digits said as words, said passwords and codes, spelled-out emails; label `NUMBER` for other long spoken numbers). It runs before the dedupe tail or the store sees any text.
- **Worker pool.** `PipelineConfig.stt_workers` threads (default 1), one chunk each at a time. Timeouts count in `AudioStats.stt_timeouts`; failed and timed-out chunks go back to `transcribe_pending`.
- **Storage.** Migration 0005 adds `audio_chunks.transcribe_state` (`queued`, `pending`, `done`) and `vad_spans`. `InsertTranscript` writes every segment, its `transcript_fts` row, and the chunk's `done` state in one transaction; `ClaimPendingAudio` hands the backfill the oldest pending chunk; `RequeueAudio` (`DbAudioStore::requeue_after_restart`) returns chunks a previous run left queued. `ChunkTranscribed` carries counts, never text.

Implemented in Prompt 10 ([ADR 0033](adr/0033-local-diarization-and-speakers.md)):
- **`LocalDiarizer`.** pyannote segmentation-3.0 and CAM++ (VoxCeleb) on the shared ONNX Runtime, CPU, both from a `VerifiedModelPath`, in a `WarmSlot`. `fbank` is Kaldi's filterbank front end. Per chunk: 10 s windows every 2.5 s, a voiceprint per piece of each local speaker's solo speech, average-linkage clustering (cosine 0.55), small clusters absorbed, turns rebuilt from the windows' votes.
- **`SpeakerTracker`.** One scope per meeting plus an ambient one, each with a random token. Speakers are matched greedily across chunks (cosine 0.6), with mic and system-audio speakers kept apart. The one voice of a mic chunk is the user. With `audio.remember_speakers`, scopes start from the remembered speakers.
- **Pipeline.** Diarization runs after STT with a 2x-chunk deadline. Failure or timeout stores the transcript with speakers unknown (`diarize_failed`, `diarize_timeouts`). `AudioChunk16k.meeting` comes from `AudioPipeline::set_meeting`. Idle STT workers end over scopes and delete their voiceprints; workers stopping ends them all; every start deletes leftovers.

Implemented in Prompt 11 ([ADR 0034](adr/0034-meeting-detection.md)):
- **`meeting`.** `classify` (meeting app, meeting site by scrubbed URL host, or meeting title, each with another process on the microphone) and the pure `MeetingStateMachine`: Idle, Candidate (5 s), Active, Ending (60 s grace), Idle. The manual start and stop win. The app list is `data/meeting_apps.txt`.
- **`meeting_ctl`.** `MeetingController` applies the transitions in this order:
  - it checks the `meeting_notice` acknowledgement first;
  - it writes the `meetings` row, stamps the pipeline, and opens the gate (`in_meeting`, and `meeting_notice` only when acknowledged);
  - it opens or releases the devices through `MeetingCapture` in `meetings_only`;
  - it audits manual overrides.
  `MeetingPoller` is the `aftersight-meetings` thread.
- **Gate.** Without the notice, a meeting's system audio is dropped as `NoMeetingConsent`. `check_chunk` keeps a chunk heard during a meeting after the meeting ends. `AudioPipeline::cut` ends chunks in progress when a meeting pauses or ends.
- **Storage.** `audio_chunks.meeting_id` is set from the chunk's stamp. Frames belong to a meeting by time range (`DbReader::meeting_frames`). `close_open_meetings` ends meetings a crash left open.

Invariants: the producer side of the SPSC ring (sized for 10 s) runs inside the OS callback and never allocates, locks, logs, or makes a syscall; overflow overwrites the oldest samples and increments an atomic counter. Chunks are 1–30 s, cut at ≥ 600 ms of silence, with 500 ms overlap; non-speech is not stored. The STT queue is bounded (64); when full, audio stays encrypted on disk as `transcribe_pending`. Silence is not failure; no buffers for 10 s is `Stalled`. Transcripts and speaker labels are scrubbed before they reach the writer. The STT initial prompt is always empty.

Never: call macOS APIs; persist audio while the gate is closed; write plaintext audio to disk; send audio or text off the device; put transcript text into `AudioEvent`, logs, or errors; expose speaker embeddings outside the DB.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`, `aftersight-crypto` (ASM1, audio segment keys), `aftersight-scrub`, `aftersight-models` (`VerifiedModelPath`), `aftersight-db` (writer commands and types), `aftersight-governor` (permits and pools).

Dependencies forbidden: `aftersight-capture`, `aftersight-embed` (siblings), `aftersight-audio-macos`, `aftersight-capture-macos`, `aftersight-llm`, `aftersight-api`, `aftersight-daemon`, `aftersight-secrets`.

#### aftersight-audio-macos

Responsibility: macOS implementations of the audio traits. CoreAudio microphone capture, Core Audio process taps for system audio (macOS 14.2+), device-change listeners, Microphone permission, meeting-app and mic-in-use signals. Compiles to an empty library on other platforms.

Meeting signals (Prompt 11): `PlatformSignals` over `MacMeetingPlatform`.
- Process input state and the default input's `IsRunningSomewhere` are read through the control threads. The process's own pid never counts.
- Running apps come from `NSWorkspace`. Front app and window titles come from `CGWindowListCopyWindowInfo`; only meeting-relevant titles are kept.
- `BrowserUrls` holds screen capture's scrubbed browser URLs for 10 minutes.

Public API sketch:

```rust
struct MacMicSource;          // CoreAudio/AUHAL; RT callback copies into the ring only
struct MacSystemAudioSource;  // AudioHardwareCreateProcessTap + aggregate device; excludes our own process and excluded bundle ids; non-muting
struct AudioControlThread;    // every start/stop/create/destroy runs here with a timeout (2 s)
struct MacAudioPermission;    // AVCaptureDevice authorization; request only on explicit user action
struct MacMeetingSignals;     // NSWorkspace apps, kAudioDevicePropertyDeviceIsRunningSomewhere, window-title patterns
struct MacAudioSystemState;
fn device_uid_hash(uid: &str) -> UidHash;   // SHA-256; the raw UID or serial is never stored
```

Invariants: device changes restart each capture stream (microphone, system audio) at most once per 10 s; an unplugged device is `Degraded(NoDevice)` for that device only; lock and pause stop the stream and release the tap so the system mic indicator turns off; on macOS without taps, system audio is `Unavailable` with a reason and the mic still works; no virtual audio driver is installed. Every `unsafe` block has a `// SAFETY:` comment and a test.

Never: prompt for Microphone permission at daemon start; allocate, lock, or log in the audio callback; capture Aftersight's own process; mix mic and system streams.

Implemented in Prompt 06 (microphone): `MacMicrophone` is both the pipeline's `AudioSource` and the supervisor's `MicPlatform`; every Core Audio call goes through a control thread with deadlines (a timed-out start is never opened late, a late open is closed at once, a stop always runs). `MicSupervisor` is portable and tested with mocks: it follows the default input or a pinned device, restarts the stream for device changes at most once per 10 s (per stream, so 20 changes in 2 s are one restart), stops the stream on lock and pause, needs `Authorized` before any open (opening while undetermined would prompt), and reports `MicHealth` (`Faulted(PermissionRevoked)`, `Degraded(NoDevice | StartFailed | RestartDeferred | Wedged)`, `Paused(Locked | Paused)`), separate from screen health. The daemon supervisor and `/health` read it from Prompt 23 ([ADR 0038](adr/0038-phase1-daemon-wiring-and-audio-supervision.md)). [ADR 0029](adr/0029-microphone-capture-via-auhal.md) records the AUHAL choice.

Implemented in Prompt 07 (system audio): `MacSystemAudio` creates a private, unmuted, mono Core Audio process tap in a private aggregate device on its own control thread (`aftersight-tap-ctl`), with the tap functions resolved by `dlsym` so the app still launches on macOS 14.0 (system audio is `Unavailable` below 14.2; the microphone is unaffected). The portable `SystemSupervisor` builds the tap plan (global minus our processes and `audio.excluded_bundle_ids_audio` with their helpers, or only the meeting app's processes in `meetings_only`), applies narrowing changes at once and other changes at most once per 10 s, destroys the tap on lock and pause, and reports `SystemHealth` (`Faulted(PermissionDenied)` by a documented heuristic, since macOS has no status API). `SplitSource` keeps microphone and system audio as separate pipeline devices; segments carry `kind` and `is_self`. [ADR 0030](adr/0030-system-audio-via-process-taps.md) records the verified API surface.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-audio` (traits), and ranks 0–7 as needed. External: `objc2`, `block2`, `objc2-audio-toolbox`, `objc2-core-audio`, `objc2-core-audio-types`, `objc2-av-foundation`, `objc2-core-foundation`, `objc2-foundation` ([ADR 0029](adr/0029-microphone-capture-via-auhal.md); not cpal or `coreaudio-sys`).

Dependencies forbidden: `aftersight-capture-macos` (sibling; the daemon passes browser-host signals from the screen pipeline), `aftersight-capture`, `aftersight-embed`, `aftersight-llm`, `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

#### aftersight-embed

Responsibility: the local text-embedding engine, the chunker that turns frames and transcripts into chunks, and the background indexer that fills `chunk_vec`.

Public API sketch:

```rust
enum EmbedKind { Query, Passage }
trait Embedder: Send + Sync {
    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, EmbedError>;
    fn dim(&self) -> usize;
    fn model_id(&self) -> &str;
}
trait InferenceEngine: Send + Sync;  // one batch of raw inference; reached only through GovernedEmbedder
struct GovernedEmbedder;  // implements Embedder: scrubber check, WorkClass::Embed permit per call, batches of 32, yields between batches
impl GovernedEmbedder {
    fn onnx(model: &VerifiedModelPath, onnx: OnnxConfig, config: EmbedConfig, governor: Arc<Governor>) -> Result<Self, EmbedError>;
    fn embed_some(&self, texts: &[&str], kind: EmbedKind, deadline: Instant) -> Result<Vec<Vec<f32>>, EmbedError>; // a prefix when revoked
    fn token_count(&self, text: &str, kind: EmbedKind) -> Result<usize, EmbedError>; // for the chunker
}
enum Provider { Cpu, CoreMl }  // CoreMl (Apple silicon default): fixed 32x256 MLProgram, CPU for longer texts
const MODEL_SPECS: &[ModelSpec]; // per model card: prefixes, pooling, normalize, dim, max tokens
fn check_scrubbed(texts: &[&str]) -> Result<(), EmbedError>;  // PrivateKeyBlock, SeedPhrase, API keys
trait VectorStore;       // search_model, missing, store, refuse, activate
struct DbVectorStore;    // VectorStore over chunk_vec / chunk_vec_next through DbReader and DbWriter, with the vector cap
async fn reembed(store: &impl VectorStore, embedder: &Arc<GovernedEmbedder>, stop: &AtomicBool) -> Result<ReembedReport, EmbedError>;
async fn reembed_until(store, embedder, stop, deadline: Option<Instant>) -> Result<ReembedReport, EmbedError>;
fn embed_query(e: &dyn Embedder, q: &str) -> Result<Vec<f32>, EmbedError>;  // used by api/llm before hybrid search
fn chunk_frame(tokens: &dyn Tokens, frame: &FrameForIndex, previous: Option<(i64, &str)>) -> Result<Vec<NewChunk>, EmbedError>; // <=256-token windows, 32 overlap, app+title header, near-duplicate join (Jaccard > 0.9)
fn chunk_transcripts(tokens: &dyn Tokens, segments: &[TranscriptForIndex], hold_after: Option<i64>) -> Result<(Vec<NewChunk>, Option<i64>), EmbedError>; // speaker turns <=256 tokens
struct Indexer;          // rounds: chunk (5 s), embed recent-first in DbWriter batches of 64 under permits (10 s), wait 5 s or wake; stop()
```

Engine choices, measurements, and determinism: [ADR 0036](adr/0036-embedding-engine.md).

Invariants: input is already-scrubbed text from the DB, and the embedder refuses text that still matches a high-severity scrubber pattern, in every build (defense in depth); output is bitwise identical for the same text on one machine, alone or in any batch; truncation is by tokens on UTF-8 boundaries; all work runs under `WorkClass::Embed` permits; old vectors are deleted only when the new model covers every chunk.

Never: persist vectors outside SQLCipher; return vectors to any API, MCP, export, or log; read live capture; touch the network.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-scrub` (defense-in-depth check), `aftersight-models` (with its `onnx` feature), `aftersight-db`, `aftersight-governor`. External: `ort` (the audio crate's pinned build), `tokenizers` without default features (pure Rust, no network).

Dependencies forbidden: `aftersight-audio`, `aftersight-capture` (siblings), the `-macos` crates, `aftersight-llm`, `aftersight-api`, `aftersight-daemon`, `aftersight-secrets`.

#### aftersight-llm

Responsibility: the `LlmProvider` trait, the loopback-only Ollama client, and the retrieval-augmented answer engine with citations. See [ADR 0023](adr/0023-no-cloud-in-phase1.md) and [ADR 0027](adr/0027-local-llm-via-ollama.md).

Public API sketch:

```rust
trait LlmProvider: Send + Sync {                     // no tool calling: the model cannot act
    async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError>;
    async fn model_info(&self, id: &str) -> Result<ModelInfo, LlmError>;   // digest, context_len, family, size
    fn generate_stream(&self, req: GenerateRequest, cancel: CancellationToken) -> BoxStream<'_, Result<Token, LlmError>>;
}
struct OllamaProvider;   // loopback-only pinned SocketAddr; no redirects; no proxies; digest pinned; listener-process check
#[cfg(feature = "cloud-providers")] pub mod cloud {} // Phase 2 slot (default on, empty until P2-13); local-only + cloud-providers = compile_error!

struct AnswerEngine;     // ADR 0037
impl AnswerEngine {
    fn ask(self: &Arc<Self>, req: AskRequest, cancel: CancellationToken) -> AnswerStream; // Retrieved | Text | Done(Answer) | Failed
}
trait HistorySource;     // hybrid search, meetings, frame text; DbHistory over HybridSearcher + DbReader
fn build_context(..);    // <untrusted_screen_content>/<untrusted_audio_transcript>, hidden chars stripped (core::invisible) + NFKC, scrubbed again, escaped, 1,500 chars and 1,500 est. tokens a hit
fn validate_answer(..);  // citations must be provided ids; "not grounded" flag; links/images as plain text, then every `](` -> `] (`; scrubbed again
fn parse_question(q: &str, at: TimeContext) -> ParsedQuestion;   // deterministic, no LLM; local days from the caller's UTC offset
trait PortOwnerProbe { fn owners(&self, addr: SocketAddr) -> Result<Vec<ProcessIdentity>, ProbeError>; } // aftersight-core; MacPortOwnerProbe in aftersight-capture-macos; injected into OllamaProcessCheck
struct Governed<P>;      // wraps a provider: each answer holds a WorkClass::Llm permit, so embedding and backfill yield
```

Invariants: retrieval runs with the caller's scopes (no screen text without `read`, no transcripts without `read_audio`); the system prompt is a versioned file under CODEOWNERS review; budgets are 1 retrieval round, 8k context tokens, 1,024 answer tokens, 60 s total; chat acquires a `WorkClass::Llm` permit.

Never: reach a non-loopback host; read `HTTP(S)_PROXY`; log prompts, context, or outputs at any level in release; give the model a tool; generate session titles with the model; depend on live capture.

Chat history and routes (Prompt 21). `aftersight-db` writer commands `create_chat_session`, `append_chat_exchange` (question and validated answer in one transaction, after the answer is done; a citation whose source vanished meanwhile is dropped), `delete_chat_session` and `delete_all_chats` (each checkpoints). Every path that deletes frames or transcripts runs a citation sweep: a forget (range, last N minutes, meeting) either deletes each exchange whose answer cited a deleted source (`delete_cited_chats`, default on, stored in `forget_requests` so a resumed forget keeps it) or removes those ids and sets `sources_forgotten`; shred, retention age, and the storage cap only mark. Retention deletes chat messages older than `keep_days`. The API's chat routes need `chat`:

```
POST   /v1/chat/sessions                      create (409 + hint when llm is off or no model is pinned)
GET    /v1/chat/sessions?limit&cursor         list, titles scrubbed
DELETE /v1/chat/sessions                      delete all chat history (audited chat.delete_all)
GET    /v1/chat/sessions/{id}                 messages; an answer built with read/read_audio is withheld from a token without it
DELETE /v1/chat/sessions/{id}                 delete (audited chat.delete)
POST   /v1/chat/sessions/{id}/messages        {question, utc_offset_minutes} -> SSE: token, citation, done | error
```

The ask route takes ≤ 8 KiB, allows 10 questions a minute and one answer in progress per token, writes one `chat.ask` audit row (actor token, `session= hits= model=sha256:`) and never the question, and cancels the answer when the client disconnects. The daemon's `ChatBackend` builds the engine from settings (pinned Ollama model, signed-process check, governor, hybrid search sharing the indexer's embedder) and caches it until they change.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-scrub` (output scrub), `aftersight-db` (read-only types and reader for retrieval), `aftersight-governor`, `aftersight-embed` (query embedding). External: an HTTP client restricted to loopback.

Dependencies forbidden (enforced by `scripts/check_deps.py`): `aftersight-audio`, `aftersight-capture`, `aftersight-audio-macos`, `aftersight-capture-macos`, `aftersight-models` (Ollama models are pinned by digest, not by our manifest), `aftersight-secrets`, `aftersight-api`, `aftersight-daemon`, `aftersight-cli`.

#### Phase 1 changes to Phase 0 crates

- **aftersight-core:** `PortOwnerProbe`, `ProcessIdentity` (pid, path, Developer ID signer) and `CodeSigner` (team id, identifier); `HealthReport` v2 sections (audio, index, llm, governor), still content-free; `Sensitive` coverage for transcripts, speaker names, prompts, and outputs.
- **aftersight-config:** `schema_version = 2` with sections `audio`, `consent`, `search`, `llm`, `governor`, and a v1→v2 migration. The stricter-only env/CLI rule covers `audio.enabled`, `llm.ollama_url`, and `consent.jurisdiction`.
- **aftersight-crypto:** `KeyClass::AudioRoot` and `KeyClass::AudioSegment(SegmentId)`; `SyncRoot` and `Lens` reserved (return `CryptoError::Reserved`). ASM1 version 2 adds a `content_type` byte (0 = JPEG, 1 = Opus) bound into the AAD; version 1 files still decrypt. Phase 0 derived keys stay byte-identical (golden test).
- **aftersight-scrub:** a spoken detector set for transcripts (number words, "my password is …", "the code is …", spelled emails); `RegionRedactor` paints solid rectangles over image regions that held redacted text ([ADR 0028](adr/0028-image-region-redaction.md)).
- **aftersight-db:** migrations 0004 (Phase 1 tables) and 0007 (`chunk_vec`, Prompt 16); sqlite-vec statically linked and registered in one audited FFI function, the only `unsafe` in the crate; writer commands for audio, transcripts, speakers, meetings, chunks, vectors, chat; hybrid search that takes an already-computed query vector (the caller embeds the query, so `db` stays below `embed`); retention and forget for every new table.
- **aftersight-capture-macos:** OCR bounding boxes and `AXFrame` lookups for scrub hits; implementations of `ThreadQos`, `PowerSource`, `ThermalSource`, and `PortOwnerProbe`.
- **aftersight-api:** scopes `read`, `read_audio`, `chat`, `control`, `admin` ([ADR 0026](adr/0026-token-scope-split.md)); meetings, transcripts, audio stream, speakers, chat (SSE), models, and LLM-model routes; `sources`, `mode`, `speaker` on search. It may now depend on `aftersight-llm`, `aftersight-embed`, and `aftersight-audio` types; it still never depends on a `-macos` crate.
- **aftersight-daemon:** wires everything in the startup order keys → DB → model verification → governor → screen → audio (only with consent ack and permission) → meeting detector → indexer → LLM (only if enabled) → API. A Phase 1 failure degrades that component and never stops screen capture.
- **aftersight-cli:** `audio`, `meetings`, `transcripts`, `models`, `index`, `ask`, `speakers`; exit code 5 = feature disabled or not configured.

### Phase 2 crates

Added as skeletons in Phase 2 Prompt 01: a `//!` header (purpose, invariants, must never) and safety attributes, no behaviour and no dependencies yet. The sketches below are the plan each later prompt builds to. "Dependencies allowed" is the most a crate may take. In "Dependencies forbidden", edges that point up or sideways, and the named bans in [Dependency direction](#dependency-direction), fail `scripts/check_deps.py`; the rest are review rules, and a prompt that needs one adds it to `BANNED` in the same change.

Each `*-windows` crate compiles to an empty library off Windows, and each `*-linux` crate off Linux, with the same pattern as `aftersight-capture-macos`. `scripts/check-headers.sh` enforces the `unsafe` attributes.

CI runs a matrix of macos-14, windows-2022 and ubuntu-24.04: format, clippy, unit tests, and the source checks (headers, dependency direction, `no-cfg-os.sh`, `single-egress.sh`). macOS and Linux build the whole workspace. Windows builds the crates in `scripts/ci/windows-crates.txt`: the Phase 0/1 crates (`fs`, `config`, `core`, `crypto`, `secrets`, `db`, `models`, `audio`, `api`, `cli`, `daemon`) use Unix-only APIs without a Windows path. Prompt 04 moves those behind `aftersight-platform` traits and Prompt 05 adds the Windows implementations, and the list grows until the Windows leg can build `--workspace`. Linux system packages come from one pinned script, `scripts/ci/install-linux-deps.sh`.

#### aftersight-platform

Responsibility: OS-neutral traits for every OS service the daemon needs, their macOS, Windows and Linux implementations, and the platform conformance suite ([ADR 0041](adr/0041-platform-abstraction-and-conformance.md)). Built by P2-04 (traits, macOS move), P2-05 (Windows), P2-08 (Linux). The per-OS APIs are in [Platform traits per OS](#platform-traits-per-os).

```rust
// As built (P2-04); see ADR 0041 "As built" for the differences from the plan.
trait KeyStore: Send + Sync {
    fn kind(&self) -> KeyStoreKind;                 // Keychain | Tpm | Dpapi | SecretService | Passphrase | Unsupported | Test
    fn is_available(&self) -> Availability;         // Ready | Locked | Missing | Unsupported { reason }; never prompts
    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError>;            // never creates
    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError>;  // creates only when Missing
    fn delete_master(&self) -> Result<(), KeyStoreError>;
    // begin_rotation / commit_rotation / abort_rotation: the Phase 0 two-slot rotation
}
trait SecurePerms   { fn secure_dir(&self, p: &Path) -> Result<(), PermError>; fn secure_file(&self, p: &Path) -> Result<(), PermError>;
                      fn verify(&self, p: &Path) -> PermReport; }  // owner, owner-only, loose entries, inherited ACEs, writable ancestor, network mount
trait IpcTransport  { fn bind(&self, name: &str) -> Result<IpcListener, IpcError>;             // InUse when another listener holds the name
                      fn connect(&self, name: &str) -> BoxFuture<Result<IpcStream, IpcError>>;
                      fn peer_identity(&self, s: &IpcStream) -> PeerIdentity; }               // uid/sid, pid, exe; audit only
trait SessionState  { fn is_locked(&self) -> bool; fn is_remote_session(&self) -> bool;
                      fn is_fast_user_switched_away(&self) -> bool; fn events(&self) -> SessionEvents; }
trait PowerSource   { fn on_battery(&self) -> Option<bool>; fn battery_pct(&self) -> Option<u8>;
                      fn low_power_mode(&self) -> bool; fn thermal(&self) -> ThermalState; }
trait ProcessIdentity { fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError>; fn code_signer(&self, pid: u32) -> Option<SignerId>;
                        fn tcp_listeners(&self, addr: SocketAddr) -> Result<Vec<u32>, ProcessError>; }
trait Autostart     { fn install(&self) -> Result<(), AutostartError>; fn uninstall(&self) -> Result<(), AutostartError>;
                      fn is_installed(&self) -> bool; }
// Constructors for this OS: keystore(), secure_perms(), ipc(dir), session_state(), power_source(),
// process_identity(), autostart(label, program). Windows and Linux return fail-closed Unsupported stand-ins until P2-05 / P2-08.
```

Invariants: `Locked` and `Missing` are reported, never replaced with a new key; unsafe only in the `macos`, `windows` and `linux` modules; every OS call that can hang has a timeout.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`. External: OS bindings (`objc2`/`security-framework` on macOS, `windows` on Windows, `rustix`, `zbus` and a Secret Service client on Linux), `secrecy`, `zeroize`, `argon2` (Linux passphrase mode).

Dependencies forbidden: every crate at rank 4 and above (`crypto`, `secrets`, `scrub`, `egress`, `db`, capture, audio, ...). `aftersight-lens` may not depend on it.

#### aftersight-egress

Responsibility: the only outbound network path; broker, per-purpose allowlists, Offline mode, TLS and proxy policy, ledger, kill switch ([ADR 0046](adr/0046-single-egress-broker.md)). Built by P2-11 (P2-12 adds payload and approval types; P2-25 wires it).

```rust
impl EgressBroker {
    fn new(EgressConfig, Arc<dyn LedgerSink>, Arc<dyn AdminAudit>, Arc<dyn Clock>) -> Result<Self, EgressError>;
    async fn request(&self, EgressRequest) -> Result<Response, EgressError>;
    async fn set_offline(&self, on: bool, admin: Option<AdminAction>) -> Result<(), EgressError>; // off needs admin; audited
    async fn panic_stop(&self, actor: Option<i64>);   // cancel in flight, Offline on, stop marker on disk
    async fn clear_stop(&self, admin: AdminAction);   // Offline stays on
    fn status(&self) -> EgressStatus;                 // { offline, stopped }; subscribe() for the tray
    fn set_cloud_endpoint(&self, CloudKind, id, &Url); fn set_lens_hosts(&self, lens_id, declared, granted);
    // crate shims, the only System-token minters:
    async fn model_download(&self, &Url, offset: u64, Initiator) -> Result<Response, EgressError>;
    async fn update_fetch(&self, &Url, Initiator) -> Result<Response, EgressError>;
}
pub struct EgressRequest { purpose: Purpose, method: Method, url: Url, headers: HeaderMap,
                           body: OutboundBody, data_classes: DataClasses, approval: ApprovalToken }
enum Purpose { ModelDownload, UpdateCheck, CloudLlm { provider_id }, CloudStt { provider_id }, Lens { lens_id } }
struct OutboundBody { /* private: Empty | NoUserContent(Bytes) | Pipeline(..) */ } // only empty() is public
struct ApprovalToken { /* private, not Clone */ }  // System | Preview | Grant{id}; single-use serial; bound to SHA-256
trait LedgerSink { async fn append(&self, LedgerRecord) -> Result<(), LedgerError>; fn ready(&self) -> bool; }
enum EgressError { Offline, Stopped, HostNotAllowed, AddressRefused, Approval, RequestRefused, RateLimited, Ceiling,
                   Redirect, TooLarge, Timeout, Cancelled, Network, Ledger, Config, NotAdmin } // AS-EGRESS-001..016
```

Invariants: Offline mode on by default; proxies only from `settings.egress.proxy` (credentials from the secrets store, `egress.proxy.username` / `egress.proxy.password`), env proxies ignored (`no_proxy()` on every client); every DNS answer outside the public unicast ranges (loopback, RFC 1918, CGNAT, link-local, ULA, documentation, mapped or NAT64-embedded private v4) refuses the request before connecting; redirects are followed by the broker, one hop at a time, each hop checked against the purpose's allowlist and resolved again; every request and every refusal is ledgered with the payload hash, never the payload, URL path or header values; a ledger write failure stops the broker. The daemon implements `LedgerSink` on `DbWriter::append_egress_ledger` (its own HMAC chain under the audit key) and `AdminAudit` on the audit log.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-fs`. P2-11 needed nothing more: the proxy credentials are passed in by the daemon, and the ledger and audit are traits. External: `reqwest` (rustls, ring, no default features), `rustls`, `rustls-platform-verifier`, `webpki-root-certs`, `sha2`, `tokio-util`. `test-network` (single test CA, pinned addresses) refuses to compile in a release build.

Routes (admin): `GET /v1/egress/status`, `POST /v1/egress/offline {on}` (off also clears the kill switch), `POST /v1/egress/panic-stop`, `GET /v1/egress/ledger`. The tray shows the network state and has "Stop all network activity".

Model downloads (`aftersight-models::BrokerTransport`) and the updater (`POST /v1/update/manifest` and `/v1/update/package`, which the desktop app's `update.rs` calls and then verifies with the plugin) go through the broker since P2-11.

Dependencies forbidden: `aftersight-models` and everything above it. It is the only crate allowed an HTTP client (`scripts/ci/single-egress.sh`).

#### aftersight-capture-windows

Responsibility: `ScreenSource`, `TextSource`, `OcrEngine` and `TriggerSource` on Windows: Windows.Graphics.Capture (per-window default), UI Automation, Windows.Media.Ocr, WinEvent hooks ([ADR 0044](adr/0044-windows-capture-api.md)). Built by P2-06. Empty off Windows.

```rust
struct WgcScreenSource;        // impl ScreenSource; window | monitor mode; FrameSkipped { ExcludedVisible }
struct UiaTextSource;          // impl TextSource; never reads IsPassword elements; browser URL from data file
struct WinOcrEngine;           // impl OcrEngine; Degraded(NoOcrLanguage)
struct WinEventTriggers;       // impl TriggerSource; no keyboard hook, no raw input
fn set_exclude_from_capture(hwnd: Hwnd);   // WDA_EXCLUDEFROMCAPTURE for our own windows
```

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-governor`, `aftersight-capture`, `aftersight-platform`. External: `windows`. Dev: as `aftersight-capture-macos`.

Dependencies forbidden: `aftersight-db`, `aftersight-api`, `aftersight-llm`, `aftersight-egress`, other OS backends, `aftersight-secrets`.

#### aftersight-capture-linux

Responsibility: the same traits on Linux: portal ScreenCast + PipeWire (Wayland), x11rb (X11), AT-SPI2, Tesseract, logind/ScreenSaver triggers ([ADR 0045](adr/0045-linux-capture-wayland-x11.md)). Built by P2-09. Empty off Linux.

```rust
enum LinuxBackend { Portal, X11 }          // platform.linux.capture_backend = auto | portal | x11
struct PortalScreenSource;                 // persistent restore token kept in aftersight-secrets via the daemon
struct X11ScreenSource;                    // focused window by default
struct AtspiTextSource;                    // never reads ROLE_PASSWORD_TEXT; Degraded(NoAx)
struct TesseractOcr;                       // traineddata via VerifiedModelPath (kind `ocr`)
struct LinuxTriggers;                      // PropertyNotify / AT-SPI focus; no /dev/input
```

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-governor`, `aftersight-capture`, `aftersight-platform`, `aftersight-models` (verified OCR data paths). External: `ashpd`, `pipewire`, `x11rb`, `atspi`/`zbus`, a Tesseract binding.

Dependencies forbidden: as `aftersight-capture-windows`. The restore token is handed in by the daemon; this crate never opens the secrets store.

#### aftersight-audio-windows

Responsibility: `AudioSource` and meeting signals on Windows: WASAPI microphone, process loopback for system audio, device-change notifications ([ADR 0044](adr/0044-windows-capture-api.md)). Built by P2-07. Empty off Windows.

```rust
struct WasapiMic;                 // impl AudioSource; RT callback copies into the SPSC ring only
struct ProcessLoopback;           // include (meeting app tree) | exclude (own tree); pauses while an excluded app renders
struct WinMeetingSignals;         // known exes/AUMIDs, mic in use by others
```

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-governor`, `aftersight-audio`, `aftersight-platform`. External: `windows`.

Dependencies forbidden: `aftersight-db`, `aftersight-api`, `aftersight-llm`, `aftersight-egress`, `aftersight-secrets`, other OS backends. Never endpoint loopback.

#### aftersight-audio-linux

Responsibility: `AudioSource` and meeting signals on PipeWire: default-source microphone, per-app output-node capture (never the sink monitor) ([ADR 0045](adr/0045-linux-capture-wayland-x11.md)). Built by P2-10. Empty off Linux.

```rust
struct PipeWireMic;               // default source; restart on default.audio.source change
struct PerAppCapture;             // links app output nodes except excluded apps and our own; RT-safe mixer
struct LinuxMeetingSignals;       // binaries/app ids, other input streams on the default source
```

Dependencies allowed and forbidden: as `aftersight-audio-windows`, with `pipewire` instead of `windows`.

#### aftersight-vision

Responsibility: image embeddings of stored, already-redacted screenshots; text-to-image queries; the background `VisionIndexer`; visual search and "find similar" ([ADR 0053](adr/0053-visual-search-model.md)). Built by P2-23.

```rust
trait ImageEmbedder: Send + Sync { fn embed(&self, img: &RgbImage) -> Result<Vec<f32>, VisionError>; fn model_id(&self) -> &str; fn dim(&self) -> usize; }
trait TextToImageEmbedder: Send + Sync { fn embed_query(&self, text: &str) -> Result<Vec<f32>, VisionError>; }
struct OnnxClip;                   // both towers; CoreML / DirectML EPs where available, CPU fallback
struct VisionIndexer;              // WorkClass::Vision, recent first, paused on battery, dedupe by perceptual hash, 1M cap
fn visual_search(q: VisualQuery) -> Result<Vec<FrameHit>, VisionError>;   // via aftersight-db's vector search
```

Invariants: never embeds raw capture buffers; vectors only in `image_vec` inside SQLCipher; no vector is returned by any API.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-crypto` (decrypt ASM1 in memory), `aftersight-models` (verified model paths), `aftersight-db`, `aftersight-governor`. External: `ort`, `image`.

Dependencies forbidden: `aftersight-capture` and `aftersight-audio` (siblings; it reads stored images only), `aftersight-embed` (sibling), OS backends, `aftersight-egress`, `aftersight-secrets`, `aftersight-llm`, `aftersight-api`.

#### aftersight-adapters

Responsibility: pure per-app extractors that turn a scrubbed snapshot into `FrameContext` (browser, editor, chat, email, terminal, meeting, doc), identical on every OS through an app-identity mapping file. Built by P2-20.

```rust
trait AppAdapter: Send + Sync {
    fn id(&self) -> &'static str;
    fn matches(&self, app: &AppIdentity, meta: &SnapshotMeta) -> bool;
    fn extract(&self, snap: &ScrubbedSnapshot) -> Option<FrameContext>;   // ≤ 2 ms; overruns skipped and counted
}
struct AppIdentity;      // unifies macOS bundle ids, Windows exe/AUMID, Linux desktop ids (adapters/apps.toml)
fn registry(settings: &AdapterSettings) -> Vec<Box<dyn AppAdapter>>;   // terminal_commands off by default
```

Invariants: no I/O, no clock, no network, no OS types; terminal command text is not extracted by default.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-scrub` (re-scrub fields), `aftersight-capture` (snapshot types). External: pure-Rust parsing only (`url`, `regex`, `serde`).

Dependencies forbidden: OS backends, `aftersight-db`, `aftersight-egress`, `aftersight-llm`, `aftersight-memory`, any I/O crate.

#### aftersight-memory

Responsibility: entities and mentions (local extraction and resolution), episodes, and the suggestion engine; defines the `Summarizer` trait that `aftersight-llm` implements ([ADR 0052](adr/0052-entity-extraction-local-only.md), [ADR 0054](adr/0054-suggestions-never-act.md)). Built by P2-21 (entities), P2-22 (episodes, suggestions).

```rust
trait Summarizer: Send + Sync {                 // implemented in aftersight-llm (local only in Phase 2); wired by the daemon
    fn summarize(&self, episode: &EpisodeInput, cancel: CancellationToken) -> BoxFuture<'_, Result<String, SummaryError>>;
}
struct EntityExtractor;      // deterministic + local NER (kind `ner`); never [REDACTED:*]; no enrichment
struct Resolver;             // normalize, aliases, fuzzy within kind; user rules (merge, split, hide, never-track) win
struct EpisodeBuilder;       // idle > 10 min, meetings, sustained project change; finalized within 2 min
struct SuggestionEngine;     // off by default; rules with citations; caps, quiet hours, expiry
enum SuggestionAction { Open, Dismiss, Snooze, NotUseful }   // nothing else, by type
```

Invariants: everything derived and rebuildable; person entities obey `memory.people_entities`, block rules and scopes; OS notifications generic only.

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-scrub`, `aftersight-models` (NER model), `aftersight-db`, `aftersight-governor`, `aftersight-embed` (optional similarity), `aftersight-adapters`. External: `ort` (NER), `strsim`, `unicode-normalization`.

Dependencies forbidden: `aftersight-llm` (summaries go through `Summarizer`; also forbidden by rank), OS backends, `aftersight-egress`, `aftersight-secrets`, `aftersight-lens`, `aftersight-api`.

#### aftersight-lens

Responsibility: the lens host: wasmtime engine and limits, the WIT world `aftersight:lens@0.1.0`, package verification, the capability broker, per-lens encrypted storage, run accounting ([ADR 0050](adr/0050-lens-runtime-wasmtime-wit.md), [ADR 0051](adr/0051-lens-signing-and-capabilities.md)). Built by P2-15 (host), P2-16 (packages), P2-17 (host API), P2-19 (red-team harness).

```rust
struct LensHost;            // Engine: pooling allocator, epoch 10 ms, fuel; ResourceLimiter 64 MB; 5 s / 30 s wall
impl LensHost {
    fn install(&self, pkg: &[u8], consent: CapabilityGrant) -> Result<LensId, LensError>;   // verify sig + imports vs caps
    fn update(&self, pkg: &[u8]) -> Result<UpdateOutcome, LensError>;                       // NeedsReconsent { diff }
    async fn invoke(&self, id: LensId, event: LensEvent) -> Result<RunSummary, LensError>;
    fn uninstall(&self, id: LensId) -> Result<(), LensError>;                               // crypto-shred lens key
}
enum Capability { ReadScreen, ReadAudio, ReadMemory, ReadPeople, Storage, Suggest, Schedule(Cadence),
                  Egress(Hostname), LlmLocal, /* reserved, always refused: */ Act(String) }
trait LensData;             // host-side data access the daemon implements over the read pool, scope-checked
trait LensEgress;           // implemented by the daemon over the outbound pipeline + broker
```

As built (P2-15): `LensEngine` (wasmtime 52.0.1, Cranelift, pooling allocator, fuel, epoch ticks every 10 ms only while a lens runs; a linker holding the `aftersight:lens` imports and `wasi:random/random` only), `ComponentCache` (ASM1 entries under the lens key, keyed by lens id + wasm SHA-256 + engine compatibility), `LensRuntime::run(&LoadedLens, LensEvent) -> RunReport` (rate limit, one run per lens, `WorkClass::Lens` permit, `MlPool::Lens`, a fresh `Store` with a `ResourceLimiter`, a `lens_runs` row through `RunRecorder`/`DbRunRecorder`, quarantine after five failures), `Capability`/`GrantedCaps` (`act:*` parse and are always refused), and `LensServices`, the trait the daemon implements in P2-17 (every method defaults to `unavailable`). The WIT lives in `lenses/wit/`. The daemon does not wire the host yet.

Invariants: no WASI filesystem, sockets, environment, arguments, stdio, exit or clocks: an import name outside `ALLOWED_IMPORTS` or an item the linker lacks fails at load; data in and out is untrusted; run records hold fixed codes, never lens text; `#![deny(unsafe_code)]` with one audited `unsafe` call (`Component::deserialize` of an authenticated cache entry, `cache.rs`; `scripts/check-headers.sh` enforces it).

Dependencies allowed: `aftersight-core`, `aftersight-config`, `aftersight-crypto` (per-lens keys, encrypted cache), `aftersight-scrub` (re-scrub outputs, payload builder), `aftersight-db` (lens tables), `aftersight-governor`, `aftersight-memory` and `aftersight-llm` types (queries, `llm:local`). External: `wasmtime` (pinned `=52.0.1`, no WASI crate: `wasi:random` is implemented in the crate over `getrandom`), `ed25519-dalek`, `tar` (hardened reader).

Dependencies forbidden: `aftersight-capture`, `aftersight-audio`, `aftersight-platform`, every OS backend, `aftersight-egress` directly (egress through the `LensEgress` trait the daemon wires), `aftersight-secrets`, `aftersight-api`.

#### Phase 2 changes to Phase 0/1 crates

- **aftersight-llm** (P2-01, P2-13, P2-22): features `cloud-providers` (default; holds the `cloud` module, empty until P2-13) and `local-only`; both together is `compile_error!("local-only and cloud-providers are mutually exclusive")`. `aftersight-api` depends on it without default features; the daemon's `cloud-providers`/`local-only` features pick the flavor ([ADR 0055](adr/0055-local-only-build-flavor.md)). P2-13 adds `AnthropicProvider`, `OpenAiProvider`, `OpenAiCompatProvider` whose only input is an approved `OutboundPayload` (no DB access, no tools). P2-22 implements `aftersight_memory::Summarizer` with the local engine. It may then depend on `aftersight-memory` (types) and `aftersight-egress` (through a trait wired by the daemon); the ban on `aftersight-secrets` is lifted only for provider keys in P2-13.
- **aftersight-scrub** (P2-12): `OutboundPayloadBuilder`, `OutboundScrubber`, `Pseudonymizer`.
- **aftersight-crypto** (P2-03): `KeyClass::LensRoot`, `Lens(LensId)`, `Pseudonym`; `PolicyRoot` reserved; keystore access moved to `aftersight-platform` (P2-04): `load_master`, `load_or_create_master`, `begin_rotation` and `keystore_error` wrap a `&dyn KeyStore`; the Keychain code and `InMemoryStore` left this crate (tests use `aftersight_platform::testing`).
- **aftersight-config** (P2-03): schema 3 sections; stricter-only overrides for the new privacy settings.
- **aftersight-db** (P2-03, P2-23, P2-24, P2-29): migrations 0004/0005, read queries, lifecycle for every new table.
- **aftersight-models** (P2-11, P2-21, P2-23, P2-09): downloads through the broker; model kinds `ner`, `image_embed`, `ocr`.
- **aftersight-api** (P2-05, P2-24, P2-26): named-pipe transport on Windows via `IpcTransport`; scopes `read_memory`, `chat_cloud`; memory, visual, egress, cloud, preview, grant and lens routes; MCP v3.
- **aftersight-daemon** (P2-25): start order platform checks → keys → DB → egress → model verification → governor → screen → audio → adapters → indexers → memory → suggestions → lenses → LLM providers → API; a Phase 2 failure never stops screen capture.

## Desktop app and TypeScript client

`apps/desktop` is Tauri 2 with React 18, TypeScript (strict), Vite, Tailwind, Radix UI primitives, and Zustand, built with bun. `src-tauri` is its own Cargo workspace and follows the CLI's dependency rule: `aftersight-core` and `aftersight-api` only.

- The webview loads no remote URLs. The CSP has `script-src 'self'` and `style-src 'self'`, with no `unsafe-inline` or `unsafe-eval`.
- The webview reaches the daemon only through the app's 20 commands. They are declared in the app manifest and granted by `capabilities/main.json`, with event listen and unlisten. No shell, fs, http, process, or global-shortcut plugin permission is granted.
- Each command validates its input in Rust, then calls the daemon over the Unix socket with the `desktop.admin` bearer. The bearer is fetched from `POST /v1/session` and held in Rust memory only. The webview never sees it or the master key, and the app never opens the secrets store or the keychain.
- Frame images use `aftersight-frame://localhost/<id>`, a Rust protocol handler that checks the id format, asks the daemon to decrypt that one frame, and sets `Cache-Control: no-store`.
- External links are named, not passed as URLs.
- Release builds have no devtools and no context menu.
- Captured text is rendered as text nodes; a lint rule forbids HTML sinks.

The app registers `aftersightd` as a login item with `SMAppService` from the plist in its bundle (`KeepAlive`, `ThrottleInterval` 30), so recording continues after the app quits. The menu-bar icon shows Recording, Paused, Degraded, or Faulted with a reason, and offers Pause 15 min, Pause 1 h, Resume, Forget last 15 min (with a confirmation), Open, and Quit. The global pause shortcut is the daemon setting `ui.pause_shortcut`, ⌥⌘P by default.

First-run onboarding:

1. Start the service.
2. Explain what is and is never captured.
3. Choose excluded apps, prefilled with the defaults.
4. Explain, request, and verify Screen Recording, then Accessibility. Both prompts run in the daemon.
5. Run one test capture, and show its image and its scrubbed text.
6. Turn continuous capture on.

See [ADR 0018](adr/0018-desktop-app.md).

`packages/client-ts` is a Node and Bun client for the CLI's scripts, the MCP server, tests, and external tools. The webview does not use it: it talks to Rust over Tauri IPC and never holds a token. Types are generated from the committed `openapi.json` with openapi-typescript. The client requires a token at construction, sends it only in `Authorization`, and redacts it from `inspect`, `JSON.stringify`, and errors. It speaks HTTP over the Unix socket or `127.0.0.1`, maps each `AS-API-*` code to a typed error class, and treats response bodies as untrusted data. CI fails when the generated types differ from `openapi.json`.

## Phase boundaries

Phase 2 (in progress) adds Windows and Linux, the egress firewall, opt-in redact-first cloud providers, lenses, structured memory, per-app adapters, visual search and suggestions; see the Phase 2 crates above. It leaves seams for Phase 3 (sync, team spaces and enterprise policy, a lens marketplace, cloud vision, acting lenses) without implementing them.

Phase 1 builds audio, semantic search, and local chat on the Phase 0 seams. It does not implement Windows and Linux capture, the WASM plugin ("lens") runtime and egress firewall, cloud LLM or STT providers, structured memory, visual (CLIP-style) image search (Phase 2), or end-to-end-encrypted sync and team features (Phase 3). It leaves seams for them: `AudioSource` and `ScreenSource` traits with no macOS types, an `LlmProvider` trait whose cloud slot is compiled out, and reserved `SyncRoot` and `Lens` key classes. Those seams are not implementations.

Clean-room rule: see [ADR 0001](adr/0001-license.md). No code is copied from source-available screen-memory projects.
