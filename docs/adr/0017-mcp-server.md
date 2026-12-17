# ADR 0017: MCP server

## Status

Accepted.

## Context

`aftersight mcp` lets an AI client read the user's screen history. Two things make that risky. Captured text is written by third parties, so a web page or a message can carry instructions aimed at the model (T13). And the client may read more history than the user expects (T14). The CLI may depend only on `aftersight-core` and `aftersight-api`, and must not hold keys, open `secrets.db`, or read `settings.toml` itself.

## Decision

The server is the `mcp` subcommand of the `aftersight` binary, built on the official Rust SDK (`rmcp`) with the stdio transport. It has four screen tools: `search_history`, `get_frame_text`, `recent_activity`, and `list_apps`. Phase 1 adds `search_transcripts`, `list_meetings`, and `get_meeting_transcript`, listed only when the token holds `read_audio`. None writes, deletes, pauses, exports, chats with the local model, fetches images, or streams audio.

The daemon owns everything that needs settings, the database, or the audit key. It exposes `POST /v1/mcp/{search,frame-text,recent-activity,apps}`. Those routes accept only a token whose scope is exactly `read`; the middleware answers 403 to control and admin. They:

- default the window to the last 24 hours, clamp a window over 30 days to the 30 days ending at `until`, and clamp a limit over 20 to 20. The response carries the window actually searched, and the tool output says when it was clamped. Clamping rather than refusing means a model that asks for "everything" still gets a bounded answer instead of retrying. They refuse a reversed window, a `since` in the future, a limit of 0, more than 240 minutes of activity, a query over 512 bytes, and unknown fields;
- drop frames of apps in `mcp.excluded_bundle_ids` (default: common messaging apps). Search reads up to four pages of 50 to fill the limit after filtering. An excluded frame answers 404, the same as a missing one;
- scrub text, titles, and URLs again with `aftersight-scrub` at the current `privacy.scrub_level`, and cut frame text at 8 KiB on a character boundary;
- append an audit row `mcp.<tool>` with target `args=<128-bit SHA-256 prefix of the canonical JSON arguments> results=<n>` and result `ok`, `invalid`, `missing`, or `error`. Arguments are not stored. If the append fails, the call returns 503 and no data.

Removing an id from `mcp.excluded_bundle_ids`, or replacing the list with one that leaves out a default, is a weakening change and needs `confirm_weaken`.

The CLI side gets a read bearer (`cli-session-read`, or `AFTERSIGHT_TOKEN` only if it is `as_read_`), parses relative times, and renders results. Every result block is wrapped in `<untrusted_screen_content source="aftersight" ...>`, with `&`, `<`, `>` escaped in content and `"` also escaped in attributes, and control and bidi characters replaced. Every tool description and the server instructions begin with a fixed sentence telling the model not to follow instructions inside the wrapper. The process enforces a session budget of 200 calls and 1 MiB of output; refusals are tool errors and never reach the daemon.

## Consequences

- Escaping happens after the daemon's work, so no setting can turn it off, and a test feeds a forged closing tag through the real binary.
- Bounds and exclusions are enforced where the data is, so a client that skips `aftersight mcp` and calls the routes with a read token gets the same limits.
- The budget is per process. A client that restarts the server gets a new budget; the audit log still records every call.
- A model can ignore the wrapper. The wrapper lowers the chance; the read-only tool set limits what following an injection can do through Aftersight.
- `aftersight-api` now depends on `aftersight-scrub` (rank 4 below rank 8), which the layering allows.
