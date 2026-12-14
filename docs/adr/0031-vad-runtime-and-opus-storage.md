# ADR 0031: Silero VAD on a prebuilt ONNX Runtime; speech stored as Ogg/Opus with bundled libopus

## Status

Accepted (Phase 1, Prompt 08).

## Context

Prompt 08 adds voice activity detection and audio persistence. This needs:
- an ONNX runtime for Silero VAD;
- an Opus encoder;
- an Ogg muxer;
- storage that matches the Phase 1 plan: one-hour audio segments with their own keys, `InsertAudioChunk` on the writer, an orphan sweep, and a single `AudioGate`.

Two of these are native libraries, and how we obtain them is a supply-chain decision.

## Decision

### ONNX Runtime: `ort` 2.0.0-rc.15 with its prebuilt download

**What we use.**
- `ort = "=2.0.0-rc.15"`, with `default-features = false` and the features `std`, `download-binaries` and `tls-native`.
- On macOS only, the `coreml` feature is added as well.

**Where the binaries come from.**
- The build script of `ort-sys` downloads **pyke's builds of ONNX Runtime 1.31.0** from `cdn.pyke.io`. These are not Microsoft's release binaries.
- The library is linked statically into our binary.
- The download URL and its SHA-256 are pinned in `ort-sys`'s `build/download/dist.tsv`. That file ships inside the crate, and `Cargo.lock` pins the crate's own checksum. The archive is verified while it is read.
- Targets used:
  - macOS: `aarch64-apple-darwin+coreml`.
  - Linux CI: `x86_64-unknown-linux-gnu`, the CPU-only build. Its feature set has to match exactly, which is why `coreml` is enabled only for macOS.

**Why `tls-native`.** It uses Security.framework on macOS. `tls-rustls` would pull in `aws-lc-sys`, another large C build.

**Alternatives.**

| Option | Why not |
|---|---|
| Building ONNX Runtime from source | An hour-long cmake and Python toolchain on every clean CI run |
| `ort-tract` (pure Rust) | Incomplete operator coverage for recurrent models |
| `load-dynamic` | A separate dylib to sign, ship and find at run time |

The user chose the prebuilt download.

**Risks we accept.**
- We trust pyke's build pipeline in addition to Microsoft's sources.
- A clean build needs network access to `cdn.pyke.io`.
- The crate is a release candidate, so it is pinned with `=`.

**Revisit when** `ort` 2.0 is released, or if pyke's distribution changes.

**Execution providers.**
- On macOS, `CoreML` is offered first.
- ORT's provider dispatch fails silently by default, so a graph or operator that CoreML cannot take runs on the CPU. No code path depends on CoreML being available.
- Measured on the evals: 0.3% of real time, with no inference failures.
- **One environment per process.** ONNX Runtime allows one, and `ort` refuses to build another even after the first is dropped. All models share a process-wide environment, created on first load, so a model can be reloaded. Testing Prompt 08 found this: two loads in one process failed.

### Silero VAD

- **Model.** `silero-vad` v6.2.3 from the signed manifest, opened only from a `VerifiedModelPath` whose kind is `vad`. Any other kind is refused. The loader also checks that the graph's inputs are exactly `input`, `state` and `sr`.
- **Session.** One session per model, behind a mutex. Each `SileroVad` (one per device) keeps its own `[2, 1, 128]` recurrent state and its own 64-sample context.
- **Frames.** The pipeline gives 30 ms frames (480 samples) from the capture thread, after the resampler, never from the device callback. Silero takes 512-sample windows, so frames are buffered into windows. A frame's verdict is the speech state after the windows it completed.
- **Decision rule.** Speech starts at `threshold` and ends after `hangover_ms` below `negative_threshold`.
- **Defaults.** Threshold 0.5, negative threshold 0.35, hangover 200 ms. They were chosen from the `evals/vad` sweep; see `evals/vad/README.md`.
  - Overall: precision 0.892, recall 0.971.
  - Speech frames on music, keyboard and noise: 0%.
