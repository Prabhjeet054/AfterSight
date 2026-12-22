// Labels for health, skip reasons, and byte counts.

import type { HealthReason, HealthState } from "./ipc";
import { IS_WINDOWS } from "./platform";

/** Gate skip counters, in the daemon's index order (aftersight-capture event.rs). */
export const SKIP_REASONS: readonly { readonly key: string; readonly label: string }[] = [
  { key: "unchanged", label: "Screen unchanged" },
  { key: "paused", label: "Paused" },
  { key: "locked", label: "Screen locked" },
  { key: "sleeping", label: "Display asleep" },
  { key: "excluded", label: "Excluded app" },
  { key: "private_window", label: "Private browser window" },
  { key: "secure_field", label: "Password field focused" },
  { key: "rate_limited", label: "Rate limited" },
  { key: "disk", label: "Disk full" },
  { key: "faulted", label: "Capture fault" },
  { key: "disabled", label: "Recording off" },
  { key: "secret", label: "Secret on screen" },
  { key: "protected", label: "Protected content" },
  { key: "excluded_visible", label: "Excluded app on that monitor" },
];

export const STATE_TEXT: Readonly<Record<HealthState, string>> = {
  stopped: "Stopped",
  starting: "Starting",
  running: "Recording",
  paused: "Paused",
  degraded: "Degraded",
  faulted: "Faulted",
};

/** The reason sentences, worded for Windows or for macOS. */
export function reasonTexts(windows: boolean): Readonly<Record<HealthReason, string>> {
  return {
  stalled: "No frame has been saved for a while although the screen changed.",
  disk_low: "The disk is almost full. Old frames are removed sooner.",
  disk_full: "The disk is full. Nothing is saved until space is freed.",
  db_fault: "The database reported an error.",
  crash_loop: "The service restarted several times in a short period.",
  permission_revoked: windows
    ? "Windows refused screen capture. Turn on screen capture for apps in Settings > Privacy & security; capture resumes within a minute."
    : "Screen Recording permission was turned off. Turn it on in System Settings.",
  no_ax: windows
    ? "UI Automation could not start, so text comes from text recognition only and password fields cannot be detected."
    : "Accessibility permission is off, so text comes from text recognition only.",
  capture_wedge: "Screen capture stopped responding.",
  no_ocr_language:
    "Windows has no text recognition language for your display languages, so text comes from accessibility only. Add a language with Optical character recognition in Settings > Time & language > Language & region.",
  key_unavailable: windows
    ? "The encryption key could not be unwrapped with this PC's TPM or your Windows account."
    : "The encryption key could not be read from the Keychain.",
  stt_fallback: "The Parakeet model is missing or could not be used, so speech is transcribed with Whisper on this Mac.",
  };
}

export const REASON_TEXT: Readonly<Record<HealthReason, string>> = reasonTexts(IS_WINDOWS);

/** 1536 → "1.5 KB". Decimal units, as Finder shows them. */
export function formatBytes(bytes: number): string {
  const units = ["bytes", "KB", "MB", "GB", "TB"] as const;
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  const digits = unit === 0 || value >= 100 ? 0 : 1;
  return `${value.toFixed(digits)} ${units[unit] ?? "bytes"}`;
}

/** 12345 → "12,345". */
export function formatCount(count: number): string {
  return count.toLocaleString();
}
