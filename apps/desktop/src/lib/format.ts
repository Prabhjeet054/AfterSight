// Display helpers. Pure functions, unit tested.

import type { TestCaptureReason } from "./ipc";

const MODIFIER_GLYPHS: Readonly<Record<string, string>> = {
  Ctrl: "⌃",
  Alt: "⌥",
  Shift: "⇧",
  Super: "⌘",
};

const ORDER = ["Ctrl", "Alt", "Shift", "Super"] as const;

/** `Alt+Super+P` as macOS shows it: `⌥⌘P`. Empty means no shortcut. */
export function shortcutLabel(shortcut: string): string {
  if (shortcut === "") {
    return "None";
  }
  const parts = shortcut.split("+");
  const key = parts.at(-1) ?? "";
  const mods = parts.slice(0, -1).map((mod) => MODIFIER_GLYPHS[mod] ?? mod);
  return `${mods.join("")}${key}`;
}

interface KeyLike {
  readonly code: string;
  readonly ctrlKey: boolean;
  readonly altKey: boolean;
  readonly shiftKey: boolean;
  readonly metaKey: boolean;
}

/**
 * The daemon's canonical spelling for a key press, or null when the press is
 * not a valid shortcut (a lone modifier, an unsupported key, or no Ctrl, Alt,
 * or Super). Uses `code`, so the result does not depend on the layout's
 * Option-key characters.
 */
export function shortcutFromKey(event: KeyLike): string | null {
  let key: string | null = null;
  const letter = /^Key([A-Z])$/.exec(event.code);
  const digit = /^Digit([0-9])$/.exec(event.code);
  const fn = /^F([1-9]|1[0-2])$/.exec(event.code);
  if (letter?.[1] !== undefined) {
    key = letter[1];
  } else if (digit?.[1] !== undefined) {
    key = digit[1];
  } else if (fn !== null) {
    key = event.code;
  }
  if (key === null) {
    return null;
  }
  const held: Record<(typeof ORDER)[number], boolean> = {
    Ctrl: event.ctrlKey,
    Alt: event.altKey,
    Shift: event.shiftKey,
    Super: event.metaKey,
  };
  if (!held.Ctrl && !held.Alt && !held.Super) {
    return null;
  }
  const mods = ORDER.filter((mod) => held[mod]);
  return [...mods, key].join("+");
}

/** Local date and time for a Unix millisecond timestamp. */
export function formatTime(ms: number, now: number = Date.now()): string {
  const date = new Date(ms);
  const sameDay = new Date(now).toDateString() === date.toDateString();
  const time = date.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  if (sameDay) {
    return time;
  }
  return `${date.toLocaleDateString(undefined, { month: "short", day: "numeric" })}, ${time}`;
}

/** What to tell the user when a test capture stored nothing. */
export function testCaptureMessage(reason: TestCaptureReason | null): string {
  switch (reason) {
    case "no_screen_recording":
      return "Screen Recording is not allowed yet. Grant it, then try again.";
    case "paused":
      return "Recording is paused. Resume it, then try again.";
    case "locked":
      return "The screen was locked or asleep.";
    case "excluded":
      return "The app in front is on your exclusion list, so nothing was captured. That is the exclusion working. Switch to another app and try again.";
    case "private_window":
      return "The window in front is a private browser window, so nothing was captured.";
    case "secure_field":
      return "A password field was focused, so nothing was captured.";
    case "protected":
      return "The content in front is protected, so nothing was captured.";
    case "secret":
      return "A private key or seed phrase was on screen, so the frame was thrown away.";
    case "disk":
      return "The disk is too full to store a frame.";
    case "busy":
      return "Another test capture is running. Wait a moment and try again.";
    case "timeout":
      return "The capture took too long. Try again.";
    case "error":
    case null:
      return "The capture did not complete. Try again.";
  }
}

/** Minutes until `until`, rounded up, or null when there is no end. */
export function minutesLeft(until: number | null, now: number = Date.now()): number | null {
  if (until === null) {
    return null;
  }
  return Math.max(0, Math.ceil((until - now) / 60_000));
}
