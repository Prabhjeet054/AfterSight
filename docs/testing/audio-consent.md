# Audio consent and controls (Testing prompt 12)

What proves each point of Testing prompt 12, and the result of the run on 2026-12-14. The design is in [ADR 0035](../adr/0035-consent-flow-and-audio-controls.md).

## Automated checks

| # | Requirement | Test | Where |
| --- | --- | --- | --- |
| 1 | Fresh install: audio off, no microphone request, no models | `a_fresh_install_has_audio_off_asks_nothing_and_holds_no_models` (real `DaemonAudio`, fresh data dir: no model ready, nothing written); `defaults_validate_and_match_the_snapshot` (`audio.enabled = false`, jurisdiction `unset`); `nothing_prompts_or_downloads_before_i_understand` (no platform call); `only_the_daemon_consent_flow_links_the_audio_backend` (boot asks nothing); `a fresh install: audio off, no microphone asked, no models` | `crates/aftersight-daemon/src/audio_consent.rs`, `crates/aftersight-config/src/tests.rs`, `crates/aftersight-api/tests/audio_consent.rs`, `crates/aftersight-audio-macos/tests/no_prompt.rs`, `apps/desktop/src/components/audio.test.tsx` |
| 2 | Jurisdiction and "I understand" before any permission request; IPC order | Playwright `turning on audio: a jurisdiction and I understand come before any prompt, then each step in order` asserts `audio_consent` → `audio_request_permission:microphone` → `…:system_audio` → `audio_install_models` → `audio_enable`, and no call before; the daemon refuses each step with 409 before consent (`nothing_prompts_or_downloads_before_i_understand`, `the daemon refuses every step before I understand`) | `apps/desktop/e2e/audio.spec.ts`, API and vitest files above |
| 3 | US-CA: banner; before "Recording OK" no system chunks, mic chunks kept; after it system chunks kept | `banner_then_recording_ok_then_dont_record_on_the_real_store` (encrypted store, US-CA rule from LEGAL_AUDIO.md); `without_the_notice_a_meeting_keeps_the_mic_and_not_system_audio`; `the_banner_asks_at_every_meeting_even_after_an_earlier_ok`; Playwright banner test | `crates/aftersight-audio/src/meeting_tests.rs`, `e2e/audio.spec.ts` |
| 4 | "Don't record" deletes chunks, transcripts, FTS rows; shreds the key of a fully covered segment | Same real-store test (0 chunks, transcripts, FTS hits, turns, meetings; 1 hour shredded; later chunks dropped); `dont_record_deletes_the_meetings_audio_text_and_search_rows_and_shreds_its_hour` (an hour shared with another chunk is kept, a late chunk is refused, a new key is made) | `meeting_tests.rs`, `crates/aftersight-db/src/audio_tests.rs` |
| 5 | Indicator in the tray model; hiding it fails validation | `audio_that_can_be_kept_shows_the_badge` (tray model `audio: live`, distinct icon in every screen state); `the_indicator_cannot_be_hidden_while_audio_is_enabled` (AS-CONFIG-051); `the_indicator_stays_and_always_needs_confirmation` (PATCH refused through the API) | `apps/desktop/src-tauri/src/tray.rs`, `crates/aftersight-config/src/tests.rs`, `crates/aftersight-api/tests/audio_consent.rs` |
| 6 | "Always" without re-confirmation fails; with it, audited | `always_mode_needs_its_own_confirmation` (AS-CONFIG-052); `the_indicator_stays_and_always_needs_confirmation` (409, then 200 and an `audio.mode` audit row); Playwright `settings: switching to Always asks again` | config, API, `e2e/audio.spec.ts` |
| 7 | ⌥⌘M mutes within 500 ms; no chunk after the mute timestamp | `mute_keeps_nothing_after_its_timestamp` (real store: no chunk after the mute, recording resumes on unmute); `mute_and_the_meeting_choices_reach_the_runtime` (the `POST /v1/audio/mute` round trip the shortcut makes is under 500 ms and the runtime is muted before it answers); `the_mute_shortcut_defaults_to_option_command_m_and_differs_from_pause` | `meeting_tests.rs`, API test, `apps/desktop/src-tauri/src/shortcut.rs` |

## Run on 2026-12-14

All pass. Logs are in `target/testing12/item*.log`.

| Suite | Result |
| --- | --- |
| Config (defaults, indicator, always, mute shortcut, notice, jurisdictions) | 10 passed |
| Daemon fresh install | 1 passed |
| No-prompt guard | 3 passed |
| API audio consent | 5 passed |
| Audio meeting, persistence, gate | 44 passed |
| DB meetings | 4 passed |
| Tauri tray, shortcut, validation, links | 15 passed |
| Vitest audio | 10 passed |
| Playwright `e2e/audio.spec.ts` (mock build, Chrome) | 6 passed |

## Limits

- **Item 1, models.** The bundled model manifest is not signed yet, so the daemon's model store does not open and could not install anything anyway. The test still shows a fresh data dir gains no file. Rerun it once the manifest is signed.
- **Item 1, microphone.** No test reads the real Microphone permission, because that touches macOS privacy (TCC). A person must check that a fresh daemon start shows no prompt: [macos-audio-mic.md](macos-audio-mic.md), step 5.
- **Item 7, the key press.** The global shortcut itself is registered by macOS and cannot be pressed in a test. What is tested: the default spelling parses as ⌥⌘M, it is bound to mute, and the daemon route it calls mutes within 500 ms. Real capture timing (the in-progress chunk on a real device) is part of the live audio checks.
- **The banner in the real app.** "Recording OK" and "Don't record" reach the daemon's meeting controller only once the audio runtime is attached (Prompt 23). The controller behaviour is tested on the real store above; the route answers 409 until then.
