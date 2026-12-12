# ADR 0021: Audio is off by default and gated by consent

## Status

Accepted (Phase 1). The Phase 1 plan calls this "ADR 0011"; that number was already taken by [ADR 0011](0011-screencapturekit.md), so the Phase 1 ADRs are numbered 0021–0028. The mapping is in [ARCHITECTURE.md](../ARCHITECTURE.md#phase-1-adr-numbers).

## Context

Phase 1 records the microphone and system audio. Unlike the screen, audio captures people who never installed Aftersight and never agreed to anything: the other side of a call, colleagues in a room, family in the background. In many jurisdictions recording a private conversation without every party's consent is a crime or a civil wrong ([LEGAL_AUDIO.md](../LEGAL_AUDIO.md)). Voice is also a route to biometric identification (see [Speakers](#speakers) below). A recorder that is on by default, or that a script or environment variable can switch on, puts the user in legal jeopardy without their knowledge.

## Decision

1. `audio.enabled` defaults to `false`. A fresh install and an upgraded Phase 0 install both start with audio off, no Microphone permission requested, and no audio model downloaded.
2. Audio can be turned on only through the desktop consent flow (Prompt 12). The flow explains what is recorded, that other people's voices may be captured, the user's responsibilities for the jurisdiction they pick, and the three modes. It requests Microphone, then system-audio permission, only after an explicit "I understand", and it writes a `consent_acks` row (`kind = audio_enable`, `jurisdiction`, `text_version`).
3. Settings validation refuses `audio.enabled = true` while `consent.jurisdiction = "unset"`. Environment variables can never turn audio on, change `consent.jurisdiction`, or loosen the mode. The CLI `audio enable` refuses when no consent ack exists and never acknowledges consent for the user.
4. The default mode is `meetings_only`. Between meetings the microphone and the process tap are released, not merely muted, so the macOS orange indicator turns off. `always` requires re-confirmation and is audited. `mic_only` never captures system audio.
5. For all-party jurisdictions, each detected meeting shows a non-blocking notice with a copyable consent message and "Recording OK" / "Don't record this meeting". Until "Recording OK", only the microphone (the user's own voice) is persisted, never system audio. One-party jurisdictions get a smaller reminder. A jurisdiction marked mixed or unclear is treated as all-party. Users may make these stricter, never looser.
6. A distinct audio indicator is in the menu bar whenever audio can be persisted. It cannot be hidden while audio is enabled.
7. "Don't record this meeting" stops capture and deletes everything captured for that meeting. Global mute (⌥⌘M) stops persistence within 500 ms.
8. Every change to `audio.enabled`, mode, jurisdiction, or a consent ack is audited.

### Speakers

Diarization labels are local and unnamed by default. `audio.remember_speakers` defaults to `false`: speaker embeddings live only for the duration of a meeting and are deleted when it ends. Turning it on shows the biometric notice first (GDPR Art. 9, Illinois BIPA). Speakers are never auto-named from screen content or calendars.

## Consequences

- Nobody records audio by accident. A user who never opens the consent flow has a Phase 0 product.
- Meetings-only mode misses ad-hoc conversations that the detector does not see. That is the intended direction of error.
- The consent notice adds friction to every meeting in all-party jurisdictions. The product accepts that cost.
- Aftersight cannot verify that the other participants consented. The notice and the copyable message help the user; the legal duty stays with the user ([PRIVACY.md](../PRIVACY.md#other-peoples-voices)).
- The jurisdiction table is maintained data that ages; [LEGAL_AUDIO.md](../LEGAL_AUDIO.md) carries a review date.

## Alternatives

- Audio on by default with an opt-out. Rejected: it records third parties before anyone read a notice.
- A single global consent at install with no per-meeting notice. Rejected for all-party jurisdictions, where consent is per conversation.
- Automatically announcing the recording into the call (a bot participant or an injected audio prompt). Rejected for Phase 1: it requires writing into other apps' audio or joining calls, and it is still not consent.
- Blocking capture entirely in all-party jurisdictions. Rejected: the user's own voice and meetings where everyone agreed are legitimate uses.
