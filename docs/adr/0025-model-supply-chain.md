# ADR 0025: Model supply chain: signed manifest, pinned hashes, verified loads

## Status

Accepted (Phase 1). Plan number: "ADR 0015". Prompt 04 adds the chosen models and their licences to the table below.

## Context

Phase 1 loads several model files: Silero VAD (ONNX), whisper.cpp ggml weights, optionally Parakeet (ONNX), speaker segmentation and speaker-embedding models (ONNX), and a text-embedding model (ONNX + tokenizer). Model files are an attack surface:

- They are parsed by native code (ggml loaders, ONNX Runtime protobuf parsing, tokenizer JSON). Parser bugs in these loaders have been exploitable; a crafted file can be code execution inside the daemon, which holds the keys.
- Formats such as Python pickle can execute code by design. Phase 1 never loads them.
- A swapped model can also be a quiet integrity attack: a transcription or embedding model that drops or alters certain words.
- Downloads come from third-party hosts (Hugging Face, GitHub releases) that can be compromised or typo-squatted.

## Decision

1. `models/manifest.json` (committed) lists every allowed model: `id`, `kind`, `version`, HTTPS `url` from the upstream publisher only, `sha256`, `size_bytes`, SPDX `licence`, `min_ram_mb`, `notes`.
2. The manifest is signed with Ed25519 (`models/manifest.json.sig`). The public key is compiled into the binary (`model_manifest_pk`, not derived from the master key). The private key is a CI secret in the `release` environment and offline backup, separate from the updater key. Unsigned or badly signed manifests are refused.
3. `ModelStore::download` uses rustls (TLS 1.2+), refuses plain HTTP, refuses redirects to hosts outside the manifest host allowlist, ignores proxy environment variables, checks free disk (size + 2 GB), streams to a temp file, verifies size and SHA-256, then atomically renames into `data_dir/models/<id>/<version>/` with files `0444` and directories `0500`. Resume uses a Range request; the full-file hash is always checked at the end.
4. `ModelStore::open` re-verifies SHA-256 at load (cached by inode + mtime + size, with a full re-check every 7 days) and returns `VerifiedModelPath`, a newtype constructible only inside `aftersight-models`. It is the only type the VAD, STT, diarization, and embedding loaders accept.
5. Only non-executable formats: ggml/gguf, ONNX, safetensors, tokenizer JSON. Pickle (`.bin`/`.pt` torch checkpoints) is refused by kind.
6. Licence allowlist: the cargo-deny allowlist plus CC-BY-4.0 for weights when attribution is shown in the About screen. Non-commercial and research-only licences refuse install.
7. No model is downloaded from a user-supplied URL, and none at daemon startup. Installing is a user action (UI or CLI), except Silero VAD, which installs as part of the audio consent flow.
8. Model parsing runs in the daemon with the hardened runtime. Loaders are fuzzed where we own the parsing (manifest JSON, tokenizer configs); upstream parsers are kept current through cargo-deny/audit advisories.
9. The SBOM lists model ids, versions, hashes, and licences. CI runs `aftersight models verify` against the signed manifest.
10. Ollama models are outside this manifest; they are pinned by Ollama digest instead ([ADR 0027](0027-local-llm-via-ollama.md)).

### Model choices

Filled in by Prompt 04 after checking the current official URLs, sizes, hashes, and licences.

| Model id | Kind | Publisher / source | Licence | Notes |
| --- | --- | --- | --- | --- |
| silero-vad | vad | snakers4/silero-vad (GitHub) | MIT (to confirm) | ONNX |
| whisper-base.en, whisper-small, whisper-small.en, whisper-large-v3-turbo-q5 | stt | ggerganov/whisper.cpp (Hugging Face) | MIT (to confirm) | ggml |
| parakeet-tdt-0.6b | stt (optional) | NVIDIA, sherpa-onnx export | CC-BY-4.0 (to confirm) | attribution required |
| speaker segmentation | diarize_seg | pyannote segmentation, sherpa-onnx export | to confirm | ONNX |
| speaker embedding | speaker_embed | WeSpeaker or 3D-Speaker | to confirm | ONNX |
| text embedding | text_embed | multilingual-e5-small or bge-small | MIT (to confirm) | dim ≤ 768 |

## Consequences

- A tampered or swapped file fails before any parser sees it, both at install and at every load.
- A compromise of the publisher's host alone cannot ship a new model; it also needs our manifest key. A compromise of the manifest key plus the host can. Rotation follows the updater-key procedure in [SECURITY.md](../SECURITY.md).
- Hash pinning does not protect against a model that was malicious when we pinned it, or a bug in a pinned loader. That residual is in threat T37.
- Upgrading a model is a manifest change, signed and reviewed like code.

## Alternatives

- Trust Hugging Face revisions (commit hashes) without our own manifest. Rejected: still a third-party trust root; no licence gate; no signed allowlist.
- Bundle every model in the app. Rejected: hundreds of MB to GB per release, most users need one STT model, and licences differ.
- Let users load arbitrary local model files. Rejected for Phase 1; a "bring your own model" path would need its own sandboxing.
- Run model parsing in a separate sandboxed process. Desirable; deferred to Phase 2 with the lens sandbox. Recorded as residual risk.
