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
2. A migration (planned as 0005; it became 0007, see Implementation) creates `chunk_vec USING vec0(chunk_id INTEGER PRIMARY KEY, embedding float[<dim>])`. Its shadow tables are ordinary SQLite pages, so SQLCipher encrypts them with `db_key`, including in the WAL.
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

## Implementation (Prompt 16)

What was built, and where it differs from the plan above.

- **Migration number.** By Prompt 16, migrations 0004 to 0006 were taken (`0004_phase1`, `0005_audio_v2`, `0006_speakers`). The index is migration **0007** (`0007_semantic`, schema version 7), not 0003 or 0005.
- **sqlite-vec 0.1.9, pinned exactly (`=0.1.9`).**
  - 0.1.6 does not clear a deleted vector's bytes in its chunk blob (upstream issue 54), so forget would leave them in the page.
  - The 0.1.10 alphas fail to build from crates.io (the package lacks `sqlite-vec-diskann.c`).
  - 0.1.9 zeroes the deleted slot (`vec0Update_Delete_ClearVectors`) and deletes a chunk blob once it is empty. A test grepping an unencrypted copy of the schema shows a deleted vector's bytes are gone after the checkpoint (`index_tests::a_deleted_vector_leaves_no_bytes_in_an_unencrypted_copy`). On the real database the pages are SQLCipher-encrypted anyway, and `secure_delete` zeroes freed pages.
- **Registration.** `crates/aftersight-db/src/vec_ext.rs` calls `sqlite3_vec_init` on each connection, from the writer and from every reader. This is the crate's only `unsafe`, with `// SAFETY:` comments and a test. The crate root has `deny(unsafe_code)` and `deny(clippy::undocumented_unsafe_blocks)`. Registration is not `sqlite3_auto_extension`, so no other connection in the process gets vec0. `load_extension` stays disabled. sqlite-vec's `vec_npy_file(path)` reads a file from any path into a query, so it is replaced right after registration by a function that always fails. The capture database has no reason to read files from SQL.
- **Tables.**
  - `chunk_vec` and `chunk_vec_next` are `vec0(chunk_id INTEGER PRIMARY KEY, embedding float[384])`; 384 is multilingual-e5-small, [ADR 0036](0036-embedding-engine.md).
  - `chunk_members (chunk_id, source, source_id)` records every frame or transcript a chunk was made from. A near-duplicate frame joins an earlier frame's chunk, and a transcript chunk packs several segments.
  - `chunks` gains `skip` (`refused` or `capped`) and `next_embedded_at`.
  - `index_state` holds the search model, a model being built, the chunker's position, the count of vectors capped since the last rebuild, and the number of rows in each vector table. Every write that adds or deletes a vector keeps those counts in step, so the cap check and health read two integers instead of counting the table.
- **Forget.** The frame delete path (`write_sql::delete_batch`, used by forget by range or last N minutes, retention, and the storage cap) and the meeting forget path (`meeting_sql::forget_meeting`) both call `index_sql::drop_chunks_for`. It deletes, in the deleting transaction, every chunk the frame or transcript is a member of, together with its `chunk_vec`/`chunk_vec_next` rows and members. A chunk shared by several frames goes when any of them goes: it may hold that frame's text. The chunker's position is pulled back after deletes, because SQLite reuses the highest rowids. A chunk whose member was deleted between the chunker's read and its write is not stored.
- **Model change: two generations, one swap.** Vectors from a model other than the search model go into `chunk_vec_next`, while search keeps answering from `chunk_vec`. When no chunk lacks a new vector, `index_activate` swaps them in one transaction, then checkpoints the WAL, so the old vectors leave the files too. Search never mixes models: `nearest` returns nothing for a model that is not the search model.
- **Cap.** `search.max_vectors` defaults to 2,000,000 (1,000 to 50,000,000). The environment can only lower it, and raising it in the file is a loosening that asks first. Every vector write enforces it in the same transaction. The oldest chunks (by newest member time) lose their vectors first and are marked `capped`, so they are not embedded again. Their text stays in FTS. Health and the app show the count.
- **Indexer** (`aftersight-embed::Indexer`). Each round, the indexer:
  - chunks unread frames and transcripts on the governor's embedding thread, for up to 5 s;
  - embeds chunks with no vector, most recent first, 64 per `DbWriter` batch, under `WorkClass::Embed` permits, for up to 10 s;
  - waits 5 s, or until woken by `POST /v1/index/rebuild` / `aftersight reindex`.

  New content is therefore embedded in the next round when the governor allows it. A backlog is worked through between rounds, never ahead of new content.
- **Capture comes first on the writer.** Index writes share the one writer task with capture. While the indexer has written in the last 2 s, the writer flushes a frame batch after 5 ms instead of 250 ms, as it does during retention. Without this, a backfill's back-to-back writes each queued behind a frame batch's 250 ms wait: Testing 16 measured `InsertFrame` p99 at 255 ms during a 100,000-chunk backfill before the change and 10.1 ms after it ([testing/semantic-index.md](../testing/semantic-index.md)).
- **Why not a side-file index.** The alternatives above still apply:
  - A side file holds vectors in pages that SQLCipher does not encrypt, and vectors can be inverted back to text (T38).
  - Forget would need a second deletion path in another format, with its own compaction and tombstones. Proving it had removed a vector would be harder than one SQL transaction under `secure_delete`.

