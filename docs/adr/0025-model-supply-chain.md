# ADR 0025: Model supply chain: signed manifest, pinned hashes, verified loads

## Status

Accepted (Phase 1). Plan number: "ADR 0015". Implemented in Prompt 04 (`crates/aftersight-models`); the model choices below were checked against the publishers on 2026-12-12.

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
5. Only non-executable formats: ggml/gguf, ONNX, tokenizer JSON, token lists, and SentencePiece models. Safetensors is added when a loader needs it. Pickle (`.bin`/`.pt` torch checkpoints) is refused by name and by content.
6. Licence allowlist: the cargo-deny allowlist plus CC-BY-4.0 for weights when attribution is shown in the About screen. Non-commercial and research-only licences refuse install.
7. No model is downloaded from a user-supplied URL, and none at daemon startup. Installing is a user action (UI or CLI), except Silero VAD, which installs as part of the audio consent flow.
8. Model parsing runs in the daemon with the hardened runtime. Loaders are fuzzed where we own the parsing (manifest JSON, tokenizer configs); upstream parsers are kept current through cargo-deny/audit advisories.
9. The SBOM lists model ids, versions, hashes, and licences. CI runs `aftersight models verify` against the signed manifest.
10. Ollama models are outside this manifest; they are pinned by Ollama digest instead ([ADR 0027](0027-local-llm-via-ollama.md)).

### Model choices

Checked on 2026-12-12. Every URL is pinned to an immutable revision (a Hugging Face commit, a git commit, or a release asset), and every SHA-256 was read from the publisher (Hugging Face LFS ids, GitHub asset digests) and, for the smaller files, recomputed from a download. Licences were read from the publisher's model card or repository licence. No candidate with a non-commercial or research-only licence was chosen.

| Model id | Kind | Source (pinned) | Size | Licence | Why this one |
| --- | --- | --- | --- | --- | --- |
| `silero-vad` | vad | `snakers4/silero-vad`, tag v6.2.3 (commit `5cd79456`), `silero_vad.onnx` via `raw.githubusercontent.com` | 2.3 MB | MIT | The standard small VAD. Upstream publishes no release assets, so the file is pinned to the tag's commit. Installs with audio consent. |
| `whisper-base.en` | stt | `ggerganov/whisper.cpp` on Hugging Face, commit `5359861c` | 148 MB | MIT | Fast English model for low-end Macs. |
| `whisper-small` | stt | same repository | 488 MB | MIT | Default (`audio.stt_model`), multilingual. |
| `whisper-small.en` | stt | same repository | 488 MB | MIT | English-only, slightly better on English. |
| `whisper-large-v3-turbo-q5` | stt | same repository, `ggml-large-v3-turbo-q5_0.bin` | 574 MB | MIT | Best accuracy that fits 8 GB Macs; q5_0 over q8_0 (874 MB) for memory. |
| `parakeet-tdt-0.6b-v3` | stt (optional) | `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8`, commit `ed5d7456` (encoder, decoder, joiner, tokens) | 670 MB | CC-BY-4.0 | NVIDIA's Parakeet TDT v3 (25 European languages) as the int8 ONNX export the sherpa-onnx project publishes. Attribution is in the manifest notes and the About screen. |
| `pyannote-segmentation-3.0` | diarize_seg | `csukuangfj/sherpa-onnx-pyannote-segmentation-3-0`, commit `9403a690`, `model.onnx` | 6 MB | MIT | pyannote segmentation-3.0 (CNRS) exported to ONNX. The original repository is gated behind a Hugging Face login, which a background download cannot pass. |
| `campplus-en-voxceleb` | speaker_embed | `k2-fsa/sherpa-onnx` release `speaker-recongition-models` (tag spelled so upstream), `3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx` | 30 MB | Apache-2.0 | 3D-Speaker CAM++ (ModelScope `iic/speech_campplus_sv_en_voxceleb_16k`, Apache-2.0). Chosen over WeSpeaker VoxCeleb models, whose weight licence is not stated as clearly. |
| `multilingual-e5-small` | text_embed | `intfloat/multilingual-e5-small`, commit `614241f6`, `onnx/model.onnx` and `onnx/tokenizer.json` | 488 MB | MIT | Multilingual (about 100 languages), 384 dimensions, publisher's own ONNX export. `bge-small-en-v1.5` (MIT) is English-only. Inputs need the `query: ` / `passage: ` prefix. |

The sherpa-onnx exports are published by the sherpa-onnx project (k2-fsa), whose maintainer's Hugging Face account hosts them; we treat that project as the upstream publisher of the ONNX form. The weights are unmodified conversions of the upstream models named above. No reranker is listed yet.

### Implementation notes (Prompt 04)

- **Manifest shape.** Each entry has the fields above plus optional `optional` and `files` (companion files such as a tokenizer or a transducer's decoder, each with its own URL, SHA-256, and size). The main file's name is the URL's last path segment. Unknown fields are refused.
- **Key.** `models/manifest.pub` holds the public key as 64 hex characters and is compiled in. It holds a placeholder until a maintainer runs `scripts/models/manifest-keygen.sh`; until then `Manifest::bundled()` refuses every manifest, so an unkeyed build installs nothing. `scripts/models/sign-manifest.sh` runs only with `CI=true`, in the `sign model manifest` workflow (`release` environment), and refuses a secret that does not match the committed public key. Signatures are 128 hex characters over the exact file bytes, checked with `verify_strict`.
- **Bundled manifest.** The daemon reads the manifest compiled into its binary, never one from disk or the network, so an older signed manifest cannot be swapped in.
- **TLS.** reqwest 0.13 with `rustls-no-provider`, the ring provider, TLS 1.2 and 1.3, and the macOS trust store through `rustls-platform-verifier`. ring has no post-quantum key exchange; aws-lc-rs would, but it ships OpenSSL-licensed C that `deny.toml` refuses. The bytes are public and integrity rests on the signed hash, not on TLS.
- **Redirect allowlist.** Manifest URLs may name `huggingface.co`, `github.com`, or `raw.githubusercontent.com`. Redirects may also reach `*.hf.co` (Hugging Face's CDN) and `release-assets.githubusercontent.com` / `objects.githubusercontent.com` (GitHub release assets), at most 5 hops, HTTPS, default port, domain names only.
- **Formats.** Allowed extensions: `.onnx`, `.gguf`, `.json`, `.txt`, `.model`, and `.bin` for speech to text only (whisper.cpp ggml). Content is checked too: ggml must start with `lmgg`, GGUF with `GGUF`, ONNX with `0x08`; a zip (`PK\x03\x04`) or pickle (`0x80`) header is refused even with a pinned hash.
- **Verification cache.** `open()` keeps an in-memory record of device, inode, size, mtime, and ctime per file. ctime cannot be set back by a user process, so an in-place rewrite always forces a full hash. The cache is not persisted: every daemon start hashes a model at its first load.
- **Install reasons.** `download` takes `InstallReason::UserAction` or `InstallReason::AudioConsent`; the latter is refused for anything but the VAD model. Nothing in the crate starts a download by itself.
- **Progress.** `ModelEvent` (model id, phase, byte counts) lives in `aftersight-core`; `Pipeline::publish_model` puts it on the pipeline bus as `PipelineEvent::Model`, and `/v1/events` sends it as `{"kind":"model",...}`.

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
