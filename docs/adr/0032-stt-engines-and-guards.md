# ADR 0032: Speech-to-text engines, guards, and transcript storage

## Status

Accepted (Phase 1, Prompt 09). Implements [ADR 0022](0022-stt-engine-choice.md).

## Context

[ADR 0022](0022-stt-engine-choice.md) chose whisper.cpp as the default engine and Parakeet as an optional one, both on the device. Prompt 09 had to settle:
- how each engine is built and run;
- how a missing Parakeet model falls back;
- how hallucinations and the 500 ms chunk overlap are handled;
- how spoken secrets are caught;
- how transcripts and the backfill state are stored.

## Decision

### Whisper

- **Bindings.** `whisper-rs` 0.16, through its safe API only, so `aftersight-audio` still has no `unsafe` of its own.
- **Build.** whisper.cpp and ggml are built from the source bundled in `whisper-rs-sys`, with Metal on macOS.
- **No native CPU target.** `.cargo/config.toml` sets `GGML_NATIVE=OFF`. ggml otherwise compiles with `-mcpu=native`, and a release built on a newer chip could crash on an M1.
- **Decoding settings.** Built once per loaded model as a template:
  - greedy search, best of 5;
  - temperature 0, falling back in 0.2 steps (entropy threshold 2.4, log-probability threshold −1.0, no-speech threshold 0.6);
  - token timestamps on, and blank and non-speech tokens suppressed;
  - language fixed or detected, never translated;
  - no initial prompt and `no_context`, so nothing from an earlier chunk reaches the decoder.
- **Deadline.** The template's one abort callback reads a shared deadline, so the 4× deadline stops whisper.cpp mid-decode. One inference runs per loaded model at a time. Building the template once avoids `whisper-rs` leaking one boxed closure per call.
- **Logging.** whisper.cpp and ggml logging is routed into `whisper-rs`, which drops it, so the native code prints nothing.
- **Abort callback type (a `whisper-rs` 0.16.0 bug).** `set_abort_callback_safe` stores the closure as `Box<Box<dyn FnMut() -> bool>>`, but its C trampoline casts the pointer to the closure's own type `F`.
  - With a closure that captures anything, the callback reads, and writes, memory that is not the closure.
  - Seen as whisper.cpp failing at random with status −6 (encoder) or −8 (decoder). Those are its "aborted" returns, and it logs nothing for them. It happened on about one run in four over 100 clips on `large-v3-turbo`, more often next to the CoreML VAD, and once with a SIGABRT.
  - A probe with `|| false` never failed, because a closure that captures nothing reads nothing.

  The engine passes the closure already boxed as `Box<dyn FnMut() -> bool>`, so the stored value has exactly type `F` and the cast is right. There is still no `unsafe` of our own. After the fix: 400 `large-v3-turbo` transcriptions and the real-engine tests, with no failure.
  - `stt_real_tests::the_abort_callback_reads_the_real_deadline` fails with the plain closure and passes with the fix: whisper.cpp must be stopped by this engine's own deadline flag.
  - The bug is still on upstream `master` (checked 2026-12-14, at `129b982`). An issue and a fix with regression tests are ready to file in [docs/upstream/whisper-rs-abort-callback](../upstream/whisper-rs-abort-callback/README.md). The pre-boxed closure stays correct after that fix, so no change is needed here when it lands. An upgrade must keep that test.
- **Retries.** A failed `whisper_full` is retried twice, each time on a fresh state, within the deadline. After that, the chunk returns to `transcribe_pending` for the backfill. Only the status code is logged. No failure is known since the fix; the retry is a cheap guard.

### Parakeet

- **Model.** The manifest's sherpa-onnx int8 export of Parakeet TDT 0.6B v3 (encoder, decoder, joiner, `tokens.txt`). It runs on the ONNX Runtime from [ADR 0031](0031-vad-runtime-and-opus-storage.md), with the CPU provider, because the int8 graphs target it. The Phase 1 decision of [ADR 0031](0031-vad-runtime-and-opus-storage.md) stands: no second ONNX Runtime and no sherpa-onnx library.
- **Front end.** `mel` reimplements NeMo's front end:
  - pre-emphasis 0.97;
  - a centred, zero-padded 512-point STFT with a 400-sample Hann window and a 160-sample hop;
  - power spectrum, 128 Slaney mel filters from 0 to 8 kHz, and natural log with a 2⁻²⁴ guard;
  - each mel bin normalized over the chunk.
- **Decoding.** TDT greedy search as in sherpa-onnx: at most 5 symbols per frame, and a blank with duration 0 advances one frame.
- **Segments.** Split at sentence punctuation, at pauses over 800 ms, or after 15 s.
- **Checks at load.** The graph input names and the encoder metadata (vocabulary size, feature size, subsampling factor) are checked, and the token list must match the vocabulary.
- **Deadline.** Checked before the encoder and at every decoding step. One encoder run, bounded by the 30 s chunk, is not interruptible.

### Both engines

- **Model memory.** A `WarmSlot` loads the model on first use or `warm()` (when the workers start). It unloads after 10 minutes without use (`idle()`, which idle workers call) and on `release()` (when the workers stop, meaning audio is off). An inference in flight keeps its own reference.
- **Engine choice.** `select_stt` picks the engine from `audio.stt_engine`:
  - **Parakeet.** It opens the Parakeet model through `ModelStore::open`, which re-verifies every file. If the model is not installed, or fails verification or setup, Whisper runs instead with `SttFallback::ParakeetNotInstalled` or `ParakeetUnusable`. That reason surfaces as `HealthReason::SttFallback` (`stt_fallback` on the wire).
  - **Whisper.** It runs `audio.stt_model` when that names a Whisper model, and `whisper-small` otherwise.
  - **No model.** Without an installed Whisper model there is no engine and chunks wait in `transcribe_pending`. There is no network engine to fall back to.

