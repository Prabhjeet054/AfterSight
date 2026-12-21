# ADR 0048: Pseudonymize people and contact details in outbound payloads

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0026". Implemented by P2-12 (pseudonymizer, evals/outbound), with `KeyClass::Pseudonym` from P2-03 and entity names from P2-21.

## Context

The scrubber removes secrets: keys, passwords, card numbers. It leaves names, because names are what make history useful locally ("what did Priya say about the launch?"). Sending those names to a cloud provider ([ADR 0047](0047-redact-first-cloud.md)) tells the provider who the user talks to and about whom. Removing names entirely makes answers useless ("someone said something"). Replacing them with stable tokens keeps the structure of the conversation while hiding identities.

## Decision

1. `cloud.pseudonymize` is **on by default**. Before a payload leaves, the pseudonymizer replaces:
   - person names, from the entity store and a local NER pass;
   - email addresses and phone numbers that survived the outbound scrubber;
   - optionally organization names (setting).
2. Tokens look like `[PERSON_7]`, `[EMAIL_2]`. The number is derived from `HMAC-SHA256(pseudonym_key, normalized value)`, truncated, so the same person gets the same token everywhere within a request, and two different people collide with negligible probability (tested over 10,000 random pairs).
3. `pseudonym_key` is `KeyClass::Pseudonym`, derived from the master key (P2-03).
4. **The reverse map lives only in memory for that request.** It re-hydrates the answer for local display and is then dropped and zeroized. It is never sent, logged, stored, exported, or put in the ledger. The ledger records only the count of pseudonyms.
5. The preview shows the payload **after** pseudonymization, with tokens highlighted, so the user approves exactly what the provider sees. The chat view can toggle between re-hydrated names and what the provider saw.
6. `evals/outbound` measures leak rates per category (target 0 for secrets, at most 1% for PII categories) and answer utility on QA cases.

## Consequences

- Providers see conversation structure without names. Answers that need a name are re-hydrated locally.
- **Pseudonymization is not anonymization.** Context can identify a person: a job title, a unique project, "my sister", a quoted email signature, a meeting title (T48). The preview is the user's chance to remove such items; we do not claim more.
- Names the NER model misses, and names written unusually (initials, nicknames, other scripts), can pass through. The eval reports the rate.
- Tokens are stable within a request only. Making them stable across requests would let a provider link people across conversations.

## Alternatives

- **Remove names entirely.** Rejected: answers lose meaning; users would turn the feature off.
- **Stable tokens across requests (persistent map).** Rejected: enables cross-request linkage by the provider and creates a stored mapping that is itself sensitive.
- **Fake but realistic replacement names.** Rejected: the model may treat them as real people, and users reading the preview cannot tell what was replaced.
- **Rely on the provider's own PII filtering.** Rejected: happens after the data has left.
