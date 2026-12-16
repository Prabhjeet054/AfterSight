# ADR 0034: Meeting detection

## Status

Accepted (Phase 1, Prompt 11).

## Context

`meetings_only`, the default audio mode, records only during a meeting and releases the microphone and the system-audio tap between meetings. Prompt 11 had to settle:
- which signals mean "a meeting", and where they are read;
- when a meeting starts and ends, and how a dropped microphone is told apart from a finished call;
- what happens at a meeting's start and end, with consent checked first;
- how meetings link to audio and frames.

## Decision

### Signals

`aftersight-audio-macos` polls once a second on the `aftersight-meetings` thread, off the audio callback:
- **Microphone use by others.** Core Audio's process objects (macOS 14+) say which processes read an input (`kAudioProcessPropertyIsRunningInput`). Aftersight's own pid never counts. `kAudioDevicePropertyDeviceIsRunningSomewhere` on the default input is a cross-check:
  - when it says nobody records, stale process state is ignored;
  - without process objects, it is the only evidence.
  - Both reads go through the existing audio control threads and their 2 s deadline.
- **Apps.** `NSWorkspace.runningApplications`, plus the owners of on-screen windows. The front app is the owner of the frontmost on-screen window, as in screen capture.
- **Window titles.** Read with `CGWindowListCopyWindowInfo`; without Screen Recording permission they are simply absent. A title is kept only when its app is a listed meeting app or browser, or when the title itself names a meeting. Titles are never logged, and `Debug` output hides them.
- **Browser URLs.** The detector does not walk accessibility trees. Screen capture already reads the front browser's URL and scrubs it; the daemon passes that URL to `BrowserUrls::note` from a wrapper around the screen frame sink (Prompt 23, [ADR 0038](0038-phase1-daemon-wiring-and-audio-supervision.md)). A URL counts for 10 minutes, since the meeting tab need not stay in front.

The app list is a data file, `crates/aftersight-audio/data/meeting_apps.txt`, compiled in and checked by a unit test. It holds:
- **Apps:** Zoom, Teams (new and classic), Webex, FaceTime, and Slack and Discord marked `strict`.
- **Browsers:** each browser's bundle id. Safari also lists `com.apple.WebKit`, because Safari records through WebKit's GPU process.
- **Meeting sites:** `meet.google.com`, `teams.microsoft.com`, `teams.live.com`, `*.zoom.us/wc`, `whereby.com`.
- **Title patterns:** "Zoom Meeting", "Meeting with", "Huddle".

A bundle id also matches its helpers (`us.zoom` covers `us.zoom.xos` and `us.zoom.CptHost`).

### Classification

`classify` is pure. Nothing counts unless another process uses the microphone. Then:
- **App.** A listed app is running and, when the OS names the processes on the microphone, it is one of them. A `strict` app (Slack, Discord) must be named on the microphone, or have a window with a meeting title: these apps stay open all day.
- **Browser.** A listed browser, or its capture process, is on the microphone, and its last scrubbed URL is a meeting site or one of its windows has a meeting title.
- **Title.** Any other app on the microphone with a window titled like a meeting.

The frontmost app's meeting wins over others.

Screen sharing alone, a video with the microphone off, and a dictation app on the microphone are not meetings.

### State machine

`MeetingStateMachine` is given a time and a snapshot and returns transitions. It never reads a clock, so tests and `evals/meetings` drive it exactly as the poller does.

- **Idle → Candidate** when `classify` finds a meeting.
- **Candidate → Active** after 5 s. Started at the first sighting.
- **Active → Ending** when the signals stop. No audio is kept from then on.
- **Ending → Active** when the same app comes back within 60 s: the same meeting.
- **Ending → Idle** after 60 s. Ended at the last sighting.
- A different app's meeting during Ending ends the first meeting and starts a new candidate.

**The back-to-back rule.** Two calls in one app are two meetings only if the microphone was released for more than 60 s; otherwise they are one. The grace period is the hysteresis: a microphone glitch or a quick rejoin never splits a meeting. Its cost is that two calls in the same app less than a minute apart are stored as one.

**Manual override always wins.**
- A manual start makes a meeting at once, and the signals cannot end it.
- A manual stop ends the meeting at once. The call it stopped is not detected again until its signals have been gone for the grace period.
- Both are audited (`meeting.manual_start` and `meeting.manual_stop`, with the token as actor) through the chained audit log.

### Effects (`MeetingController`)

On a start, in this order:
1. **Consent first.** Look up a `meeting_notice` acknowledgement for `consent.jurisdiction` at `MEETING_NOTICE_VERSION` or later.
2. Insert the `meetings` row: the app, the title (scrubbed by the writer, at most 200 characters), the detection reason, and the acknowledgement.
3. Stamp the pipeline with the meeting, then open the gate (`in_meeting`), with `meeting_notice` set only if an acknowledgement was found. Without one, the gate drops the meeting's system audio (`NoMeetingConsent`, counted); the microphone is kept.
4. In `meetings_only`, open the microphone and the tap. `MeetingCapture`, implemented by the daemon, scopes the tap to the meeting app.
5. Emit `MeetingStarted { notice_required }`, so the UI shows the notice (Prompt 12).

`consent_changed` reads the store again: the caller's word is not taken. When an acknowledgement now exists, it records the acknowledgement on the meeting and opens system audio.

If the row cannot be written, the gate stays closed: no row, no recording.

On Ending, the gate closes first. Then `AudioPipeline::cut` ends the chunk in progress with what was heard before, stamped with the meeting.

On the end:
- close the gate;
- cut;
- unstamp;
- release the devices (`meetings_only`);
- set `ended_at`.

The meeting's speaker scope ends once its chunks are transcribed. With `remember_speakers` off, that deletes its voiceprints (ADR 0033).

`AudioGate::check_chunk` lets a chunk heard during a meeting be written after the meeting ended. Pause, lock, mute, exclusion, and `mic_only` still drop it.

A meeting a crash left open ends at its last chunk on the next start (`close_open_meetings`).

### Linking

- **Audio.** `audio_chunks.meeting_id` comes from the chunk's stamp.
- **Frames.** A frame belongs to a meeting by time: `started_at <= ts <= ended_at`, or up to now while it runs (`DbReader::meeting_frames`). There is no new column.

## Consequences

- `evals/meetings` holds 20 scripted timelines, scored on boundaries (start and end each within 30 s). A unit test holds precision and recall at 95% or above.
- Back-to-back calls in one app under a minute apart are one meeting.
- Window titles are read for detection. Only meeting-relevant titles leave the poller, and only the scrubbed title of a detected meeting is stored.
- A browser meeting with no meeting title is found only through the URL from screen capture. With screen capture paused, or the browser excluded from it, such a meeting is found only by its title.
- When the OS cannot say who uses the microphone, any running meeting app plus a busy input counts. This can mistake a dictation app for a call.
- The 5 s confirm period loses the first seconds of each meeting in `meetings_only`.

## Alternatives considered

- **Accessibility URL reads in the detector.** These duplicate screen capture's walk and need Accessibility in a second place. The scrubbed URL capture already has is enough.
- **Calendar events.** Not available offline without new permissions. They are also wrong for ad-hoc calls.
- **Ending at once when the mic drops.** A glitch would split one call into many meetings.
- **A grace longer than 60 s.** This merges more separate calls and keeps the gate's decision open longer.
