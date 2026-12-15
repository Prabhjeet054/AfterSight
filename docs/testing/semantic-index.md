# The semantic index (Phase 1 Prompt 16)

What Testing prompt 16 asks for, the test that answers each item, and what it found. Items 1 and 2 are in `aftersight-db` (`src/testing16.rs`); items 3 to 7 are in `aftersight-embed` (`src/testing16.rs`) and drive the real `Indexer` over a real `SQLCipher` database. They use a test engine: 384-dimension vectors hashed from model and text, and a token count of words + 2. Item 3 paces that engine at 110 ms per 32 passages, about the real model's `CoreML` speed on this machine (ADR 0036). Item 7 does not pace it, so index writes reach the writer back to back.

```sh
cargo test -p aftersight-db --lib testing16 -- --nocapture
cargo test -p aftersight-embed --lib testing16 -- --nocapture
cargo test --profile eval -p aftersight-embed --lib testing16 -- --ignored --nocapture --test-threads 1
```

Measured on an M3 Pro, macOS 27.2, 2026-12-15.

| Item | Test | Result |
| --- | --- | --- |
| 1. Vector bytes not in the DB file or WAL | `aftersight-db` `testing16::item1_vector_bytes_are_in_neither_the_database_nor_the_wal` | Pass. A vector with an obvious arithmetic pattern is stored and found again by KNN at distance 0. Its little-endian bytes, as 16 overlapping 32-byte needles, appear in neither the WAL straight after the write nor the database before and after the checkpoint (database 1.96 MB). Control: the same write into an unencrypted copy of the schema shows the needles in its WAL and, after a checkpoint, in its database, so a miss means encryption, not a broken search. |
| 2. Plain sqlite3 + sqlite-vec cannot open it | `aftersight-db` `testing16::item2_plain_sqlite_with_sqlite_vec_cannot_open_the_database` | Pass. A plain rusqlite connection with no key and sqlite-vec registered gets `file is not a database` for `vec_version()`, `chunk_vec`, `sqlite_master` and `frame_text`. `/usr/bin/sqlite3` gets `file is not a database (26)`. `SQLCipher` with a different key gets `WrongKeyOrCorrupt`. |
| 3. 20,000 frames: all embedded, recent first, new frames within 60 s | `aftersight-embed` `testing16::item3_twenty_thousand_frames_recent_first_and_new_frames_inside_60_s` (ignored, slow) | Pass. Five frames captured 15 s into the backlog were embedded **8.1 s** after capture, with 16,805 backlog chunks still waiting. All 20,005 chunks were embedded in 108.9 s. Over the backlog's 313 vector writes, no write held a chunk newer than any chunk in an earlier write, and the first write held the newest frame. |
| 4. `forget_last(15)` and retention remove chunks and vectors | `aftersight-embed` `testing16::item4_forget_last_and_retention_remove_chunks_and_vectors` | Pass. 1,200 live frames, one per second, and 500 frames 40 days old, all indexed (1,700 `chunk_vec` rows). `forget_last(15)` removed 900 frames. Counting `chunk_vec` rows by those frames' `chunk_id`s gives 0 (900 before), and their chunks are gone. The 300 older frames keep theirs. Retention (30 days) shredded 1 segment and removed 500 frames, their 500 chunks and 500 `chunk_vec` rows. 300 chunks, members and vectors remain, and the counters in `index_state` match. |
| 5. Model change re-embeds; search works throughout | `aftersight-embed` `testing16::item5_a_model_change_reembeds_and_search_answers_throughout` | Pass. 2,000 chunks on model A, then an indexer with model B (paced so the change takes seconds) and a search every 20 ms. All 250 searches returned 5 hits. 244 were answered by model A while B was being built in `chunk_vec_next`, the rest by B after the swap (7.3 s). After the swap there were 2,000 vectors in `chunk_vec`, all `model-b`, with `chunk_vec_next` empty. A chunk's own B vector finds it at distance 0. |
| 6. Cap 1,000: oldest dropped, keyword search still works | `aftersight-embed` `testing16::item6_the_cap_drops_the_oldest_and_keyword_search_still_finds_them` | Pass. 1,500 frames with `vector_cap` 1,000 gave 1,000 vectors and 500 capped, with nothing pending. The newest capped chunk (+499 s) is older than the oldest kept (+500 s). The oldest frame has no `chunk_vec` row, is not returned by vector search even for its own vector, and is found by keyword search for a word only it contains. |
| 7. `InsertFrame` p99 < 50 ms during a 100k-chunk backfill | `aftersight-embed` `testing16::item7_insert_frame_p99_during_a_hundred_thousand_chunk_backfill` (ignored, slow) | **Pass after a fix: p99 10.1 ms** (median 7.8, max 89.9) over 28,113 live inserts while 100,001 chunks were chunked and embedded (551 s). **The first run failed: p99 255.5 ms, median 185.3 ms.** See below. The test always asserts p99 < 250 ms, and < 50 ms with `AFTERSIGHT_PERF_BUDGET` set, like the retention budget test. |

## What item 7 changed

The first run showed live inserts waiting out the writer's 250 ms frame-batch timer. Retention avoids that: while a retention job is active, the writer flushes a frame batch after 5 ms. Index writes were not treated that way, so each back-to-back index write queued behind a frame batch's full wait. Two changes:

- **Writer** (`crates/aftersight-db/src/writer.rs`). For 2 s after an `IndexChunks` or `IndexVectors` write, the writer uses the 5 ms frame wait (`INDEX_ACTIVE_FOR`), as it does during retention. When the indexer is idle, the 250 ms batching comes back.
- **Cap check** (`0007_semantic`, `index_sql.rs`). `enforce_cap` counted `chunks WHERE embedded_at IS NOT NULL` on every vector write, which is a scan that grows with the index and runs while the writer is held. `index_state` now keeps `vectors` and `next_vectors`, updated by every insert, delete, swap and reset. Partial indexes cover the pending queue (search model and next model), the cap's oldest-first scan, and `skip`. Items 4 and 5 check the counters against the tables.

`0007_semantic` was edited in place, not followed by an 0008. It was added in Prompt 16 and has not been released.

## Notes

- **Indexer throughput.** The indexer embedded about 190 chunks/s both when the test engine was unpaced (item 7: 100,001 in 551 s) and when it was paced at about 290 passages/s (item 3). So per round, the indexer's own work limits throughput, not the model. With the real model on `CoreML`, a 20,000-frame backlog takes under 2 minutes, and new frames are embedded in the next round. It is not a Phase 1 budget item and was not tuned here.
- Item 7's max (89.9 ms) is one sample. p99 is the measure, as in the retention budget.
- Not covered here (reported with Prompt 16): no route yet installs the `text_embed` model, so a real daemon does not run the indexer. `forget_last` and retention do not delete transcripts, a pre-existing gap.
