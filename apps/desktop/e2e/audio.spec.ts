// Audio consent in the browser-mock app (Prompt 12, Testing 12 item 2):
// nothing is asked of macOS before a jurisdiction and "I understand", and the
// steps run in order: consent, microphone, system audio, models, enable.

import type { Page } from "@playwright/test";

import { calls, expect, open, test } from "./fixtures";

const AUDIO_STEPS = new Set(["audio_consent", "audio_request_permission", "audio_install_models", "audio_preview", "audio_enable"]);

async function audioSteps(page: Page): Promise<string[]> {
  return (await calls(page))
    .filter((call) => AUDIO_STEPS.has(call.command))
    .map((call) => {
      const kind = (call.args as { kind?: string } | undefined)?.kind;
      return kind === undefined ? call.command : `${call.command}:${kind}`;
    });
}

async function audit(page: Page): Promise<string[]> {
  return page.evaluate(() => (window as unknown as { __aftersightMock: { audioAudit: string[] } }).__aftersightMock.audioAudit);
}

/** Clicks through onboarding to the "Turn on audio" step. */
async function toAudioStep(page: Page): Promise<void> {
  await open(page, "?onboarding");
  await page.getByRole("button", { name: "I understand" }).click();
  await page.getByRole("button", { name: "Save and continue" }).click();
  await page.getByRole("button", { name: "Continue", exact: true }).click();
  await page.getByRole("button", { name: "Continue", exact: true }).click();
  await page.getByRole("button", { name: "Capture once" }).click();
  await page.getByRole("button", { name: "This looks right" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Turn on audio");
}

test("turning on audio: a jurisdiction and I understand come before any prompt, then each step in order", async ({ page }) => {
  await toAudioStep(page);
  const understand = page.getByRole("button", { name: "I understand" });
  await expect(understand).toBeDisabled();
  await expect(page.getByText(/Other people's voices will be recorded/)).toBeVisible();
  await expect(page.getByText(/This is not legal advice/)).toBeVisible();
  for (const mode of ["Meetings only (recommended)", "Always", "Microphone only"]) {
    await expect(page.getByText(mode, { exact: true })).toBeVisible();
  }
  // Nothing asked of macOS, nothing downloaded, nothing acknowledged yet.
  expect(await audioSteps(page)).toEqual([]);

  await page.getByLabel("Where are you?").selectOption("US-CA");
  await expect(page.getByTestId("audio-rule")).toContainText("everyone in a conversation must agree");
  await expect(understand).toBeEnabled();
  expect(await audioSteps(page)).toEqual([]);

  await understand.click();
  await expect(page.getByRole("heading", { name: "Why the microphone" })).toBeVisible();
  expect(await audioSteps(page)).toEqual(["audio_consent"]);
  await page.getByRole("button", { name: "Continue" }).click();
  await expect(page.getByRole("heading", { name: "Why system audio" })).toBeVisible();
  await page.getByRole("button", { name: "Continue" }).click();
  await page.getByRole("button", { name: "Record a 10-second test" }).click();
  await expect(page.getByText("[redacted]")).toBeVisible();
  await page.getByRole("button", { name: "Turn audio on" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Start recording");
  expect(await audioSteps(page)).toEqual([
    "audio_consent",
    "audio_request_permission:microphone",
    "audio_request_permission:system_audio",
    "audio_install_models",
    "audio_preview",
    "audio_enable",
  ]);
  const consent = (await calls(page)).find((call) => call.command === "audio_consent");
  expect(consent?.args).toEqual({
    jurisdiction: "US-CA",
    mode: "meetings_only",
    understood: true,
    textVersion: 1,
    confirmAlways: false,
  });
  expect(await audit(page)).toEqual(["audio.consent US-CA meetings_only", "audio.enable US-CA meetings_only"]);
});

test("skipping the audio step keeps audio off and asks nothing", async ({ page }) => {
  await toAudioStep(page);
  await page.getByRole("button", { name: "Not now, keep audio off" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Start recording");
  expect(await audioSteps(page)).toEqual([]);
  expect(await audit(page)).toEqual([]);
});

test("Always mode needs its own confirmation; microphone-only never asks for system audio", async ({ page }) => {
  await toAudioStep(page);
  await page.getByLabel("Where are you?").selectOption("US-NY");
  const understand = page.getByRole("button", { name: "I understand" });
  await page.getByRole("radio", { name: /^Always/ }).check();
  await expect(understand).toBeDisabled();
  await page.getByRole("checkbox", { name: /I still want Always mode/ }).check();
  await expect(understand).toBeEnabled();
  await page.getByRole("radio", { name: /^Microphone only/ }).check();
  await understand.click();
  await page.getByRole("heading", { name: "Why the microphone" }).waitFor();
  await page.getByRole("button", { name: "Continue" }).click();
  await page.getByRole("button", { name: "Record a 10-second test" }).click();
  await page.getByRole("button", { name: "Turn audio on" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Start recording");
  expect(await audioSteps(page)).toEqual([
    "audio_consent",
    "audio_request_permission:microphone",
    "audio_install_models",
    "audio_preview",
    "audio_enable",
  ]);
});

test("all-party meeting: the banner copies the message; Recording OK turns it into a reminder", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await open(page, "?audio=US-CA&meeting");
  const banner = page.getByTestId("meeting-banner");
  await expect(banner).toContainText("Only your microphone is being recorded");
  await banner.getByRole("button", { name: "Copy consent message" }).click();
  await expect(banner.getByRole("button", { name: "Copied" })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
    "I'm using a local note-taker that transcribes this call on my device. Let me know if you'd prefer I turn it off.",
  );
  await banner.getByRole("button", { name: "Recording OK" }).click();
  await expect(page.getByTestId("meeting-reminder")).toContainText("You chose Recording OK");
  const decisions = (await calls(page)).filter((call) => call.command === "meeting_decision");
  expect(decisions.map((call) => call.args)).toEqual([{ decision: "recording_ok" }]);
});

test("one-party meeting: a smaller reminder; Don't record stops and removes it", async ({ page }) => {
  await open(page, "?audio=US-NY&meeting");
  const reminder = page.getByTestId("meeting-reminder");
  await expect(reminder).toBeVisible();
  await expect(page.getByTestId("meeting-banner")).toHaveCount(0);
  await expect(reminder.getByRole("button", { name: "Recording OK" })).toHaveCount(0);
  await reminder.getByRole("button", { name: "Don't record this meeting" }).click();
  await expect(reminder).toHaveCount(0);
  expect(await audit(page)).toEqual(["meeting.dont_record"]);
});

test("settings: switching to Always asks again; cancelling changes nothing", async ({ page }) => {
  await open(page, "?view=settings&audio=US-CA");
  await expect(page.getByText(/Audio is on\./)).toBeVisible();
  // The radio only moves once the change is confirmed.
  await page.getByRole("radio", { name: /^Always/ }).click();
  const dialog = page.getByRole("alertdialog");
  await expect(dialog).toContainText("Record all the time?");
  await dialog.getByRole("button", { name: "Keep the current mode" }).click();
  expect((await calls(page)).filter((call) => call.command === "audio_set_mode")).toEqual([]);
  await expect(page.getByRole("radio", { name: /^Meetings only/ })).toBeChecked();
  await page.getByRole("radio", { name: /^Always/ }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: "Use Always mode" }).click();
  await expect.poll(async () => audit(page)).toEqual(["audio.mode always"]);
  const set = (await calls(page)).find((call) => call.command === "audio_set_mode");
  expect(set?.args).toEqual({ mode: "always", confirmAlways: true });
  await expect(page.getByRole("radio", { name: /^Always/ })).toBeChecked();
});