## Hybrid search (Prompt 17)

`DbReader::hybrid_search(HybridQuery, Option<QueryVector>)` in `aftersight-db` and `HybridSearcher` in `aftersight-embed`. The database never embeds: the caller passes the query vector, so `db` stays below `embed`. Nothing is wired into the API or daemon yet. `GET /v1/search` gains `mode`, `sources` and `speaker` in Prompt 26.

- **Lists.**
  - Frames FTS5 and transcripts FTS5, each by `bm25`.
  - Semantic: KNN over `chunk_vec`, chunks resolved to their members.
  - Keyword mode is the Phase 0 all-words search. In hybrid and semantic modes, each keyword list continues past the all-words matches with any-word matches (positive clauses joined by `OR`, stop words removed, exclusions kept). The user's input is still only ever quoted terms, never FTS5 operators. Without this, a question in plain language has no keyword list at all (evals: keyword nDCG@10 0.244; any-word BM25 0.764).
- **Fusion.** Weighted reciprocal rank fusion, k = 60. Each list adds `w / (60 + rank)`. The keyword lists have `w = 2(1 − alpha)` and the semantic list `w = 2·alpha`; `search.hybrid_alpha` defaults to 0.5. Order: score, then newer `ts`, then frame before transcript, then higher id. Hybrid at alpha 0 needs no query vector.
- **Filters and the KNN plan.**
  - Time, app (frames by app; transcripts by their meeting's app), sources and speaker apply to every list.
  - With no filter, KNN takes `k = depth + 64` nearest.
  - With filters, the filtered member rows are counted up to 20,001:
    - none → no semantic list;
    - at most 20,000 → pre-filter: `chunk_id IN (filtered chunks)` pushed into vec0;
    - more → post-filter: `k` scaled by total chunks ÷ filtered chunks × 1.5, capped at 4,096 (vec0's limit).
  - Results are sorted in Rust by (distance, chunk id): vec0 allows no `ORDER BY` but distance, and SQLite flattens an outer one into it.
- **Representatives.** A chunk becomes one hit:
  - a frame chunk: its newest frame;
  - a transcript chunk (one speaker's turn): the segment with the most query words; on a tie, as for a paraphrase sharing no word, the segment with the most words, then the earliest. Testing 17 item 2: the turn "can everyone hear me okay … We'll ship the invoice fix on Friday" was shown as its first line until this tie rule.
  - An item reached through several chunks is counted once, at its best rank.
- **Snippets.**
  - Keyword hits that matched every word: the FTS5 snippet, as in Phase 0.
  - Other hits: the 32-word window of the matched chunk (or of the item's text) with the most query words, the middle one among equals, falling back to the start. The frame chunk's "App — Title" line is left out.
  - Running FTS5 `snippet()` with the any-word expression per hit cost about 110 ms a hit under load, so it is not used.
- **Pagination.**
  - Each list is read to a fixed depth per query: `min(4,096, 40 × limit)`, that is 10 pages × 4 × limit, not the prompt's `k = 4 × limit`. So every page of one query fuses the same lists, and the keyset cursor `(score, ts, source, id)` gives no duplicates or gaps.
  - The cursor also pins the first page's highest frame, transcript and chunk ids, so rows written while paging do not shift later pages.
  - Each page runs in one read transaction.
- **Scope.**
  - `sources` defaults to screen only. Audio must be asked for. `HybridQuery::for_caller(read_audio)` drops the audio source and any speaker filter for a token without `read_audio` ([ADR 0026](0026-token-scope-split.md)), as Phase 0 search does: the answer is the same as a plain search. Prompt 26 calls it on every hybrid search.
  - A speaker filter implies audio only.
- **Degraded, never an error.** Semantic or hybrid falls back to keyword with `degraded: "semantic_unavailable"` when any of these holds:
  - no embedder is installed;
  - the governor does not allow `WorkClass::Embed` (paused, thermal, battery); this is checked before trying, so the answer is immediate;
  - the scrubber refuses the query text;
  - the query embedding misses its budget, `min(timeout / 2, 1 s)`;
  - the embedder's model is not the index's search model, including during a model change;
  - the model was uninstalled. Its sessions stay loaded in memory, so the engine checks that its model file still exists before each query (`GovernedEmbedder::installed`).

  The whole search has a 2 s timeout.
- **Reranker slot.** `aftersight_embed::Reranker` (model id, `rerank(query, &mut hits)`) reorders one page after fusion. If it fails, the page keeps its fused order. Phase 1 ships none:
  - A cross-encoder costs one forward pass per hit: about 20 passes of a model larger than e5-small per page, against a 300 ms p95 that the query embedding already uses about 120 ms of.
  - It would be another verified model to download (S14).
  - The eval leaves little room: hybrid nDCG@10 is 0.83.
- **Evals** ([evals/retrieval](../../evals/retrieval/README.md)): 100 queries over a synthetic 30-day history.

  | Mode | nDCG@10 | Recall@20 |
  | --- | --- | --- |
  | keyword | 0.244 | 0.220 |
  | semantic | 0.764 | 0.807 |
  | hybrid | 0.828 | 0.880 |

  Hybrid p95 is 134 ms, almost all of it query embedding.
