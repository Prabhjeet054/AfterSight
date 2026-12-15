# Testing 17: hybrid search

Apple M3 Pro, 2026-12-15. `multilingual-e5-small` from the eval store, `eval` profile where the real model or the 1M index is used.

| Item | Test | Result |
| --- | --- | --- |
| 1. Evals: hybrid nDCG@10 ≥ keyword + 0.10, Recall@20 ≥ 0.85 | `cargo run --profile eval -p aftersight-embed --example retrieval_eval` (exits 1 on a miss) | **Pass.** Hybrid 0.828 vs keyword 0.244; Recall@20 0.880. Table below. |
| 2. Paraphrase: "we'll ship the invoice fix on Friday" found by "when is the billing bug release" | `aftersight-embed` `testing17::item2` (ignored, real model) | **Pass.** Over the 99 labelled eval documents: semantic rank 2, hybrid rank 5, snippet shows the sentence; keyword does not find it (allowed). See the note on q001 below. |
| 3. A read-only token never gets a transcript | `testing17::item3` | **Pass.** 54 searches (3 modes × 3 requested sources × with and without a speaker filter × 3 queries) through `HybridQuery::for_caller(false)`: only frames. The same queries with `read_audio` do return transcripts. |
| 4. Uninstalling the model: keyword results, `degraded`, no error | `testing17::item4` (ignored, real model) | **Pass.** Model installed into a fresh store, then removed with `ModelStore::remove`. Default, hybrid and semantic searches answer keyword-only with `degraded: "semantic_unavailable"` and the same hits as keyword mode. |
| 5. 1M chunks: hybrid p95 < 300 ms | `aftersight-db` `testing17::item5` (ignored) | **Fail.** Hybrid p95 2.8–3.0 s on the database side alone. Details below. |
| 6. Hostile input in every mode | `testing17::item6` | **Pass.** 16 Phase 0 inputs answered as literal text in all 3 modes; NUL, 600 characters, 50 KB of one word, 50 KB of distinct words and 40 terms are `Invalid` (400 at the API), and none is embedded. |
| 7. 10 pages: no duplicates, no gaps | `testing17::item7` | **Pass.** 10 pages of 7 equal one 70-hit page, frames and transcripts fused, with a matching row inserted after page 5. |

## Item 1: eval table

| Mode | nDCG@10 | Recall@20 | p50 ms | p95 ms |
| --- | --- | --- | --- | --- |
| keyword | 0.244 | 0.220 | 1.7 | 2.5 |
| semantic | 0.764 | 0.807 | 122.9 | 132.3 |
| hybrid | 0.828 | 0.880 | 129.1 | 138.5 |

Per query type and the any-word BM25 baseline: [evals/retrieval](../../evals/retrieval/README.md).

## Item 2 and eval query q001

The same query is q001 in the eval, where it misses in every mode. The eval adds 3,000 template filler frames, and 17 of them are calendar frames titled "billing dashboard sync", captured days apart. Each is a separate chunk, and together they fill the semantic top 20. Collapsing near-identical hits from different times would help; it is not built.

Item 2 first failed for a different reason: the speaker's turn holding the sentence began with "can everyone hear me okay". With no word shared, the hit was shown as the turn's first segment. Representatives now prefer the segment with the most words on a tie.

## Item 5: 1,000,000 chunks

One frame per chunk over a year. Text is 24 words drawn from a 20,000-word Zipf vocabulary, so a query word is in about 0.5–4% of frames. Vectors are 384-d, clustered around 512 centres. Building it took 243 s and 2,357 MB of database files. Each shape below is 20 timed queries after 5 warm-up queries, with a precomputed query vector, so these are database times. The real query embedding adds about 120 ms.

| Mode | Unfiltered p50 / p95 | App filter (⅓ of frames) | Last 7 days (2%) |
| --- | --- | --- | --- |
| keyword | 2.0 / 15.0 ms | 1.2 / 14.3 ms | 1.1 / 38.3 ms |
| semantic | 2,672 / 2,980 ms | 2,787 / 2,903 ms | 2,092 / 2,181 ms |
| hybrid | 2,717 / 2,842 ms | 2,888 / 3,003 ms | 2,174 / 2,899 ms |

With the product's 2 s timeout, these semantic and hybrid searches fail with `Timeout` instead of answering.

**Why.** sqlite-vec's `vec0` KNN reads every vector. Each read goes through SQLCipher's page decryption at about 0.5–0.7 GB/s, and a 1M index is 1.5 GB of float vectors. Measured at 100,000 chunks:

| What | Cost |
| --- | --- |
| `vec0` KNN, `k` = 20 / 100 / 200 / 864 | 210 / 236 / 222 / 279 ms: the scan, not `k` |
| Prefilter to about 2,000 chunks (`chunk_id IN …`) | 235 ms: `vec0` still reads every chunk |
| One `vec0` point lookup by `chunk_id` | 0.94 ms (one plain-table lookup: 0.012 ms) |
| `bit[384]` `vec0` KNN, `k` = 400 / 1,000 / 4,096 | 36 / 82 / 83 ms |
| 48-byte signatures read in Rust, one row each / 1,024 per row | 16.4 / 11.5 ms |

**What was tried, on real e5 vectors.** All three alternatives were ruled out by recall:

- **Sign-bit signatures with an exact rescore.** e5 vectors are anisotropic: unrelated passages have a mean cosine of 0.82. Recall@20 against exact search was 0.41 when rescoring 2% of the index and 0.80 at 10%. Centering on the corpus mean or a batch mean did not help: 0.39 and 0.73.
- **IVF (k-means lists).** Probing the list nearest the query gave recall 0.07, and reaching 0.95 meant scanning 15–28% of the index. Lists form around app chrome and templates, but a topical query's matches span apps. e5 queries (`query:` prefix) also sit away from passage centroids.
- **Product quantization, trained per subspace, over 50,000 vectors.** 48-byte codes gave recall 0.86 only when rescoring 1,000 candidates. 96-byte codes gave 0.95 when rescoring 500. At 1M the rescore set grows with density.

**What would meet it.** All of these replace the Prompt 16 `vec0` design, so the choice is left open:

- **In-memory codes.** Keep PQ codes for the search model in memory: about 96 MB at 1M, scanned in 30–50 ms. Rescore about 1,000 candidates exactly from a plain-table copy of the vectors at 12 µs each. Codes would be loaded from SQLCipher at start-up, updated by the writer after each commit, and evicted in the same commit as forget. This costs resident memory, and the codes are a derivative of vectors (S16), held decrypted only in process memory.
- **A graph index (HNSW) in SQLCipher tables,** read by point lookups. Forget would need node removal and relinking.
- **A different budget,** for example 300 ms up to 100,000 chunks.

Smaller wins measured along the way:

- **Query embedding.** About 120 ms of each search is the query embedding. One short query runs through the `CoreML` session's fixed 32 × 256 shape. The CPU session, or a 1 × 32 `CoreML` shape, would take a few milliseconds but keep a second session resident.
- **A timeout fallback.** When the semantic side times out, the searcher could answer keyword-only with the `degraded` flag instead of an error. Not built: the spec's fallback is for an unavailable embedder.
