# evals/outbound

Leak and utility measurement for the outbound pipeline (P2-12,
[ADR 0047](../../docs/adr/0047-redact-first-cloud.md),
[ADR 0048](../../docs/adr/0048-pseudonymization.md)).

## What it checks

- `cases/payloads.jsonl`: 300 synthetic context items (screen text, chat
  turns, transcript segments). Each carries 2 to 5 planted values: secrets
  (API keys and tokens of 12 kinds, passwords, connection strings, card
  numbers, private keys) and PII (people, emails, phones, postal
  addresses, IBANs, national ids, IPs, internal host names, home-directory
  paths, block-listed terms). About half the people are passed as known
  names, as the entity store would; the rest must be found by the local
  name pass.
- `cases/qa.jsonl`: 50 questions whose answer is a fact sitting next to
  planted PII, some of them a person's name.
- `cases/block_list.json`: the `cloud.block_list` the harness uses.

The harness, `crates/aftersight-scrub/tests/outbound_eval.rs`, sends every
case through `OutboundPayloadBuilder` (strict scrub, the outbound detectors,
the block list, pseudonymization) and checks the text that would be sent:

- A value leaks if it appears as written, or, for names, any part of three
  or more letters appears as a word; for numbers (phones, cards, IBANs,
  national ids), if its last seven digits appear in a run of digits and
  separators; for keys, if the body after the prefix appears.
- Targets: **0 secrets**, **at most 1% per PII category**.
- `pii_unlisted` (30 names deliberately outside the local name list and
  never passed as known) is reported **without a target**: it measures what
  the rule-based name pass cannot know.
- Utility: an extractive mock model returns the context item holding the
  question's key; after local re-hydration every one of the 50 answers must
  contain the expected fact or name.

## Run

```sh
python3 -I -B evals/outbound/generate.py      # deterministic; CI diffs the output
cargo test -p aftersight-scrub --test outbound_eval -- --nocapture
```

Planted secrets are synthetic but have real providers' formats, so the
committed cases store each one as `{{secret:<hex>}}` and the harness decodes
it in memory before the pipeline runs. Secret scanners (GitHub push
protection) refuse key-shaped strings, and no such string should be in the
repository even when it is fake. Leak checks run against the decoded value.

Edit `generate.py`, not the JSONL. Results: [report.md](report.md).