### Guards, in this order

1. **Low confidence.** A segment is dropped when `no_speech_prob > 0.6` and `avg_logprob < −1.0`.
2. **Non-speech.** Text that is only a bracketed, parenthesised or starred tag, or has no letters or digits (`[BLANK_AUDIO]`, `(music)`, `♪`), is dropped.
3. **Stock phrases.** Known silence hallucinations are dropped when the VAD heard under 300 ms of speech inside the segment's window.
   - Phrases matched anywhere in the segment: "thank you for watching", "subtitles by", "please subscribe", and others.
   - Phrases matched only as the whole segment: "Thank you.", "you", "bye", and others.
   - The VAD spans travel with the chunk (`AudioChunk16k.speech_spans`) and are stored as `audio_chunks.vad_spans` (u32 pairs, timing only), so the backfill applies the same rule.
4. **Scrubbing.** `aftersight_scrub::scrub_spoken` runs at the configured level (below).
5. **Overlap dedupe.** Each device keeps the last 24 scrubbed words of its last stored transcript. In the next chunk, segments starting inside the overlap (plus 1 s of slack) are checked:
   - Leading words that equal the tail's last words are removed: two or more words, or one word if that is the whole segment.
   - The match may skip up to two words at the very end of the tail, because a cut mid-speech clips the last word: the real-engine test heard "from the beta" as "from the base." before the cut, and "from the beta testers" after it. Past skipped words at least two words must match. The clipped word stays in the earlier chunk's stored text.
   - A segment inside the overlap whose words are at least 60% found in the tail is dropped.

### Spoken secrets

`SpokenDetector` runs only for transcripts, through `scrub_spoken`.

- **Number runs.** Two or more number tokens are read as one digit string, with spaces, commas, hyphens and periods allowed between them. Tokens are digit words ("oh", "double four"), teens, tens with their unit ("forty-one"), or numerals. The run is then labelled:

  | Digits | Context | Label |
  |---|---|---|
  | 13–19, Luhn-valid (any 13–19 at strict) | — | `CREDITCARD` |
  | 3 or more | after a password cue in the same sentence | `PASSWORD` |
  | 4–8 | after a code cue | `OTPCODE` |
  | 9 | after an SSN cue | `SSN` |
  | 10–12 | — | `PHONE` |
  | 6 or more, none of the above | — | `NUMBER` (new) |

- **Said passwords.** "password is X" (and passphrase, passcode, or "was") redacts the words after the cue up to the end of the sentence, at most 8.
- **Said codes.** "code is X" redacts code-like tokens if one of them is a digit.
- **Spelled-out emails.** A local part, "at", and a domain joined by "dot" or `.` that ends in a known TLD.

Redaction markers are never tokenized, so a second pass cannot treat one as a new value. The cost of a false positive is a redacted word in a transcript; a missed secret is stored. So the detectors lean toward over-redacting.

### Storage

- **Migration 0005.** Adds `audio_chunks.transcribe_state` (`queued`, `pending`, `done`) and `vad_spans`.
  - A new chunk is `queued`.
  - Chunks from before the migration start as `pending`.
  - `DbAudioStore::requeue_after_restart` turns a previous run's `queued` chunks back into `pending`.
- **`InsertTranscript`.** One transaction marks the chunk `done` and inserts every segment and its `transcript_fts` row. It refuses a chunk that is unknown or already done, so a transcript is never stored twice.
- **Backfill.** `ClaimPendingAudio` claims the oldest pending chunk by setting it back to `queued`, so a second worker cannot take it too.
- **Engines.** The store accepts only the `whisper` and `parakeet` engine names.
- **Worker pool.** `PipelineConfig.stt_workers` threads (default 1) each transcribe one chunk at a time with a deadline of 4× the chunk length. Timeouts are counted (`AudioStats.stt_timeouts`), and failed and timed-out chunks go back to `transcribe_pending`. Prompt 14 moves the pool under `aftersight-governor`.

### Evals

`evals/stt` contains:
- a 100-utterance subset of LibriSpeech test-clean (CC BY 4.0), its FLAC hashes pinned in `librispeech_subset.json`;
- 20 two-speaker meeting dialogues written for the eval, spoken locally by two macOS voices.

WER and RTF per model are in [PERF_BUDGET.md](../PERF_BUDGET.md#stt-eval-results).

## Consequences

- **Parakeet front end.** It is our code. It is checked by the eval (WER), not against NeMo's Python, which the eval does not install.
- **Language.** Parakeet detects the language itself (25 European languages); `audio.language` applies to Whisper only.
- **Dedupe after a restart.** The dedupe keeps its tail in memory per device. A chunk transcribed by the backfill long after its neighbour is not deduped against it, so a few overlap words may be stored twice.
- **Over-redaction.** Spoken-number detection redacts some harmless numbers, such as a long reference number read aloud. `NUMBER` is a new label; the desktop's redaction chip explains it.
- **Licence exception.** `deny.toml` carries an Unlicense exception for the two `whisper-rs` crates.

## Alternatives

- **`sherpa-onnx` bindings for Parakeet.** Rejected: a second native build with its own ONNX Runtime, and more supply-chain surface, to save about 400 lines of front end and decoder.
- **Building a new `FullParams` per chunk.** Rejected: `whisper-rs` never frees the abort closure it boxes, so each chunk would leak memory.
- **A Rust FFT crate.** Rejected: a 512-point radix-2 FFT is about 40 lines and is tested against a direct DFT.
