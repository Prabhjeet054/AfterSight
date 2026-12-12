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
