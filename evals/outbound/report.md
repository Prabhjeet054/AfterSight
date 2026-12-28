# evals/outbound report (P2-12)

Run on 2026-12-27, macOS, `cargo test -p aftersight-scrub --test outbound_eval -- --nocapture`.

200 secrets and 780 PII values (750 with a target, 30 informational) planted in 300 payloads.

| kind | category | planted | leaked | leak rate |
|---|---|---:|---:|---:|
| pii | blocked | 50 | 0 | 0.00% |
| pii | email | 50 | 0 | 0.00% |
| pii | iban | 50 | 0 | 0.00% |
| pii | internal_host | 50 | 0 | 0.00% |
| pii | ip | 50 | 0 | 0.00% |
| pii | national_id | 50 | 0 | 0.00% |
| pii | person | 300 | 1 | 0.33% |
| pii | phone | 51 | 0 | 0.00% |
| pii | postal_address | 50 | 0 | 0.00% |
| pii | user_path | 49 | 0 | 0.00% |
| pii_unlisted | person | 30 | 30 | 100.00% |
| secret | anthropic_key | 17 | 0 | 0.00% |
| secret | aws_key | 17 | 0 | 0.00% |
| secret | card_number | 16 | 0 | 0.00% |
| secret | connection_string | 16 | 0 | 0.00% |
| secret | gcp_key | 17 | 0 | 0.00% |
| secret | github_token | 17 | 0 | 0.00% |
| secret | jwt | 17 | 0 | 0.00% |
| secret | openai_key | 17 | 0 | 0.00% |
| secret | password | 16 | 0 | 0.00% |
| secret | private_key | 16 | 0 | 0.00% |
| secret | slack_token | 17 | 0 | 0.00% |
| secret | stripe_key | 17 | 0 | 0.00% |

QA utility: **50/50** answers correct after re-hydration.

## Findings and fixes during P2-12

The first run failed the targets, and the eval did its job:

- **IBAN 38%**: French and Dutch IBANs grouped with a short last group
  (`NL32 ABNA 3481 1429 68`) passed the Phase 0 detector. Added an outbound
  IBAN detector: any grouping, the longest prefix that passes mod-97.
- **Phone 20%**: `+91 98765 15823` was not recognized. Added an
  international phone detector (`+`, 8 to 15 digits, any grouping).
- **Person 3.7%**: two given names were missing from the local name list.
  Added them with about 40 other common names from many languages.
- An IP address that the Phase 0 phone pattern also matched was
  pseudonymized as a phone. The IP label now wins an overlap (Phase 0's own
  label order is unchanged).

## What this does not show

- **Names the pipeline cannot know leak.** A person who is neither in the
  entity store nor in the local given-name list, and is not preceded by an
  honorific, is sent as written: `pii_unlisted` is 100%. The preview is the
  user's control for this; a model-based name pass is P2-20. ADR 0048 says
  so.
- The one `person` leak is a surname shared by a listed person and an
  unlisted one in the same text.
- Pseudonymization is not anonymization: context (job titles, projects,
  "my sister") can identify a person (T48). The eval does not measure that.
- The corpus is synthetic and English-heavy. Other scripts, initials and
  nicknames are not covered.
