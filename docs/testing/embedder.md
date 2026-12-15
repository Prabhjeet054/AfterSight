# The embedder (Phase 1 Prompt 15)

What Testing prompt 15 asks for, the test that answers each item, and what it found. The real-model tests use `multilingual-e5-small` from the eval store, opened through a genuine `VerifiedModelPath`:

```sh
python3 -I evals/embed/fetch_models.py
cargo test --profile eval -p aftersight-embed --lib testing15 -- --ignored --nocapture --test-threads 1
scripts/embed-sandbox-test.sh --real
cargo bench --profile eval -p aftersight-embed --bench embed
```

The `eval` profile is release optimisation with debug assertions, which the test model key needs. Measured on an M3 Pro, macOS 27.2, 2026-12-15, with the default provider (`CoreML` with fixed shapes) unless a row says otherwise.

| Item | Test | Result |
| --- | --- | --- |
| 1. Known pairs: 20 triples ordered | `testing15::item1_twenty_known_triples_are_ordered` | Pass, 20/20. The triples include German, Spanish, and Japanese queries against English passages, and paraphrases with little word overlap. The smallest margin, 0.031, is "fix the failing CI build" against a passage about a red pipeline; the largest is 0.169. Near cosines 0.76 to 0.88, far 0.64 to 0.80: e5 scores are compressed, so ranking, not an absolute threshold, is what search can rely on. |
| 2. 100 runs: identical vectors | `testing15::item2_hundred_runs_give_identical_vectors` | Pass on both paths, CPU and `CoreML`: four passages (one longer than 256 tokens, so it takes the CPU path) and one query, 100 runs, bitwise identical. Also `real_tests::same_text_gives_bitwise_identical_vectors_alone_or_in_any_batch`: identical alone, in a batch, and reordered. |
| 3. 100 KB input: cut by tokens, no panic, UTF-8 boundary | `testing15::item3_a_100_kb_input_is_cut_by_tokens_on_a_char_boundary` | Pass for mixed scripts with combining marks and emoji (138 KB), 4-byte emoji with no spaces (102 KB), and ASCII (105 KB). Each is cut to exactly 512 tokens, ending in `</s>`. The last kept token ends on a char boundary, and the kept text is a prefix of the input (2.0 to 3.1 KB of it). Each embedded in 0.16 to 0.40 s. |
| 4. A raw fake PEM block is refused | `testing15::item4_a_raw_fake_pem_block_is_refused_by_the_real_embedder`; unit tests in `tests` | Pass. A raw RSA block is refused with `Unscrubbed { index: 1, label: "PRIVATEKEY" }`, and the error does not contain the key text. No inference ran (the batch count is unchanged), and the same block's scrubbed form is embedded. The unit tests cover seed phrases, provider keys, and `api_key = …`, and show already-redacted text passes. |
| 5. Network denied (`sandbox-exec`) | `scripts/embed-sandbox-test.sh --real` | Pass. The sandbox's control connection is refused with `EPERM`. Under `(deny network*)`, loopback included, all 13 unit tests and the 8 real-model tests pass: items 1 to 4, determinism, CPU against `CoreML` agreement, and truncation, with `CoreML` compiling and running. |
| 6. At least 200 passages/s at 128 tokens on an M1 with `CoreML`, or an ADR | `benches/embed.rs` (criterion) | **M3 Pro: 281.9 passages/s** with `CoreML` (290.9 in the Prompt 15 run); CPU 29.8/s at 2 threads, 49.0/s at 4. **No M1 was available:** the deviation is recorded in [ADR 0036](../adr/0036-embedding-engine.md#consequences), with the pending M1 run and the fallbacks if it falls short. |

## Notes

- Item 1's margins say the model separates topics well, but cosines sit in a narrow band (0.64 to 0.88). Hybrid ranking (Prompt 17) should normalize semantic scores, not threshold them.
- The sandbox run includes the `CoreML` compile (about 32 s each time an embedder loads): it needs no network.
- Not covered here: resident memory, over budget at about 1.56 GB with the model loaded ([ADR 0036](../adr/0036-embedding-engine.md#consequences), PERF_BUDGET).
