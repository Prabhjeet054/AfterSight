# Meeting detection eval

`scenarios.json` holds 20 scripted signal timelines (Prompt 11, [ADR 0034](../../docs/adr/0034-meeting-detection.md)). They cover:
- short and long calls;
- back-to-back calls in the same app and in different apps;
- microphone glitches;
- screen sharing only;
- YouTube with the microphone off, and with a dictation app on it;
- Google Meet, Teams, and the Zoom web client in browsers;
- a Slack huddle and a FaceTime call;
- an OS without process information;
- a manual start and stop.

The runner replays each one through `MeetingStateMachine` at one poll per second. A segment covers `[from, to)` seconds, and uncovered time is quiet. A detected meeting matches an expected one when its start and end are each within 30 s.

```
cargo run -p aftersight-audio --example meeting_eval
```

It prints each scenario and the totals, and exits non-zero below 95% precision or recall. The unit test `meeting_tests::the_meeting_eval_holds_95_percent_boundary_precision_and_recall` runs the same file in CI.

The timelines are synthetic. They test the decision logic and the timing rules, not the OS signal reads, so scripted boundaries come out exact. A real call adds up to one poll (1 s) at each end. The manual macOS test in Testing 11 measures real detection.

**The back-to-back rule.** Two calls in one app are two meetings only if the microphone was released for more than 60 s; otherwise they are one.
