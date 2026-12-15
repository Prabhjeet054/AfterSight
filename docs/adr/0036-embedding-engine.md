# ADR 0036: The embedding engine: ONNX Runtime, tokenizers, fixed-shape CoreML, governed batches

## Status

Accepted (Phase 1, Prompt 15). Uses the vector store of [ADR 0024](0024-vector-index-in-sqlcipher.md) (Prompt 16) and the governor of Prompt 14.

## Context

Semantic search needs local text embeddings for scrubbed frame and transcript text. The manifest pins one model, `multilingual-e5-small` (ONNX fp32, 384 dimensions, XLM-RoBERTa tokenizer with 250,002 pieces). Prompt 15 asks for:
- ONNX Runtime, with `CoreML` when available, and the Hugging Face tokenizer;
- the model card's prefixes and pooling;
- batching and token truncation;
- deterministic output, governor permits, and a scrubber check;
- re-embedding on a model change;
- at least 200 passages/s at 128 tokens.

## Decision

### Runtime and tokenizer

- **ONNX Runtime.** `ort` 2.0.0-rc.15 and pyke's ONNX Runtime 1.31.0, as in [ADR 0031](0031-vad-runtime-and-opus-storage.md).
- **One environment per process.** ONNX Runtime refuses to build a second environment, so the one environment moved from `aftersight-audio` to `aftersight_models::onnx_environment()`, behind the `onnx` feature. Audio and embeddings both use it. Every embedding session names its own providers (`with_no_environment_execution_providers`).
- **Tokenizer.** `tokenizers` 0.22.2 with **no default features**: no `onig` (C), no `esaxx` C++, no progress bar, and no `hf-hub` (network). `fancy-regex` is the only feature, the pure-Rust regex. The tokenizer reads `tokenizer.json` from the `VerifiedModelPath`, so it is hash-checked like the weights. Texts are tokenized one at a time, so the crate's rayon pool never starts.
- **Model card.** Each supported model's requirements live in a table (`MODEL_SPECS`): prefixes `query: ` and `passage: `, mean pooling under the attention mask, L2 normalization, 384 dimensions, 512 tokens. A `text_embed` model not in the table is refused, because its prefixes and pooling would be guesses.

### Truncation and batching

- **Truncation.** Texts are cut by tokens to the model's 512 (prefix and special tokens included) by the tokenizer's own truncation. Text is never sliced inside a UTF-8 sequence.
- **Pre-cut for huge inputs.** To bound the tokenizer's work, a text is first cut to 64 characters per allowed token (32,768 characters), on a char boundary. No vocabulary piece is longer than 16 characters, so the tokens kept are the same.
- **Batches.** 32 texts by default (1 to 256).

### Two execution paths, chosen per text

