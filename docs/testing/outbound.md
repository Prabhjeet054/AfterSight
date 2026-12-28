# Outbound pipeline

This is the run sheet and report for Testing 12. It covers:

- `aftersight_scrub::outbound`: the builder, the outbound scrubber and the pseudonymizer;
- the broker's `send_payload`: preview, grants and budget;
- `evals/outbound`.

The design and what was built are in [ADR 0047 "As built (P2-12)"](../adr/0047-redact-first-cloud.md#as-built-p2-12) and [ADR 0048 "As built (P2-12)"](../adr/0048-pseudonymization.md#as-built-p2-12).

**Status: all seven items pass** on macOS (Apple silicon), 2026-12-28. Every test except the fuzz run is in CI, and none needs a network or a desktop session. The servers are the local HTTPS test servers described in [egress.md](egress.md). **Not run on Linux or Windows.**

```sh
cargo nextest run -p aftersight-scrub -p aftersight-egress -p aftersight-daemon \
  -E 'test(/outbound|pseudonym|payload_e2e|approval::|a_token_serial|compile_fail|cloud::/)'
python3 -I -B evals/outbound/generate.py && git diff --exit-code -- evals/outbound/cases
cargo test -p aftersight-scrub --test outbound_eval -- --nocapture          # item 2 table
cd fuzz && cargo +nightly fuzz run outbound_scrub corpus/outbound_scrub -- -max_total_time=600 -max_len=4096
```

## Results

| Item | Test | Result |
|---|---|---|
| 1. Refusals with stable codes | scrub `outbound::tests::refusals_have_stable_codes`, `transcripts_need_both_the_setting_and_read_audio` | **Pass.** The cases and their codes:<ul><li>local-only app (bundle id matched without case): `AS-OUTBOUND-001`;</li><li>local-only host (`*.bank.example`, with user info and port in the URL): `-002`;</li><li>transcript with `send_audio_transcripts = false`: `-003`;</li><li>image bytes and a `data:image/` URI: `-004`;</li><li>binary and control-character text: `-005`;</li><li>a 384-dimension vector: `-006`.</li></ul>A transcript is refused with `-003` unless the setting is on **and** the caller has `read_audio`; audio-derived entities and chat turns are refused the same way. |
| 2. Secret leak 0; PII ≤ 1% per category | `tests/outbound_eval.rs` over `evals/outbound/cases` (300 payloads, 50 QA) | **Pass.** 0 of 200 secrets leaked, across 12 kinds. The PII categories leak at most 0.33%: `person` has 1 of 300; the other 9 categories have 0. The 1 `person` leak is a surname shared with an unlisted name. QA: 50/50 answers correct after re-hydration. Full table: [evals/outbound/report.md](../../evals/outbound/report.md). `pii_unlisted` is 30 of 30 and has no target, by design; see the residual below. |
| 3. One token across 5 items; no shared token in 10,000 pairs; map unreachable after the request; real names only locally | scrub: `the_same_name_in_five_items_is_one_token`, `different_names_never_share_a_token`, `the_rehydrator_restores_and_is_wiped`, `tokens_differ_across_requests`; egress: `payload_e2e::real_names_are_shown_only_locally`, compile-fail `rehydrator_after_drop.rs` and `rehydrator_clone.rs` | **Pass.**<ul><li>"Priya Raman", "Priya" and "Raman" across 5 items give exactly one `[PERSON_n]`.</li><li>10,000 random pairs, plus 3,000 names in one request, never share a token.</li><li>After `zeroize`, which `Drop` also runs, the map is empty and restores nothing.</li><li>Using the map after `drop`, or cloning it, does not compile (E0382, E0599).</li><li>End to end, the test server received tokens and no name, email or domain; the provider's answer, re-hydrated locally, reads "Priya Raman"; the ledger row holds only `pseudonym_count = 2` and a hash.</li></ul> |
| 4. Received bytes = `payload_text`; removal removes; reused token refused; token A with payload B refused | egress `payload_e2e::the_preview_shows_exactly_what_is_sent_and_removal_removes`, `tokens_are_single_use_and_bound_to_their_payload`, `a_cancelled_preview_sends_nothing_and_is_ledgered`, `e2e::a_token_serial_is_honoured_once` | **Pass.** The SHA-256 of the body the server read equals the approved preview's `payload_sha256`, and so does the ledger's. Approving with the untrimmed hash after removing item 2 is refused, and the trimmed body lacks item 2. Ledger outcomes are `refused_approval` (token A with payload B), `ok`, `refused_approval` (the token reused). A cancelled preview sends nothing and is ledgered `refused_preview`. |
| 5. `max_requests = 3`, so the 4th goes to preview; expired refused; revoked refused within 1 s; every use ledgered | egress `payload_e2e::a_grant_covers_its_requests_then_the_preview_asks`, `expired_and_revoked_grants_are_refused`, `a_grant_covers_only_the_classes_it_names`; daemon `cloud::tests::grants_previews_and_the_budget_against_the_database` (real encrypted DB, websocket event) | **Pass.**<ul><li>Approvals ledgered: `grant:11` ×3, then `preview`; `used_requests = 3`.</li><li>An expired grant covers nothing.</li><li>The request after a revoke falls back to preview, under 1 s after the revoke.</li><li>A grant without class 2 does not cover a transcript.</li><li>The same holds in `egress_grants` through the DB writer.</li></ul> |
| 6. `monthly_budget_usd = 0`: every cloud request refused with the budget code | egress `payload_e2e::the_budget_refuses_cloud_requests`; daemon `cloud::tests` | **Pass.** Every request is refused with `AS-EGRESS-017` and ledgered `refused_budget`, including when a grant would cover it. A non-cloud purpose is not charged. In the daemon, a budget set to 0 in settings takes effect within the 1 s sync and refuses. |
| 7. `outbound_scrub` 10 min, zero crashes | `fuzz/fuzz_targets/outbound_scrub.rs` | **Pass.** 184,729 runs in 601 s, peak RSS 518 MB, 0 crashes. The checks per input:<ul><li>no panic;</li><li>the item's text appears JSON-escaped in the body;</li><li>re-hydrating token-free text changes nothing;</li><li>a second pass changes nothing.</li></ul>An earlier run during P2-12 found a char-boundary panic in the `data:` check. It is fixed, with a unit test and a corpus seed. |

## Residuals (not claimed fixed)

- **Names the pipeline cannot know are sent as written.** These are names that are neither in the entity store nor in the local name list, and have no honorific. The eval measures this as `pii_unlisted` (100%). The preview is the control; a model-based name pass is P2-20 (T48).
- **Wiping on drop is shown, not measured in memory.** The code calls `zeroize` in `Drop`, and the compiler forbids use after drop, but no test scans freed memory: the crate forbids `unsafe`.
- The price table is empty until P2-13, so outside tests no request has a real cost estimate yet.
