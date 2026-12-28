# Cloud speech to text

This is the run sheet and report for Testing 14: cloud speech to text per meeting (P2-14), tested against a mock provider, plus one real call per provider. The design and what was built are in [ADR 0049 "As built (P2-14)"](../adr/0049-cloud-stt-per-meeting.md#as-built-p2-14).

**Status, macOS (Apple silicon), 2026-12-28:**
- **Items 1–6 pass, and so does the backlog check.** They need no network and run in CI (`cargo nextest run --workspace`).
- **The real calls (one per provider) are written but not yet run.** They need the maintainer's own keys.
- **Linux (Fedora 45, aarch64 VM), 2026-12-28: pass.** The daemon's 8 (items 1–6, the backlog check, the switch test), the audio cloud tests (12) and the broker's audio tests (5), with inotify behind the watcher. It ran under plain `cargo test --test-threads=1` (the VM has no nextest).
- **Windows: not run.** The daemon and audio crates and their tests type-check for `x86_64-pc-windows-msvc`.

**The rig** (`crates/aftersight-daemon/src/cloud_stt_e2e_tests.rs`) runs one scripted meeting through real code:
- the meeting controller (US-CA, all-party, banner) and the audio gate in `always` mode;
- the energy VAD, the chunker and the pipeline;
- the encrypted store (SQLCipher, sealed audio files);
- the daemon's switch (`DaemonMeetingCloudStt`) and router (`CloudSttRoutes`);
- the secret store and the egress broker, writing the database ledger.

Only the microphone (a scripted source), the local engine (canned text) and the provider are stand-ins. The provider is the `aftersight-models-testkit` HTTPS host at `api.provider.test`, speaking Deepgram's wire format. A second, OpenAI-format provider is configured on the same host, and it answers if asked.

The timeline is 80 s:
- **Speech pattern:** every 5 s, 1.5 s of speech, a 550 ms pause, 1.95 s of speech, and 1 s of quiet. The quiet is noise at about 0.01, below the VAD's threshold.
- **0–20 s:** no meeting.
- **20 s:** the meeting starts.
- **25 s:** the banner's switch is tried before "Recording OK".
- **30 s:** "Recording OK", then the switch.
- **60 s:** the meeting ends.
- **60–80 s:** no meeting.

The speech-to-text step runs after every chunk is stored, as the worker would, so "after the opt-in" and "after the end" are exact. A watcher sees every file written under the data directory and under a private `TMPDIR`, set for the test process.

```sh
cargo nextest run -p aftersight-daemon -E 'test(cloud_stt)'          # items 1–6, the backlog check, the P2-14 switch test
cargo test -p aftersight-daemon --lib cloud_stt -- --test-threads=1    # the same without nextest
cargo nextest run -p aftersight-audio --features cloud-providers -E 'test(cloud::)'   # request shapes, parsing, pipeline routing
cargo nextest run -p aftersight-egress -E 'test(audio_e2e)'          # broker: meeting approvals, refusals, ledger
```

## Results

| Item | Test | Result |
|---|---|---|
| 1. No per-meeting opt-in: zero `cloud_stt` ledger rows | `without_the_meeting_opt_in_nothing_reaches_the_provider` | **Pass.** Everything else is ready: provider, key, model, price, budget, and "Recording OK" given. The meeting keeps at least 6 speech chunks, with more before and after it (asserted). The result:<ul><li>0 `cloud_stt` ledger rows and 0 requests;</li><li>no chunk handed to a cloud client;</li><li>every chunk transcribed by the local engine.</li></ul> |
| 2. With the opt-in: only that meeting's speech chunks, matching the VAD output; nothing after the meeting ends | `with_the_opt_in_only_that_meetings_speech_chunks_are_sent` | **Pass.**<ul><li>**Which chunks:** the ids sent equal, in order and once each, the meeting's chunks recorded from the opt-in on (start time at or after it). Chunks from before the meeting, from the meeting before the opt-in, and after it are all transcribed locally.</li><li>**What audio:** each request body is byte for byte the WAV rebuilt from the chunk's VAD spans: cut to the first and last span ± 200 ms, and every sample outside a padded span zeroed. At least one sent chunk has two spans, with more than 1,000 non-silent samples between them that were zeroed.</li><li>**Duration:** the ledger's `audio_ms` equals the VAD-derived length, which is shorter than the chunk.</li><li>**Ledger:** one row per chunk, with `bytes_out` = body length, the provider id, data class 16 (audio) alone, approval `meeting:<id>` and outcome `ok`. The key is never in a row, and the HMAC chain verifies.</li><li>**After the end:** the post-meeting chunks (at least 3) carry no meeting and stay local. The provider gets no request after the meeting's last chunk. No sent chunk ends after `meetings.ended_at`.</li></ul> |
| 3. Consent: no opt-in before "Recording OK" (all-party); the consent text names the provider | `the_opt_in_waits_for_recording_ok_and_the_consent_text_names_the_provider` | **Pass.**<ul><li>**Before "Recording OK":** the banner shows the switch as unavailable (`consent_required`). Turning it on is refused with `consent_required` even with the warning acknowledged, and nothing is registered with the broker.</li><li>**Text:** the consent message reads "…sends this call's audio to Deepgram…". The warning names Deepgram too; the local consent message does not.</li><li>**After "Recording OK":** the switch turns on, and the banner's message still names the provider.</li></ul> |
| 4. A spoken card number in the returned transcript is stored redacted | `a_spoken_card_number_in_the_cloud_transcript_is_stored_redacted` | **Pass.** Every cloud answer holds `4111 1111 1111 1111`. Every stored `cloud:deepgram` row reads "… my card number is `[REDACTED:CREDITCARD]`", with `redaction_count` ≥ 1. The digits appear nowhere, spaced or not, and `transcript_fts` finds no `4111`. |
| 5. Provider down: local fallback, no other provider | `a_provider_outage_falls_back_to_local_and_never_tries_another_provider` | **Pass.** The chosen provider answers 503. The other configured provider would answer 200. The result:<ul><li>each opted-in chunk is tried exactly once, at the chosen provider only;</li><li>0 requests reach the other provider's path;</li><li>the ledger has one `http_503` row per chunk, all with the chosen provider's id;</li><li>every chunk is transcribed by the local engine; `cloud_failed` equals the chunks tried and `cloud_transcribed` is 0;</li><li>no chunk is left pending.</li></ul> |
| Backlog (follow-up, decided after the first run) | `a_backlog_from_before_the_opt_in_stays_local` | **Pass.** Only audio recorded from the opt-in on is sent. Transcription is stalled until the switch goes on, so the meeting's earlier chunks, including those from before "Recording OK", are still waiting at that point. They are transcribed locally; the chunks sent are exactly the meeting's chunks that start at or after the opt-in. Before this change a waiting chunk of the meeting was sent. |
| 6. No plaintext audio file during the upload (filesystem watcher) | `assert_no_plaintext_audio_file`, run by items 1, 2 and 5; `the_watcher_catches_a_short_lived_wav` | **Pass.** Every file the OS reported under the data directory was sealed audio (`.asm`, its atomic temporary) or an encrypted database (`capture.db*`, `secrets.db*`). Nothing at all was written in `TMPDIR`. No file left on disk holds a `RIFF` header or a 64-byte run of any sent body. A `.wav` written and removed at once is caught. |

### Do the tests fail when they should?

Each product change below was made one at a time, the suite run, then the file restored:

| Change to the product code | Caught by |
|---|---|
| Quiet between speech spans not zeroed (outbound builder) | item 2 |
| A chunk whose cloud attempt failed may be sent again (pipeline) | item 5 |
| The consent check accepts any meeting (daemon switch) | items 1, 2, 3, 5 (the switch turned on at 25 s, before "Recording OK") |
| Transcripts stored unscrubbed (pipeline) | item 4 |
| The WAV written to a temporary file and removed during upload (cloud client) | items 2, 5 (watcher) |
| The meeting stamp kept after the meeting ends (meeting controller) | item 2 |
| Chunks recorded before the opt-in offered to the cloud (daemon router) | items 2, 3, 5 and the backlog test |

The first version of the script used exact-zero silence and one speech run per chunk. With it, the "not zeroed" change passed unnoticed, because nothing non-zero lay outside a padded span. The script now has a short pause inside each speech run and low-level noise for quiet.

## Real calls (manual, `#[ignore]`)

`crates/aftersight-daemon/tests/live_cloud_stt.rs`; the steps are in [cloud-providers.md](cloud-providers.md#speech-to-text-p2-14). For item 4 against a real provider, make a WAV that speaks a test card number and set `AFTERSIGHT_LIVE_STT_CARD=1`:

```sh
say -o /tmp/stt-card.wav --data-format=LEI16@16000 "My card number is 4111 1111 1111 1111."
AFTERSIGHT_LIVE_STT_WAV=/tmp/stt-card.wav AFTERSIGHT_LIVE_STT_CARD=1 \
AFTERSIGHT_LIVE_DEEPGRAM_KEY_FILE=<0600 file> AFTERSIGHT_LIVE_DEEPGRAM_MODEL=nova-3 \
  cargo nextest run -p aftersight-daemon --test live_cloud_stt --run-ignored only -E 'test(deepgram)' --no-capture
```

The check: the provider heard the 16 digits, and the Strict scrub the pipeline applies removes them.

| Provider | Result |
|---|---|
| OpenAI (`gpt-transcribe`) | **not yet run** |
| Deepgram (`nova-3`) | **not yet run** |

## Residuals (not claimed)

- **No real provider has been called.** The wire formats are tested against the documented formats the clients were written from.
- **The local engine and the microphone are stand-ins.** Real Whisper or Parakeet, and real capture, are covered by their own testing prompts.
- **The fixture has to vary the transcripts.** The overlap dedupe drops the head of a transcript that repeats the previous chunk's text. A mock that gives the same answer every time loses half its rows that way, which is expected behaviour. The mock provider answers each chunk with a distinct first word.
- **`TMPDIR` is redirected for each run and restored when it ends.** Under nextest (CI) each test has its own process. Under plain `cargo test` the runs take turns (a lock). A test in another thread that makes a temporary file during a run would fail it (a false alarm, never a miss), so use `--test-threads=1` there. The first Linux run found that the redirect was never undone, which broke every later test in a shared process; it is now restored.
- **Windows: not run.**
