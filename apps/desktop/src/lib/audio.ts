// What the "Turn on audio" step and the meeting notice say (Prompt 12).
//
// The rules come from docs/LEGAL_AUDIO.md through the daemon
// (`GET /v1/audio/jurisdictions`); this file holds the sentences. A test checks
// that the doc still says what the sentences rely on. Changing what the
// "Turn on audio" step promises means raising AUDIO_TEXT_VERSION here and
// AUDIO_NOTICE_VERSION in aftersight-config, so every user acknowledges the
// new text.

import type { AudioMode, ConsentRule, Jurisdiction } from "./ipc";

/** The version of the text below. The daemon refuses an older one. */
export const AUDIO_TEXT_VERSION = 1;

export const AUDIO_RECORDED: readonly string[] = [
  "Sound from your microphone, and in meetings the sound your Mac plays (the other people on the call).",
  "Only stretches where someone is speaking. Silence is dropped on this Mac before anything is kept.",
  "A transcript made on this Mac. Audio and transcripts never leave it and are encrypted like your screen history.",
];

export const OTHER_VOICES =
  "Other people's voices will be recorded: everyone on a call, and anyone near your microphone. They may not expect it, and the law may require you to tell them or to ask first.";

export const WHY_MICROPHONE =
  "Aftersight needs the microphone to record your voice. macOS will ask next. Nothing is recorded until you turn audio on at the end of this step.";

export const WHY_SYSTEM_AUDIO =
  "System audio is the sound your Mac plays: the other people on a call. Aftersight records it only while a meeting is on. Your jurisdiction's rule still decides when those other voices are kept.";

export const BIOMETRIC_NOTICE =
  "Remembering speakers keeps a voiceprint on this Mac so a voice can be recognised in a later meeting. A voiceprint is biometric data. It stays on this Mac, encrypted, and is deleted when you turn this off. This is not legal advice.";

export const NOT_LEGAL_ADVICE =
  "This is not legal advice. Recording laws differ by place, and when people are in different places the stricter law may apply. You are responsible for following the law where you and the other people are.";

export const RULE_TEXT: Readonly<Record<ConsentRule, string>> = {
  all_party:
    "Where you are, everyone in a conversation must agree before it is recorded (or the law is unclear, so Aftersight assumes so). At the start of each meeting Aftersight records only your microphone, and shows a notice with a message you can paste into the chat. The other people are recorded only after you choose \"Recording OK\".",
  one_party:
    "Where you are, one participant (you) may agree for the conversation. At the start of each meeting Aftersight shows a short reminder. It is still polite, and sometimes required by the other people's law, to tell them. One-party consent never allows recording a conversation you are not part of.",
};

export interface ModeCopy {
  readonly title: string;
  readonly text: string;
}

export const MODES: Readonly<Record<AudioMode, ModeCopy>> = {
  meetings_only: {
    title: "Meetings only (recommended)",
    text: "Records only while a call app is in a meeting. The microphone is released between meetings.",
  },
  always: {
    title: "Always",
    text: "Keeps the microphone open whenever Aftersight is recording, including conversations in the room that you are not part of.",
  },
  mic_only: {
    title: "Microphone only",
    text: "Records only your microphone, in meetings. The sound your Mac plays, including other people on a call, is never recorded.",
  },
};

export const ALWAYS_WARNING =
  "In Always mode Aftersight records any conversation your microphone can hear, including ones you are not part of. Recording a conversation you are not part of is illegal in many places, whatever their consent rule.";

/** Phrases docs/LEGAL_AUDIO.md must still contain for the text above to be true. */
export const LEGAL_ANCHORS: readonly string[] = [
  "This is not legal advice.",
  "are all treated as **all-party**",
  "only the user's own microphone is recorded until they choose \"Recording OK\"",
  "never permits recording a conversation you are not part of",
  "the stricter law may apply",
];

/** The picker's groups: the US first, then the rest, each sorted by name. */
export function groupJurisdictions(list: readonly Jurisdiction[]): {
  readonly label: string;
  readonly entries: readonly Jurisdiction[];
}[] {
  const byName = (a: Jurisdiction, b: Jurisdiction) => a.name.localeCompare(b.name);
  const us = list.filter((entry) => entry.code === "US" || entry.code.startsWith("US-")).sort(byName);
  const rest = list.filter((entry) => !us.includes(entry)).sort(byName);
  return [
    { label: "United States", entries: us },
    { label: "Other countries and regions", entries: rest },
  ].filter((group) => group.entries.length > 0);
}
