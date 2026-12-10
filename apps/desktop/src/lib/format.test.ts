import { describe, expect, test } from "bun:test";

import { minutesLeft, shortcutFromKey, shortcutLabel, testCaptureMessage } from "./format";
import type { TestCaptureReason } from "./ipc";

const press = (code: string, mods: Partial<Record<"ctrlKey" | "altKey" | "shiftKey" | "metaKey", boolean>> = {}) => ({
  code,
  ctrlKey: false,
  altKey: false,
  shiftKey: false,
  metaKey: false,
  ...mods,
});

describe("shortcuts", () => {
  test("labels use macOS glyphs", () => {
    expect(shortcutLabel("Alt+Super+P")).toBe("⌥⌘P");
    expect(shortcutLabel("Ctrl+Shift+F1")).toBe("⌃⇧F1");
    expect(shortcutLabel("")).toBe("None");
  });

  test("key presses become the daemon's canonical spelling", () => {
    expect(shortcutFromKey(press("KeyP", { altKey: true, metaKey: true }))).toBe("Alt+Super+P");
    expect(shortcutFromKey(press("Digit9", { ctrlKey: true, shiftKey: true }))).toBe("Ctrl+Shift+9");
    expect(shortcutFromKey(press("F12", { metaKey: true }))).toBe("Super+F12");
  });

  test("presses the daemon would refuse are ignored", () => {
    expect(shortcutFromKey(press("KeyP"))).toBeNull();
    expect(shortcutFromKey(press("KeyP", { shiftKey: true }))).toBeNull();
    expect(shortcutFromKey(press("AltLeft", { altKey: true }))).toBeNull();
    expect(shortcutFromKey(press("Space", { metaKey: true }))).toBeNull();
    expect(shortcutFromKey(press("F13", { metaKey: true }))).toBeNull();
  });
});

describe("test capture messages", () => {
  const reasons: readonly TestCaptureReason[] = [
    "no_screen_recording",
    "paused",
    "locked",
    "excluded",
    "private_window",
    "secure_field",
    "protected",
    "secret",
    "disk",
    "busy",
    "timeout",
    "error",
  ];
  test("every reason has its own sentence", () => {
    const sentences = new Set(reasons.map(testCaptureMessage));
    expect(sentences.size).toBe(reasons.length);
    expect(testCaptureMessage(null)).toBe(testCaptureMessage("error"));
  });
});

test("pause time left rounds up and never goes negative", () => {
  expect(minutesLeft(null, 0)).toBeNull();
  expect(minutesLeft(61_000, 0)).toBe(2);
  expect(minutesLeft(0, 5_000)).toBe(0);
});
