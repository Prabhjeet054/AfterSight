# ADR 0053: Visual search with a local image-embedding model over redacted screenshots

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0031". Implemented by P2-23 (engine, indexer, migration 0011 (the plan's "0005"), evals/visual), P2-24 (routes), P2-28 (UI), P2-29 (lifecycle). P2-23 records the chosen model (both towers), its licence, dimension and size, and its manifest entries in an "As built" section.

## Context

Text search misses what is only visual: a chart, a diagram, a slide layout, a red error banner. CLIP/SigLIP-style models embed images and text into one space, so a text query can find images. Image embeddings carry what is in the picture; inversion attacks can recover a recognisable approximation of the input (T60), so they are as sensitive as the screenshots (S16).

## Decision

1. `ImageEmbedder` (image tower) and `TextToImageEmbedder` (text tower) traits in `aftersight-vision`, implemented with ONNX Runtime and a small, permissively licensed CLIP/SigLIP-style model; both towers are in the signed model manifest as kind `image_embed`. CoreML or DirectML execution providers where available, CPU otherwise.
2. **Input is only stored, already-redacted images:** decrypt the ASM1 file in memory, decode, resize, normalize. Frames without media are skipped and the reason recorded. **Never embed raw capture buffers**, so a secret painted over by the region redactor ([ADR 0028](0028-image-region-redaction.md)) never reaches the model.
3. Vectors live in `image_vec` (sqlite-vec `vec0`) **inside SQLCipher** (migration 0011; the plan's "0005"), never in side files, like text vectors ([ADR 0024](0024-vector-index-in-sqlcipher.md)).
4. `VisionIndexer`: background, recent first, `WorkClass::Vision`, at most one core, paused on battery unless `vision.index_on_battery`; near-duplicates share one vector; capped (default 1M vectors, oldest dropped first).
5. Search: `visual_search` ranks by cosine similarity; a `Visual` mode, and optional RRF fusion into hybrid search when a deterministic classifier says the query is visual (switchable). "Find similar" from a frame.
6. Deleting a frame deletes its vector in the same transaction. **No API, MCP tool, export or log returns a vector** (tests scan outputs for float arrays).
7. The model is installed by the user; `vision.enabled` does nothing until then.

## Consequences

- Users can find screens by what they looked like, entirely on device.
- The indexer costs CPU and battery; budgets in PERF_BUDGET.md (≤ 1 core, paused below 30% battery, p95 < 400 ms over 500k images).
- Vectors are as sensitive as the images; anything that can read the decrypted DB can attempt inversion (T60). Because input is already redacted, inversion cannot recover what the redactor removed.

## Alternatives

- **Cloud vision models.** Rejected: screenshots never leave the device in Phase 2 (S17); cloud vision is Phase 3 at the earliest.
- **OCR-only search.** Already exists; misses non-text content.
- **Embedding raw frames before redaction.** Rejected: the vector would carry secrets the stored image no longer shows.
- **A separate vector file (FAISS, HNSW on disk).** Rejected: outside SQLCipher, outside the single writer, and outside forget's transaction.
