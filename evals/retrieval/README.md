# evals/retrieval

nDCG@10 and Recall@20 for keyword, semantic and hybrid search
(`aftersight-embed::HybridSearcher` over `aftersight-db` hybrid search), with
the real `multilingual-e5-small`.

```sh
python3 -I evals/embed/fetch_models.py
cargo run --profile eval -p aftersight-embed --example retrieval_eval
```

The `eval` profile is release with debug assertions, so the throwaway test key
that installs the cached model through the real `ModelStore` is accepted.
Results are printed as Markdown tables and written, with per-query scores and
top-5 documents, to `evals/retrieval/.cache/results.json` (git-ignored).

## Dataset

Everything is synthetic and hand-written: no real person's data.

- `corpus.json`: a 30-day history of one person's work.
  - 65 labelled screen documents (`screen`): app, bundle id, window title,
    day, time and text. Each comes with its app's chrome text in front, as
    accessibility capture produces.
  - 15 meetings (`meetings`): day, time, app, speakers.
  - 34 labelled meeting turns (`audio`): meeting, offset in seconds, speaker,
    text.
  - Stories (billing bug, offsite, hiring, latency regression, …) span both
    sources, and `x-*` documents are near-miss distractors. One screen
    document is German (`s-de-1`) and one Spanish (`s-es-1`).
- Filler: about 100 frames a day from deterministic templates (mail, Slack,
  browser, editor, terminal, notes, calendar, issues, design), small talk
  around each story meeting's turns, and 15 more small-talk meetings. The
  filler talks about the same products (billing dashboard, release train,
  invoice emails), so it is a hard distractor rather than noise.
- `queries.json`: 100 queries, each with graded labels (2 = the answer,
  1 = related). Types:
  - `lexical` (33): shares the answer's words;
  - `paraphrase` (37): shares none of them, e.g. "when is the billing bug
    release" for "we'll ship the invoice fix on Friday";
  - `mixed` (26): some words shared;
  - `multilingual` (4): English query, German or Spanish answer.

The runner builds a fresh SQLCipher capture database in a temporary
directory: 3,065 frames, 30 meetings, 214 transcript segments, 3,269 chunks.
It indexes them with the real indexer (about 12 s), then asks each query with
`sources = screen + audio` and `limit = 20` in each mode.

## Scoring

- nDCG@10: gain 2^grade − 1, discount log2(rank + 1), normalized by the ideal
  order of the query's labels.
- Recall@20: labelled documents (grade ≥ 1) in the first 20 hits, over all
  labelled documents.
- A hit is the frame or transcript segment the search returns. A
  transcript chunk is one speaker's turn of one or more segments; the hit
  is the segment sharing the most words with the query, or, on a tie (a
  paraphrase shares none), the one with the most words.

## Results

Apple M3 Pro, 2026-12-15, `multilingual-e5-small` (`CoreML` default):

| Mode | nDCG@10 | Recall@20 | p50 ms | p95 ms |
| --- | --- | --- | --- | --- |
| keyword | 0.244 | 0.220 | 1.6 | 2.5 |
| semantic | 0.764 | 0.807 | 122.2 | 128.5 |
| hybrid | 0.828 | 0.880 | 127.0 | 133.5 |
| BM25 any-term (hybrid, alpha 0) | 0.764 | 0.815 | 3.7 | 5.7 |

| Type | Keyword nDCG@10 | Semantic nDCG@10 | Hybrid nDCG@10 | Hybrid Recall@20 |
| --- | --- | --- | --- | --- |
| lexical (33) | 0.679 | 0.903 | 0.981 | 0.970 |
| mixed (26) | 0.000 | 0.787 | 0.903 | 0.865 |
| paraphrase (37) | 0.000 | 0.599 | 0.635 | 0.797 |
| multilingual (4) | 0.500 | 1.000 | 0.858 | 1.000 |

Reading them:

- **Keyword** is Phase 0 search: every word must match. A question in plain
  language ("how do I …") almost never matches every word, so keyword scores 0
  on mixed and paraphrase queries.
- **Hybrid's keyword lists** continue past the all-words matches with BM25
  any-word matches, stop words removed (`search::parse_any`). The fourth row is
  that lexical list alone (hybrid at alpha 0, which needs no query vector).
  It is the fairer lexical baseline: hybrid beats it by 0.064 nDCG@10.
- **Latency** is almost all the query embedding, about 120 ms: one short
  query runs through the `CoreML` session's fixed 32 × 256 input, the cost
  of a full batch (ADR 0036). The database side of hybrid search takes a few
  milliseconds on this corpus. The 1M-chunk budget is measured separately
  ([testing/hybrid-search.md](../../docs/testing/hybrid-search.md)).
- **Known misses.** q001 ("when is the billing bug release") is the
  paraphrase example of Testing 17 item 2. Here its answer is not in the
  top 20 of any mode. The semantic top 20 is 17 calendar filler frames
  titled "billing dashboard sync" (each a separate frame days apart, so
  near-duplicate merging does not join them), a Slack line, a note and a
  source file about the billing dashboard. Without the template filler,
  over the 99 labelled documents alone, the transcript is 2nd in semantic
  and 5th in hybrid (`aftersight-embed` `testing17::item2`). Collapsing
  near-identical hits from different times would help; it is not built.
