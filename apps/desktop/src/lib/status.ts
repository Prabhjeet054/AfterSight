// Labels for health, skip reasons, and byte counts.

import type { HealthReason, HealthState } from "./ipc";
import { IS_LINUX, IS_WINDOWS } from "./platform";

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

/** The reason sentences, worded for Windows, Linux or macOS. */
export function reasonTexts(windows: boolean, linux = false): Readonly<Record<HealthReason, string>> {
  const base: Record<HealthReason, string> = {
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
  if (!linux) {
    return base;
  }
  return {
    ...base,
    permission_revoked:
      "Screen sharing was refused or stopped from the desktop. Choose Share the screen again below, approve it, then resume.",
    no_ax:
      "Accessibility is off, so text comes from text recognition only and password fields cannot be detected. Turn it on with: gsettings set org.gnome.desktop.interface toolkit-accessibility true (GNOME), or System Settings > Accessibility (KDE); then restart your apps.",
    no_ocr_language:
      "The text recognition model is not installed, so text comes from accessibility only. Install the Tesseract English model under Settings > Models.",
    key_unavailable: "The encryption key could not be read from the Secret Service keyring or your passphrase.",
    stt_fallback: "The Parakeet model is missing or could not be used, so speech is transcribed with Whisper.",
  };
}

export const REASON_TEXT: Readonly<Record<HealthReason, string>> = reasonTexts(IS_WINDOWS, IS_LINUX);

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

/** The capture backend, as the user knows it. */
export const BACKEND_TEXT: Readonly<Record<string, string>> = {
  sck: "ScreenCaptureKit",
  wgc: "Windows Graphics Capture",
  portal: "Screen sharing portal (Wayland, PipeWire)",
  x11: "X11 (XComposite)",
};

/** Platform notices. Fixed text; nothing captured. */
export const PLATFORM_NOTICE_TEXT: Readonly<Record<string, string>> = {
  x11_no_isolation:
    "On X11 every app can read every other app's windows. Aftersight captures only the focused window and skips excluded apps, but X11 itself offers no isolation between apps. A Wayland session does.",
  wayland_limited_visibility:
    "This desktop shows Aftersight only the focused app and apps with accessibility support. While an excluded app runs and its windows cannot be seen, nothing is captured.",
  portal_asks_each_start:
    "This desktop's screen sharing portal does not remember the choice, so it asks again each time Aftersight starts.",
  no_graphical_session:
    "The recorder cannot see a desktop session. Start it from your desktop session, or run: systemctl --user import-environment WAYLAND_DISPLAY DISPLAY XDG_SESSION_TYPE",
  x11_on_wayland:
    'The capture backend is set to X11, which cannot run safely in a Wayland session. Set it to "auto" or "portal".',
};
