# ADR 0022: Speech-to-text runs on the device: whisper.cpp by default, Parakeet optional

## Status

Accepted (Phase 1). Plan number: "ADR 0012".

## Context

Transcripts are what make audio searchable, and they are as sensitive as the audio: they contain other people's words, spoken card numbers and codes, and health or legal conversations. A cloud STT service would send all of that off the machine, which breaks the Phase 1 rule that no captured data leaves the device ([ADR 0023](0023-no-cloud-in-phase1.md)). The engine has to run on an M1/M2 MacBook Air within the [performance budget](../PERF_BUDGET.md#phase-1): real-time factor under 0.3 and a transcript available p95 under 20 s after speech ends, while screen capture keeps its own budget.

## Decision

1. **Default engine: whisper.cpp** through `whisper-rs`, with the Metal backend on Apple Silicon. Default model `whisper-small` (multilingual); `base.en`, `small.en`, and `large-v3-turbo` (quantized) are selectable. whisper.cpp is MIT-licensed, mature, multilingual, has word timestamps, and runs on Metal without a Python runtime.
2. **Optional engine: NVIDIA Parakeet TDT 0.6B** via ONNX Runtime (sherpa-onnx-compatible export), behind the same `SttEngine` trait. It is faster for English. It is never the default and never installed automatically. If the setting names Parakeet and its model is missing or fails verification, the worker falls back to Whisper and reports the reason in `HealthReport`. There is no fallback to any network engine.
3. Every model is loaded only through `VerifiedModelPath` from `aftersight-models` ([ADR 0025](0025-model-supply-chain.md)).
4. Decoding settings: language auto or fixed, no translation, temperature fallback, token timestamps on, `suppress_blank`, and an **empty initial prompt**. Captured text is never used to seed a prompt, because a seed is an injection channel and a leak channel between chunks.
5. Hallucination guards: drop segments with `no_speech_prob > 0.6` and `avg_logprob < -1.0`; drop known silence hallucinations when VAD found under 300 ms of speech in the window; dedupe the 500 ms chunk overlap by timestamp and text similarity.
6. STT runs in a background worker under `aftersight-governor` (one worker by default), with a deadline of 4× the chunk duration. A timeout leaves the chunk `transcribe_pending` for backfill. Audio capture never waits for STT.
7. The model stays warm while audio is enabled and is unloaded after 10 minutes without speech, to meet the "models unloaded" memory budget.
8. Every transcript segment is scrubbed before persistence, with an added spoken-secret detector set ([ADR 0006](0006-scrub-before-persist.md)).

## Consequences

- No transcript, audio, or intermediate result ever crosses the network. The STT tests run under `sandbox-exec` with network denied to prove it.
- Accuracy is bounded by what fits on a laptop. `whisper-small` targets ≤ 8% WER on a LibriSpeech test-clean subset; harder audio (accents, crosstalk, poor mics) will be worse than large cloud models.
- Two engines mean two native dependencies (whisper.cpp and ONNX Runtime) and two FFI surfaces, both isolated in the `ffi` module of `aftersight-audio`.
- Thermal pressure switches STT to the smallest installed model ([PERF_BUDGET.md](../PERF_BUDGET.md#phase-1)), so quality drops under load instead of capture.

## Alternatives

- Cloud STT (OpenAI, Deepgram, AssemblyAI, Apple server-side). Rejected: content leaves the device ([ADR 0023](0023-no-cloud-in-phase1.md)).
- Apple `SFSpeechRecognizer` / `SpeechAnalyzer`. Not chosen as default: on-device mode is not guaranteed for every locale and OS version, the model and its updates are not pinned or hash-verifiable by us, and there is no Windows/Linux path for Phase 2. May be revisited as an optional engine behind the trait.
- Parakeet as default. Rejected for now: English-centric, and a larger ONNX dependency for the default path.
- faster-whisper / CTranslate2. Rejected: Python runtime or a heavier C++ dependency without a Metal advantage over whisper.cpp.