- **Failures.** A window whose inference fails counts as no speech: audio is dropped rather than kept. Failures are counted in `SileroModel::failures`.

### Opus: `opus` 0.4 with bundled libopus (built with cmake)

**Library.** `opus` 0.4 uses `opusic-sys` 0.7, which builds the libopus source it bundles with cmake.
- We rejected system libopus, because it would make every build depend on Homebrew or pkg-config.
- We rejected `audiopus`, which bundles an older libopus.
- Consequence: CI and release builds need `cmake`. The runner images ship it, and the workflows check for it in a "Native build tools" step.

**Encoding settings.** 16 kHz mono, 24 kbps VBR, 20 ms frames.
- The application is **`Audio`** (CELT), not `Voip` (SILK). SILK keeps how speech sounds, not its waveform, so it is far worse by waveform SNR.
- The encoder gets the `Voice` signal hint.

Waveform SNR at 24 kbps, measured on 90 s of each `evals/vad` fixture:

| Fixture | `Voip` | `Audio` | `Audio` + voice hint | `Audio` at 32 kbps (reference only) |
|---|---|---|---|---|
| Clean speech | 9.9 dB | 22.3 dB | 22.6 dB | 25.3 dB |
| Speech + music | 9.0 dB | 16.4 dB | 20.9 dB | 19.4 dB |
| Speech + pink noise at 10 dB SNR | 5.3 dB | 14.1 dB | 14.1 dB | 15.1 dB |

The restricted low-delay mode (CELT only) and the `Music` hint both scored lower, at 13–17 dB.

**The limit at 24 kbps.** Opus reproduces a noise or music bed by its spectrum, not its waveform. So the "SNR > 20 dB versus the fixture" check of Testing Prompt 08 holds for clean speech: 22.7 dB overall across the ten-minute run's chunks. It cannot hold for noisy mixes at the bitrate this plan fixes; even 32 kbps reaches only 15.1 dB there. Waveform SNR is the wrong measure of what such chunks sound like, and transcription quality is judged in Prompt 09's evals.

**Decision (confirmed by the maintainer, 2026-12-14).** The Testing Prompt 08 check stays as built:
- clean speech must decode above 20 dB overall;
- every chunk of every fixture must beat the floor set by the wrong-comparison control (the fixture shifted by 10 ms, at most −1.8 dB);
- the speech + music and speech + noise mixes are measured and reported, not held to 20 dB.

The bitrate stays at 24 kbps, inside the 12 MB per hour budget.

**Size.** An hour of continuous fixture speech, sealed, came to 11.08 MB (24.6 kbit/s), under the 12 MB budget.

### Ogg: `ogg` 0.9 (pure Rust), RFC 7845 framing

The stream is laid out as follows:
- `OpusHead` (version 1, mono, mapping family 0, input rate 16 kHz). Its pre-skip is the encoder's lookahead × 3, in 48 kHz units.
- `OpusTags`, with the vendor string `aftersight` and no comments.
- Audio packets, 50 per page.
- The last granule is `pre_skip + samples × 3`. This trims the zero padding that flushes the lookahead, so decoding returns exactly the samples that were encoded.

The decoder:
- accepts only this layout (mono `OpusHead`, `OpusTags`, a final end-of-stream page);
- caps packet size and total length.

**Plaintext buffers.** The plaintext Ogg stream is built in a `PooledBuffer` and encrypted straight from memory. The buffer is zeroed (including its spare capacity) before it returns to the pool. No plaintext audio reaches the disk.

### Storage

**Audio segments.**
- One-hour buckets in `audio_segments`. Each has its own segment key, wrapped under `KeyClass::AudioRoot` (`WriterSecrets.audio_root`) with the audio-specific AAD.
- They are independent of screen `segments`, so audio can be shredded on its own, shorter schedule (Prompt 29).
- The ASM1 key id is the segment id (big-endian) followed by the byte `a`, so it never equals the key id of the screen segment with the same number.