- **`CoreML`, the default on Apple silicon.** One `MLProgram` session with fixed input shapes of 32 rows × 256 tokens (the chunker's window). Texts of up to 256 tokens run here, padded.
- **CPU.** Dynamic shapes, one text per run, up to 512 tokens. This path handles longer texts (opened the first time one arrives), and every text when `Provider::Cpu` is chosen, as on other platforms or when `CoreML` cannot open the model.

Why fixed shapes, measured on this machine (M3 Pro):

| `CoreML` setting | Result |
| --- | --- |
| `MLProgram`, dynamic shapes | **Crashes the process** (SIGSEGV inside ONNX Runtime) on the first batch. Reproduced with every compute-unit setting. |
| `NeuralNetwork`, dynamic or fixed shapes | Runs, but `CoreML` takes almost none of the graph: 20 to 47 passages/s, no better than the CPU. |
| `MLProgram`, fixed 32×128 | 597 passages/s |
| `MLProgram`, fixed 32×256 (chosen) | 292 passages/s at 105 tokens; 291/s at 128 tokens (criterion) |

So dynamic shapes are never given to `CoreML`. If ONNX Runtime fixes the crash, dynamic shapes can be measured again.

### Determinism

- **Same text, same machine: bitwise-identical vector**, alone or in any batch and any order. This holds on both paths, tested 20 runs each.
- **How.**
  - Fixed intra-op threads (default 2), one inter-op thread, and no spinning.
  - ONNX Runtime's deterministic compute.
  - Each text's path depends only on its own token count.
  - On the CPU, one text per run. With dynamic shapes the kernels' blocking depends on the padded batch shape: a text padded beside a longer one differed in the last bits. The fixed `CoreML` shape does not have this problem.
- **Across paths.** CPU and `CoreML` vectors of the same text agree to a cosine of at least 0.9999998.
- **Across machines.** Vectors agree to a cosine of **at least 0.9999**, not bit for bit: CPU kernels (NEON, AVX2, AVX-512) and GPU families sum in different orders. Vectors are compared with each other on one machine, so this does not matter for search. A restored backup on another machine keeps working; its new vectors differ in the last bits.

### Governor

- **Permits by construction.** Raw inference (`InferenceEngine`) is reachable only through `GovernedEmbedder`. Every batch runs under a `WorkClass::Embed` permit costing the engine's thread count.
- **Yielding.** A revoked permit (battery, heat, capture latency, or STT waiting) stops the call at the next batch boundary. `embed_some` returns the vectors done so far. `embed` asks again, so waiting work runs first, and returns `Busy` if no permit comes within 5 s.

### Defense in depth

Before any inference, every text is checked with the scrubber's private-key, seed-phrase, and API-key detectors: `PemDetector`, `SeedDetector`, and the provider-key and `api_key = …` patterns.
- **Refusal.** A match refuses the whole call with `Unscrubbed { index, label }`. The error never carries the text.
- **Redactions are not matches.** A match on a redaction token (`[REDACTED:…]`) is ignored.
- **Every build.** The prompt asked for a debug assertion. The check is instead a hard refusal in every build: panicking a daemon worker would be worse, and a secret reaching the embedder in release is exactly the case it exists for.
- **Re-embedding.** A refused chunk is recorded (`VectorStore::refuse`) and stays keyword-searchable only.

### Model change

- **Tagging and search.** Vectors are tagged with the model id, and search uses one model's vectors at a time.
- **Re-embed.** `reembed` embeds every chunk missing a vector from the configured model on the governor's embedding pool, recent first, 64 per store write.
- **Switch-over.** Search keeps using the old vectors meanwhile. When nothing is missing, `VectorStore::activate` switches search and deletes the old vectors in one transaction. Old vectors are never deleted earlier.
- **Resuming.** A stopped run keeps what it stored and continues later.
- **Where it lives.** `VectorStore` is implemented on `chunk_vec` in Prompt 16. This prompt tests it with an in-memory store.

## Consequences

- **Throughput on an M3 Pro (criterion, 128-token passages, governed):**
  - `CoreML`: **291 passages/s**.
  - CPU: 29.8/s with 2 threads and 49.6/s with 4.
  - **Deviation from the Testing prompt 15 target, recorded as it asks.** The target is at least 200 passages/s at 128 tokens **on an M1** with `CoreML`. No M1 or M2 was available. The only measurement is on an M3 Pro: 282 to 291 passages/s in two criterion runs (2026-12-15).
    - Whether an M1 reaches 200/s is not known. Its GPU has fewer cores than the M3 Pro's (8 against 14 to 18).
    - Before release, the maintainer runs `cargo bench --profile eval -p aftersight-embed --bench embed` on an M1 (Testing 15, the Phase 1 bench).
    - If it falls short, the options are, in order: a 128-token `CoreML` bucket (597/s on the M3 Pro against 292/s at 256 tokens, at the cost of a second compiled model); a quantized model in the signed manifest; or accepting a slower backfill, which the governor already paces.
- **Load time.** `CoreML` compiles the model at load: about **32 s** of background work at each daemon start. The CPU path loads in 0.3 s.
  - No compiled-model cache is kept: a cache would be a model file outside the store's hash checks (S14).
  - ONNX Runtime writes the converted model (public weights only) to a temporary directory while compiling.
- **Memory (over budget).** About **1.56 GB resident** after loading one embedder in a fresh process, on either path, and about 3.8 GB at the peak of the `CoreML` compile.
  - The tokenizer's 250k-piece vocabulary is about 270 MB.
  - The fp32 weights are about 470 MB, of which the word-embedding table is 384 MB.
  - This is over the Phase 1 budget of 1.2 GB with every model loaded (PERF_BUDGET), and over the manifest's `min_ram_mb` of 1024.
  - Options, for a follow-up: unload the embedder when idle (as the STT engine already does); a smaller or quantized model in the signed manifest; or a smaller tokenizer representation.
  - The manifest is signed with the release key, so its `min_ram_mb` is the maintainer's to correct.
- **Native code.** The tokenizer parses `tokenizer.json`, and ONNX Runtime and `CoreML` parse the model (threat [T37](../THREAT_MODEL.md#t37-malicious-or-tampered-model-files)). Both files come only from a `VerifiedModelPath`.
- **Supply chain.** New crates: `tokenizers` and 31 dependencies, all pure Rust, exempted or covered by imported audits (SUPPLY_CHAIN.md).

## Alternatives

- **`tokenizers` with default features.** Rejected: it adds `onig` (C regex), the `esaxx` C++ build, and `indicatif`.
- **The `CoreML` `NeuralNetwork` format.** Rejected: no faster than the CPU.
- **`CoreML` with dynamic shapes.** Rejected: it crashes.
- **Buckets of 128 and 256 tokens on `CoreML`.** Twice the throughput for short texts, but two compiled copies of the model (more memory, twice the compile time). Revisit after the memory work.
- **Candle or tract (pure Rust).** Rejected for now: no Neural Engine or GPU path comparable to `CoreML` here, and another model runtime beside ONNX Runtime, which the audio models already use.
- **Batched CPU runs with padding.** About 5% faster, but not bitwise stable per text.
