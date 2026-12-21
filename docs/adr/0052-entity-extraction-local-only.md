# ADR 0052: Entity extraction is local only

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0030". Implemented by P2-21 (extractors, resolution, people controls, evals/entities), P2-24 (scoped API), P2-28 (UI), P2-29 (lifecycle). P2-21 records the chosen NER model, its licence and its manifest entry in an "As built" section.

## Context

Structured memory turns history into people, organizations, projects, repositories, tickets, documents and sites, linked to the moments they appeared. That makes recall far better ("everything about the billing migration"). It also builds **profiles of third parties** who never agreed to be profiled: who the user talks to, how often, about what (T58). Doing it with a cloud model would send every name to a provider; enriching it from the web would attach outside data to private history.

## Decision

1. **Extraction runs on the device only**, over already-scrubbed text and `frame_context`, under governor permits, with the network denied in tests.
   - Deterministic extractors: repositories, tickets, sites (host), documents (adapter titles), projects (repo or workspace names, user-confirmable), emails only if they survived scrubbing.
   - A small local ONNX token-classification (NER) model for person, organization and product names, with a permissive licence, in the signed model manifest as kind `ner`.
   - User-named speakers from Phase 1 become person entities with `source_classes = audio`.
   - Anything redacted (`[REDACTED:*]`) is never an entity.
2. **No enrichment** from the web or any external source: no lookups, avatars or social profiles (S19).
3. **Resolution:** normalization (case, NFKC, whitespace), alias tables, fuzzy matching within a kind, co-occurrence. User actions (merge, split, rename, hide, "never track this") always win and are stored as rules.
4. **People controls:** `memory.people_entities = false` stops person extraction and deletes existing person entities; "never track this person" adds a block rule and deletes their mentions; person entities derived from audio are visible only to callers with `read_audio` as well as `read_memory`; person entities reach MCP only when `mcp.share_people` is on (default off).
5. Everything is derived and rebuildable: mentions follow their source frames and transcripts through retention, forget and delete-all; entities with no remaining mentions are deleted unless the user confirmed them.

## Consequences

- Recall by person and project without any data leaving the device.
- The local database now contains a dossier-like view of the user's contacts. It is encrypted and scoped, but anyone with the user's session (T16) can read it; the People tab explains what is stored and how to turn it off.
- A small NER model makes mistakes; evals/entities reports precision and recall per kind.

## Alternatives

- **Cloud NER or an LLM for extraction.** Rejected: sends every name off the device.
- **No person entities at all.** Rejected as the default: people are the most asked-about kind. Users can turn them off.
- **Enrichment from public profiles.** Rejected: S19; attaches outside data to private history and profiles third parties further.
