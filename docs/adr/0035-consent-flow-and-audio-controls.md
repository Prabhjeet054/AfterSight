# ADR 0035: The consent flow and the audio controls

## Status

Accepted (Phase 1, Prompt 12). Implements [ADR 0021](0021-audio-off-by-default-and-consent.md).

## Context

ADR 0021 says what must be true: audio off by default, on only through a consent flow, a per-meeting notice in all-party places, a visible indicator, mute, and "Don't record this meeting". Prompt 12 had to decide where each rule is enforced, so that a UI bug, a script with an admin token, or a race at a meeting's start cannot get around it.

## Decision

**Rules from the legal table.** `aftersight-config` parses [LEGAL_AUDIO.md](../LEGAL_AUDIO.md) at compile time (`jurisdiction.rs`). `one_party` rows are one-party; `all_party`, `mixed`, and `unclear` are all-party. An unknown sub-national code falls back to its country's row, and an unknown country is all-party. `consent.meeting_notice` can be `by_jurisdiction` (default) or `always_ask`; an environment variable may only set `always_ask`.

**The daemon enforces the order, not the UI.** `POST /v1/audio/consent` ("I understand": jurisdiction, mode, text version, and `confirm_always` for Always) opens a 30-minute consent window. Without an open window the daemon answers 409 to the permission request, the model install, and enable. Enable also needs the microphone `authorized` and the models installed. It then writes the `audio_enable` consent ack and sets `audio.enabled`, the jurisdiction, the mode, and `ui.show_menu_bar_indicator = true` in one settings change. Every step, refused or not, is in the audit chain.

**Validation.** `audio.enabled` with `ui.show_menu_bar_indicator = false` is invalid (AS-CONFIG-051). `audio.mode = always` needs `consent.always_mode_version` ≥ the current always-mode notice (AS-CONFIG-052); only an Always consent with `confirm_always` (at enable, or through `POST /v1/audio/mode`) sets it. `notice_text_version` below the current notice is invalid (AS-CONFIG-041), so changing the notice makes everyone acknowledge again.

**The meeting notice lives in the gate.** At a meeting's start the controller works out the notice for the jurisdiction and level:

- *Banner* (all-party, or `always_ask`): the meeting starts with system audio closed, whatever acks exist. "Recording OK" writes a `meeting_notice` ack, reads it back (acked at or after the meeting's start), and only then marks the meeting as noticed in the gate. Microphone chunks are kept throughout.
- *Reminder* (one-party): the `audio_enable` ack covers the meeting. With no such ack, system audio stays closed.

The gate keeps a system chunk only if the meeting it was heard in is the meeting that was noticed, so a chunk that arrives late, after the meeting ended or another started, cannot borrow the wrong consent.

**"Don't record this meeting".** The gate closes first (drop reason `MeetingDeclined`), then the pipeline drops the chunk in progress, then (in `meetings_only`) the devices are released. One database transaction deletes the meeting's chunks (files queued for deletion), transcript segments with their search rows, speaker turns and voiceprints, and the meeting row. An audio hour left with no chunks has its key shredded and a new key made for the rest of the hour. A chunk that arrives later fails the foreign key and is never written.

**Mute.** `POST /v1/audio/mute` closes the gate before it answers, and drops the chunk in progress, so nothing heard after the mute is kept. The mute is a daemon state, not a setting; it is audited, and replayed into the runtime when the runtime attaches. The desktop registers ⌥⌘M (`ui.mute_audio_shortcut`, must differ from the pause shortcut, AS-CONFIG-026/027) and calls the daemon; the tray has a Mute item too.

**Indicator.** The tray asks `GET /v1/audio` with each health poll. While `recording_possible` (enabled and not muted) the icon is the screen state's icon with a waveform badge (`tray-*-audio.png`, drawn by `scripts/make_tray_audio_icons.py`), the menu says "Audio: recording", and the tooltip says so.

**Permissions from the daemon.** The prompts come from `aftersightd`, the process that records, through `aftersight-audio-macos`, and only from `crates/aftersight-daemon/src/audio_consent.rs`. `tests/no_prompt.rs` allows that one file and nothing else, and checks that `boot.rs` asks for nothing. macOS has no way to read the system-audio permission without recording, so the daemon reports it as `not_requested`, `requested`, or `unsupported` (below macOS 14.2).

**Models.** The flow installs the VAD and the chosen speech model through the signed manifest (S14). Until a maintainer signs the bundled manifest, install fails closed and the flow says so.

## Consequences

- A script with an admin token can run the same steps the app runs, but it must send `understood: true` with the current text version, and the audit chain shows it. That is the same trust as the app itself (same user, ADR 0021's residual risk).
- Every meeting in an all-party place starts with only the user's voice. A user who never looks at the banner loses the other side of the call, the intended direction of error.
- The meeting decision routes answer 409 while no audio runtime is attached: before audio starts and after it stops ([ADR 0038](0038-phase1-daemon-wiring-and-audio-supervision.md)). Mute is kept in the daemon meanwhile and applied when it attaches.
- The banner is in the app window. If the window is closed, the meeting is still recorded mic-only until the user opens it and chooses.

## Alternatives

- Checking the order only in the desktop app. Rejected: the API is reachable with any admin token, and the order is the point of the flow.
- Reusing the `audio_enable` ack for every meeting in all-party places. Rejected: consent there is per conversation.
- A notification with action buttons instead of an in-window banner. Deferred: it needs the notification permission, one more prompt, and the window banner works without it.
