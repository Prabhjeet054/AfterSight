// What the onboarding shows about capture. Kept in step with docs/PRIVACY.md
// ("What is captured" and "What is never captured"); a test checks the doc
// still says each of these.

export const CAPTURED: readonly string[] = [
  "A still image when something changes: an app switch, a window or tab change, or a slow idle check while you are using the Mac. Not video, and not your keystrokes.",
  "The time, the screen, and the app.",
  "The window title and, for browsers it understands, the address.",
  "The text it can read from the window: from accessibility information first, or from on-device text recognition.",
  "A compressed, encrypted screenshot.",
];

export const NEVER_CAPTURED: readonly string[] = [
  "Anything while you are paused, the screen is locked, or the Mac is sleeping.",
  "Apps on your exclusion list. The defaults include password managers and System Settings.",
  "Windows whose title matches a pattern you excluded.",
  "Private or incognito browser windows it recognizes.",
  "A moment when you are focused in a password field.",
  "Content the system marks as protected (DRM).",
];

export const SCRUBBED =
  "Before anything is saved, keys, tokens, card numbers, seed phrases, and one-time codes it recognizes are replaced with a marker such as [REDACTED:APIKEY]. A private key or seed phrase on screen also throws the screenshot away.";

export const STORED =
  "Everything stays on this Mac, encrypted, in your account. Nothing is uploaded, and there is no account.";

export const LIMITATION =
  "A secret shown as ordinary text or inside a picture can still end up in the encrypted screenshot. If that is not acceptable for an app, exclude it.";

/** Phrases docs/PRIVACY.md must still contain for this summary to be true. */
export const DOC_ANCHORS: readonly string[] = [
  "It is not a video recording, and it does not log your keystrokes.",
  "The frontmost app is on your exclusion list.",
  "The window is a private or incognito browser window it recognizes.",
  "You are focused in a password field.",
  "The system marks the content as protected (DRM).",
  "[REDACTED:APIKEY]",
  "A private key or a seed phrase also causes the screenshot to be thrown away.",
  "The database and the screenshots are encrypted.",
];
