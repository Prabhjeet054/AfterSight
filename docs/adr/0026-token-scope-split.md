# ADR 0026: Token scopes split so existing tokens never gain audio or chat

## Status

Accepted (Phase 1). Plan number: "ADR 0016". Extends [ADR 0014](0014-api-token-and-peer.md).

## Context

Phase 0 has three scopes: `read` (screen history), `control`, and `admin`. Users have handed `read` tokens to MCP clients and scripts on the understanding that they expose screen text. Phase 1 adds new data classes that are more sensitive and involve third parties: transcripts, meetings, speaker labels, audio playback, and chat answers synthesized from all of it. If `read` silently covered them, every existing token would gain access to other people's voices on upgrade, with no decision by the user.

## Decision

1. Scopes become `read`, `read_audio`, `chat`, `control`, `admin`.
   - `read`: screen history only (unchanged meaning).
   - `read_audio`: transcripts, meetings, speaker labels, and audio playback. It does not imply `read`; most callers hold both.
   - `chat`: the ask endpoints. Retrieval for a chat request uses the caller's other scopes: without `read_audio`, no transcript is retrieved or cited.
   - `control`, `admin`: unchanged. `admin` implies every scope, including the new ones.
2. Migration: every existing token keeps exactly its Phase 0 scope. A Phase 0 `read` token gets 403 on `/v1/meetings` and receives only screen results from `/v1/search`, even with `sources=audio`.
3. The desktop app's bootstrap token is `admin` and gains the new scopes by implication. The MCP token stays `read` unless the user explicitly creates one with `read_audio`; MCP lists audio tools only for such a token, and setup docs warn what that exposes to the connected agent.
4. Responses never reveal audio existence to a token that cannot read it: the read-only search path simply has no audio source.
5. Route definitions declare required scopes as a list (`x-aftersight-scope: ["read","read_audio"]`), checked by the auth layer. The OpenAPI contract test covers every operation.
6. Speaker embeddings, text embeddings, and raw model internals are not exposed under any scope.

## Consequences

- An upgrade never widens a token. Users opt in per token.
- Scripts that want transcripts need a new token. That friction is deliberate.
- Scope checks grow from one value to a set; the auth layer and audit rows record the full set.

## Alternatives

- Fold transcripts into `read`. Rejected: silent scope creep on upgrade (threat T42).
- Per-resource ACLs (per meeting, per app). Rejected for Phase 1 as too heavy; per-app MCP exclusions cover the common case.
- Make `chat` imply `read` and `read_audio`. Rejected: a chat-only token would then be a full read token with an LLM in front of it.

## Implementation (Prompt P1-13)

- **Storage, no migration.** A token holds a *grant*: one or more scopes, stored in the existing `api_tokens.scope` column as a canonical comma list in the order `read, read_audio, chat, control, admin` (for example `read,read_audio`). `admin` stands alone; `read` is not listed with `control`, which already implies it. One spelling per grant keeps the stored value unambiguous. The Phase 0 values are valid grants with their Phase 0 meaning, so an upgrade rewrites nothing and widens nothing (tested on a database built with the Phase 0 migrations).
- **Implication.** `admin` permits every scope. `control` permits `read` and nothing new. `read_audio` and `chat` are permitted only when named. `read_audio` does not imply `read`.
- **Bearer.** `as_<prefix>_<id>_<secret>`; the prefix names the grant's strongest scope, with `read_audio` spelled `audio` because `_` separates the bearer's parts. The middleware accepts a bearer only if its prefix matches the stored grant.
- **Routes.** The middleware still enforces exactly one scope per route: `/v1/meetings`, `/v1/meetings/{id}`, `/v1/transcripts/search`, and `/v1/audio/chunks/{id}/stream` need `read_audio`; meeting forget, start, stop, and mute need `control`; speaker rename, merge, and delete need `admin`. `/v1/search` needs `read`, and its `sources` parameter adds transcripts only for a caller that also holds `read_audio`; for any other caller the search has no audio source, and naming one returns the plain screen answer (Decision 4). `x-aftersight-scope` is the list Decision 5 described (search is `["read","read_audio"]`, chat ask is `["chat","read","read_audio"]`). That list is what the answer depends on. It does not raise the scope required to call the route. The audit row names the token; the token row holds its grant.
- **MCP.** MCP routes accept a read-only grant (`read`, optionally with `read_audio`) and refuse anything holding `control` or `admin`. `aftersight mcp` uses the daemon's `read` session unless the user sets `AFTERSIGHT_TOKEN` to a token they created with `read,read_audio`. Audio tools are listed and served only for that grant. `mcp.share_speaker_names` defaults to false, so those tools show `Speaker N` rather than a name the user gave. `mcp.excluded_bundle_ids` also hides meetings held in those apps.
- **Events.** Audio and meeting events on `/v1/events` carry ids, times, counts, and static labels, and are sent only to `read_audio` callers.
- **Forgetting a meeting** deletes its rows, merges the transcript index (an FTS5 `delete` only adds a tombstone, so the words stay in older index segments until a merge), unlinks its files at once, and checkpoints. The same index merge now runs at the end of a screen-history forget.

