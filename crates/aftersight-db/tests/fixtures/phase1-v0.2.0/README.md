# Phase 1 v0.2.0 data directory fixture

A small, synthetic data directory written by the **unchanged v0.2.0 code**
(commit 541d17e: migrations 0001–0009, ASM1 version 2, settings schema 2).
`tests/upgrade_v0_2_0.rs` copies it to a temporary directory and upgrades the
copy in place to the Phase 2 schema. Never open this directory directly: an
open would migrate the committed file.

Nothing here is real user data. It is encrypted with a **test key**:

- Master key: 32 bytes of `0x5A`, loaded with `MasterKey::from_test_bytes`.
- Clock origin `T0` = `1780308000000` (2026-06-01T10:00:00Z). `app_version` = `0.2.0`.

| File | Contents |
|---|---|
| `capture.db` | SQLCipher, migrations 0001–0009, no WAL. Apps Code and Safari; frames 1–3 (text contains `fixturecanary v020`, frame 2 has one `[REDACTED:APIKEY]`); one ended capture session; consent acks (`audio_enable`, `meeting_notice`, US-NY); meeting 1 "Billing sync" (Zoom); audio chunk 1 with transcript 1 (`fixturespoken v020 …`), one scoped speaker with a voiceprint; two text chunks (frame 1, transcript 1) with 384-dim vectors under `multilingual-e5-small`; one chat session with a question and a grounded answer citing frame 1 and transcript 1 (`fixturechat v020`); model `whisper-small` installed; tokens `fixture-read` (`read`, hash `0x11`×32), `fixture-audio` (`read,read_audio`, `0x12`), `fixture-chat` (`read,chat`, `0x13`), `fixture-control` (`control`, `0x14`), `fixture-admin` (`admin`, `0x15`); six chained audit rows. |
| `media/2026/06/01/<segment>/<frame>.asm` | ASM1 version 2, JPEG content type. Plaintext is `FIXTURE-V020-IMAGE-<frame id>`. |
| `media/audio/2026/06/01/<segment>/1.asm` | ASM1 version 2, Opus content type, under the audio root. Plaintext is `FIXTURE-V020-OPUS-1`. |
| `settings.toml` | `schema_version = 2`: audio on (`meetings_only`, US-NY acknowledged), chat off, `mcp.share_speaker_names = true`, JPEG quality 60. |
| `search_baseline.txt` | Keyword, transcript, hybrid and semantic results from the v0.2.0 code over this fixture, one line per search in `tests/common/search_baseline.rs`. The upgrade test must reproduce them exactly. |
| `generate_capture_db.rs.txt`, `generate_settings.rs.txt` | The generators, kept for the record. They were run as ignored unit tests inside a v0.2.0 checkout (`FIXTURE_OUT=<dir> cargo test -p aftersight-db --lib generate_fixture_v020 -- --ignored`, and the same for `aftersight-config`). They are not compiled here. |

`capture.db` is re-allowed in the root `.gitignore`, which ignores `*.db`. It is
about 2 MB because sqlite-vec allocates a whole vector chunk.
Do not regenerate this fixture with newer code: its value is that it was
written by v0.2.0.
