// Meeting list, playback highlight, and forget confirmation in mock mode.

import { calls, expect, open, test } from "./fixtures";

async function seek(page: import("@playwright/test").Page, seconds: number): Promise<void> {
  await page.evaluate((at) => {
    const audio = document.querySelector("audio");
    if (!(audio instanceof HTMLAudioElement)) {
      throw new Error("no audio element");
    }
    Object.defineProperty(audio, "currentTime", { configurable: true, get: () => at });
    audio.dispatchEvent(new Event("timeupdate"));
  }, seconds);
}

test("a meeting opens, playback moves the highlight, and forget asks first", async ({ page }) => {
  await open(page, "?view=meetings");
  await expect(page.getByRole("heading", { name: "Meetings" })).toBeVisible();
  await expect(page.getByText("In progress", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: /Launch sync/ }).click();

  await expect(page.getByRole("heading", { name: "Launch sync" })).toBeVisible();
  const transcript = page.getByRole("list", { name: "Transcript" });
  const you = transcript.getByRole("button", { name: /^You / });
  const other = transcript.getByRole("button", { name: /onerror=alert\(1\)/ });
  await you.click();
  await expect(page.getByLabel("Meeting audio")).toHaveAttribute("src", "aftersight-audio://localhost/7");

  await seek(page, 0.5);
  await expect(you).toHaveAttribute("aria-current", "true");
  await expect(other).not.toHaveAttribute("aria-current");
  await seek(page, 5);
  await expect(other).toHaveAttribute("aria-current", "true");
  await expect(you).not.toHaveAttribute("aria-current");

  await page.getByRole("button", { name: "Forget this meeting" }).click();
  await expect(page.getByText("This deletes the meeting, its audio, and its transcript.")).toBeVisible();
  expect((await calls(page)).filter((call) => call.command === "forget_meeting")).toEqual([]);
  await page.getByRole("button", { name: "Cancel" }).click();
  await expect(page.getByRole("heading", { name: "Launch sync" })).toBeVisible();

  await page.getByRole("button", { name: "Forget this meeting" }).click();
  await page.getByRole("button", { name: "Delete this meeting" }).click();
  await expect(page.getByRole("heading", { name: "Meetings" })).toBeVisible();
  await expect(page.getByRole("button", { name: /Launch sync/ })).toHaveCount(0);
  const forgotten = (await calls(page)).filter((call) => call.command === "forget_meeting");
  expect(forgotten.map((call) => call.args)).toEqual([{ id: 1, confirm: true }]);
});
