# ADR 0024: The vector index lives inside the SQLCipher database (sqlite-vec), not in side files

## Status

Accepted (Phase 1). Plan number: "ADR 0014". Prompt 16 records its implementation details here.

## Context

Semantic search needs an approximate or exact nearest-neighbour index over text embeddings: up to about 1M chunks at 384–768 dimensions. Embeddings are not anonymous numbers. Inversion attacks recover a large share of the original text from sentence embeddings, so a vector is as sensitive as the scrubbed text it came from (security rule S16, threat T38 in the [threat model](../THREAT_MODEL.md#t38-embedding-inversion-vectors-leak-the-text-they-came-from)). Vectors must be encrypted at rest, deleted by forget and retention in the same step as their source, and never exported.

The two realistic options are:

- **sqlite-vec**, a SQLite extension providing a `vec0` virtual table, loaded into the same SQLCipher connection as everything else.
- **LanceDB** (or another embedded vector store such as usearch/hnswlib files) writing its own files beside the database.

## Decision

Use **sqlite-vec inside the SQLCipher database**.

1. sqlite-vec is statically linked and registered once per connection in a single audited FFI function (`// SAFETY:` comment and test). No runtime `load_extension` of a path; `load_extension` stays disabled.
2. Migration 0005 (Phase 0 already uses 0001–0003; the Phase 1 tables are 0004) creates `chunk_vec USING vec0(chunk_id INTEGER PRIMARY KEY, embedding float[<dim>])`. Its shadow tables are ordinary SQLite pages, so SQLCipher encrypts them with `db_key`, including in the WAL.
3. Deleting a frame or transcript deletes its `chunks` rows and `chunk_vec` rows in the same writer transaction. Retention and forget therefore cannot leave orphaned vectors, and `secure_delete=ON` plus the WAL `TRUNCATE` checkpoint apply.
4. All writes go through the single `DbWriter`. Queries go through the read pool with a 2 s total search timeout.
5. Vectors are never returned by any API route, MCP tool, or export.
6. The index is capped (default 2M vectors). Over the cap, the oldest vectors are dropped first; their text stays keyword-searchable.

## Consequences

- One encryption mechanism, one key, one transaction model, one backup/forget story.
- sqlite-vec's `vec0` is brute-force (exact) KNN with SIMD. At 1M × 384-dim float32 (~1.5 GB of vector data) a full scan may not meet the 300 ms p95 target on its own. Mitigations, in order: pre-filter by time/app/source rowid sets, int8 or binary quantized columns with float re-scoring, partitioning by month. If the budget still cannot be met, a new ADR is required; it must keep vectors encrypted.
- SQLCipher page encryption adds CPU per page read. Included in the budget measurement.
- Rebuilding the index after a model change happens inside the same DB; the database temporarily holds both generations of vectors.

## Alternatives

- **LanceDB side files.** Rejected: Lance files are not encrypted at rest by us, so vectors (invertible to text) would sit in plaintext pages next to an encrypted database. Encrypting them would mean a second encryption layer at the file level that LanceDB does not support natively, and its own compaction and versioning keep old fragments around, so forget would need a separate, harder-to-prove deletion path. Two stores also break the single-writer, single-transaction delete.
- **usearch / hnswlib index file encrypted with ASM1.** Rejected: the whole index must be decrypted into memory to use, rewritten to persist, and deleting a vector from an HNSW graph is lazy (tombstones), which weakens forget.
- **No vector index (keyword only).** Rejected: paraphrase search across transcripts is a core Phase 1 feature.
- **Vectors in a plain BLOB column with brute-force scan in Rust.** Viable fallback; sqlite-vec gives the same encryption properties with SIMD and less code.
