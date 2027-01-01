# ADR 0054: Suggestions never act, and notifications carry no content

## Status

Accepted (Phase 2 design, Prompt 02). Plan number: "ADR 0032". Implemented by P2-22 (engine, delivery, evals/episodes), P2-17 (lens suggestions), P2-24 (routes and events), P2-28 (UI), P2-29 (lifecycle).

## Context

Proactive suggestions ("you said you'd send the deck to Sam", "continue the billing refactor?") are useful, and risky in three ways:

1. **Acting.** A suggestion with a "send" or "reply" button lets injected content on screen (T61) or a malicious lens (T49) cause actions in the world.
2. **Leaking.** OS notification centers store notification text outside our encryption, show it on lock screens, and on some systems sync it to other devices (T59).
3. **Nagging.** Too many suggestions train users to ignore or disable everything.

## Decision

1. `memory.suggestions_enabled` is **off by default**.
2. **Suggestions never act.** The only actions are "open the moment", "dismiss", "snooze" and "not useful". There are no send, create, reply or run buttons; a type-level test checks this. Acting agents are Phase 3.
3. **Sources:** deterministic rules first (meeting follow-ups, resume a project, contextual recall), each with citations; optional rephrasing by the local LLM only; lens suggestions (labelled with the lens name, re-scrubbed, plain text, citing ids the lens received).
4. **Delivery:** the in-app panel and a tray badge. An OS notification, when `memory.os_notifications = "generic"`, says only "Aftersight has N new suggestions": no titles, names or snippets (S20). `"off"` disables them. No sound by default.
5. **Limits:** expiry, a daily cap (default 5, lens suggestions included), quiet hours, local feedback tuning per rule.
6. Text is rendered as plain text; markdown links and images are inert.
7. Suggestions are derived data: deleted when their cited sources are forgotten, and after 30 days regardless.

## Consequences

- The worst case of a bad or injected suggestion is misleading text the user can dismiss, not an action.
- Generic notifications are less useful than rich ones; that is the price of keeping content out of the notification store.
- Lenses that want to "do" something can only suggest it, which limits what lenses can offer in Phase 2.

## Alternatives

- **Rich notifications with the suggestion text.** Rejected: S20; the notification store is outside our encryption and visible on lock screens.
- **Actions behind a confirmation dialog.** Rejected for Phase 2: confirmation fatigue, and injected text can be persuasive. Revisit with acting agents in Phase 3.
- **LLM-generated suggestions from scratch.** Rejected as the primary source: harder to explain and evaluate; rules give citations and a "why am I seeing this".

## As built (P2-17, lens suggestions)

Lens suggestions are inserted by the lens host (`suggest.emit`). Each is re-scrubbed, reduced to plain text (markdown images and links become their text, tags are dropped), labelled "from <lens name>", must cite ids the lens received, is stored with `source = 'lens:<id>'`, and expires after 30 days. The cap here is **per lens**: `lenses.suggestions_per_day`, default 5, over a rolling 24 hours. The daily cap across all sources in decision 5 belongs to the suggestion engine (P2-22) and counts these rows with the rest. Deleting a lens suggestion when its citations are forgotten is part of P2-29.
