# Audio through storage and the API (Phase 1 Prompt 13)

What Testing prompt 13 asks for, the test that answers each item, and what it found. Run them with:

```sh
cargo test -p aftersight-db --lib audio_read
cargo test -p aftersight-api --lib meeting_routes scope
cargo test -p aftersight-api --test contract
cargo test -p aftersight-daemon --test audio_api
cargo test -p aftersight-daemon --lib audio_events_carry
```

`crates/aftersight-daemon/tests/audio_api.rs` runs items 1 to 7 against the real server over the Unix socket. It seeds 50 meetings, 100 audio chunks, 5,000 transcript segments with two speakers each (with stored voiceprints), one screen frame, and real encrypted Ogg/Opus for two meetings. Requests are paced under the per-token rate limit; the limit is not raised.

| Item | Test | Result |
| --- | --- | --- |
| 1. 50 meetings / 5,000 segments: list, detail, search, pagination match brute force | `audio_api.rs` item 1; `fifty_meetings_and_five_thousand_segments_match_brute_force` (aftersight-db, against raw SQL) | Pass. The meeting list (window, newest first, 7 a page), detail (100 turns in time order, 30 a page, labels `Speaker 1`/`Speaker 2`), search hit sets (`m7` 100, `w3` 700, a unique word 1, none 0) with rank order and no page overlap, the speaker filter, and the empty-query timeline (1,000 segments, newest first) all equal the model of what was seeded. Cursors of the wrong kind, or from another meeting, are 400. |
| 2. Phase 0 `read` token: 403 on `/v1/meetings`; `/v1/search` screen only even with `sources=audio`; no leak beyond 403 | `audio_api.rs` item 2; contract scope sweep | Pass. Every audio route returns the same 403 body as any other scope refusal, for ids that exist and ids that do not. `/v1/search` with `sources=audio`, `screen`, or `screen,audio` returns byte-for-byte what a plain search returns, with no `transcripts` field ([ADR 0026](../adr/0026-token-scope-split.md) Decision 4). A `control` token is also 403; `admin` reads. |
| 3. `read_audio`: transcripts searchable; stream is valid Ogg/Opus, `no-store`, audited; second concurrent stream 429 | `audio_api.rs` item 3 | Pass. The canary is found; the unified search pages screen and audio with one cursor (700 `w3` transcripts, no repeats). The stream body equals the stored Ogg/Opus and decodes (30 s chunk); `Content-Type: audio/ogg`, `Cache-Control: no-store`; an `audio.stream` audit row names the token and chunk. With a 3-minute chunk left unread, the same token's second stream is 429, a different token streams, and the first token streams again after reading. |
| 4. Phase 0 fixture tokens keep their scopes after migration | `phase_0_tokens_keep_their_scope_through_the_phase_1_migrations`, `phase_0_scopes_keep_exactly_their_meaning`; `audio_api.rs` item 4 | Pass. A database built with the Phase 0 migrations, with `admin`, `read`, and `control` tokens, keeps every stored scope through the Phase 1 migrations, and `read`/`control` permit neither `read_audio` nor `chat`. `GET /v1/tokens` lists grants as stored; a non-canonical grant is refused. |
| 5. Hostile FTS input against transcripts | `audio_api.rs` item 5; `bad_pages_and_hostile_queries_are_refused_or_literal` | Pass. The Phase 0 list (`NEAR(a b)`, `text:foo`, an unterminated quote, `*`, `a OR b`, emoji, Arabic, a closing-paren injection, an SQL comment) returns 200 as literal text; NUL and a 600-character query are 400 from the handler, and 10 KiB is refused by the server's header limit (431). No answer is a 500 or names SQL or FTS5. |
| 6. No float array longer than 32 values; 500 websocket events carry no text | every response in `audio_api.rs` and `contract.rs` is scanned; `response_types_have_no_embedding_field`; `audio_api.rs` item 6; `audio_events_carry_ids_and_labels_only` | Pass. Voiceprints are stored for every speaker and no response carries a float run over 32. A serde test checks no response type has an embedding, vector, or voiceprint field, and the OpenAPI document has no `embedding` property. 500 audio and meeting events reach a `read_audio` socket with only ids, numbers, and static labels; a `read` socket receives none of them. |
| 7. Meeting forget removes rows, FTS hits, media; raw grep of DB+WAL for a spoken canary finds nothing after checkpoint | `audio_api.rs` item 7; `a_forgotten_meeting_leaves_no_rows_hits_or_raw_bytes`; `forget_leaves_no_canary_bytes_in_an_unencrypted_copy_of_the_schema` | Pass. `POST /v1/meetings/{id}/forget` (control) removes the meeting, its chunks, transcripts, and search hits; its files are gone; it is audited; the WAL is empty afterwards. See the note on the raw grep below. |

## Findings

- **The raw grep cannot fail on `capture.db`.** The database and WAL are SQLCipher-encrypted, so a grep for the canary finds nothing whether or not it was deleted. Item 7 therefore also runs the production forget, index merge, and checkpoint on an *unencrypted* database with the same schema and pragmas. There, a raw grep does see what is left.
- **FTS5 `delete` left the words in the index (fixed).** On that unencrypted copy, deleting a meeting whose segments sat in older index segments left the canary in `transcript_fts_data` and in the file: an FTS5 `delete` on an external-content index only writes a tombstone. Forgetting a meeting now merges the transcript index (`optimize`) before the checkpoint, and the test asserts both the residue before the merge and its absence after. A screen-history forget had the same pattern and now merges `frame_text_fts` too.
- **Files waited for the lifecycle loop (fixed).** A meeting forget queued its audio files but only the next lifecycle pass unlinked them. If the hour also held other meetings, its key was not shredded, so the files stayed readable until then. The forget now unlinks its queued files before it answers.

## Not covered here

- The audio runtime is attached by Prompt 23, so start, stop, and mute reach a fake runtime in the contract and consent tests. The daemon's `MeetingRuntime` forwards to the meeting controller's `manual_start`/`manual_stop`, which Prompt 11's tests cover.
- MCP has no audio tool until Prompt 25. Until then, an MCP token with `read_audio` reads nothing more than a `read` one.