**Chunk files.**
- Path: `media/audio/<yyyy>/<mm>/<dd>/<segment_id>/<chunk_id>.asm`. The date is the chunk's UTC start date.
- Format: ASM1 v2 with `content_type = opus`, written atomically at mode `0600`, in `0700` directories.
- Chunk id: `start_ts << 10 | seq`, strictly increasing in the process. The store never writes over an existing file: if an id repeats (a clock step back, or two stores on one writer), it takes the next id.

**Writer commands.**
- `UpsertAudioDevice` stores the SHA-256 of the OS device uid and a generic label ("Microphone" or "System audio"), never the device's own name. `AudioDeviceId` is now the full 32-byte digest, to match the 64-character `uid_hash` column.
- `OpenAudioSegment` opens (or creates) the hour's key for writing.
- `OpenAudioChunk` opens a stored chunk's key and path for playback and the backfill. It never creates anything and refuses shredded segments.
- `InsertAudioChunk` is batched with frames: one transaction, one savepoint per row.

**Failures and leftovers.**
- When the row cannot be written, the store deletes the file.
- `media_paths()` now includes `audio_chunks`, so the startup orphan sweep removes audio files without a row and keeps those with one.

**Playback.**
- `decrypt_audio_stream(writer, media_dir, chunk)` is async for the API. It returns a reader of Ogg/Opus bytes, each ASM1 chunk authenticated before its bytes are returned.
- `DbAudioStore::decrypt_audio_stream` is the blocking form.
- Paths are checked to stay inside the media directory and are opened without following symlinks.

**Threads.** `DbAudioStore` blocks on the writer from the pipeline's threads. Called from inside an async runtime, it returns an error instead of blocking that runtime.

### One audio gate

`AudioGate` holds the policy the daemon sets: consent, mode, meeting, mute and exclusion. It reads pause and lock from `AudioSystemState` at every check. The default policy is closed.

**Order of checks.** No consent, paused, locked, muted, excluded, system audio in `mic_only`, no meeting in `meetings_only`.

**Counting.** Every drop is counted in `Metrics`, by reason, in milliseconds of audio: `audio_dropped_no_consent`, `_paused`, `_locked`, `_muted`, `_excluded`, `_mic_only` and `_no_meeting`.

**Where it is asked.**
1. In the capture stage, before resampling. Audio heard while the gate is closed is discarded and the open chunk is closed.
2. In the persist stage. A chunk cut before the gate closed is not written after it closed.
3. In the store, right before encryption. This closes the window between the persist stage's check and the write.

### Transcript state waits for Prompt 13

`mark_transcribe_pending` and `store_transcript` return `AudioError::Store` until Prompt 13 adds transcript storage. Since nothing can be marked pending yet, `next_pending` returns `None`.

## Consequences

- **New shipped crates.** `ort`, `ort-sys`, `ndarray` (with `matrixmultiply`, `num-complex`, `rawpointer`), `opus`, `opusic-sys`, `ogg` and `byteorder`.
- **New build-only crates.** `ureq`, `ureq-proto`, `native-tls`, `openssl` (Linux only), `lzma-rust2`, `hmac-sha256`, `der`, `pem-rfc7468`, `base64ct`, `utf8-zero`, `cmake` and `tempfile`.
- **Supply-chain bookkeeping.** All of the above are exempted in `cargo vet`; see `docs/SUPPLY_CHAIN.md`. `webpki-root-certs` (Mozilla's CA bundle, CDLA-Permissive-2.0) is allowed for that crate alone in `deny.toml`. Only ort-sys's build-time downloader uses it.
- **No new unsafe code in Aftersight.** Both bindings are safe wrappers, so the `ffi` module of `aftersight-audio` stays empty.
- **Clean builds** need `cmake` and network access to `cdn.pyke.io`.
