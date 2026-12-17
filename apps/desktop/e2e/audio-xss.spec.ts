// Transcript text and speaker labels are untrusted. The watch fixture records
// every dialog and fails the test if one opens.

import { expect, open, test } from "./fixtures";

const PAYLOAD = "<img src=x onerror=alert(1)>";

test("a hostile meeting title and transcript render as text", async ({ page, watch }) => {
  await open(page, "?view=meetings&meetingId=2");
  const title = page.getByRole("heading", { level: 1 });
  await expect(title).toContainText(PAYLOAD);
  await expect(title).toContainText("<script>alert(1)</script>");
  const transcript = page.getByRole("list", { name: "Transcript" });
  await expect(transcript).toContainText(PAYLOAD);
  await title.click();
  await transcript.click();
  expect(await page.locator("img[src='x'], img[onerror]").count()).toBe(0);
  expect(watch.dialogs).toEqual([]);
});

test("a hostile speaker label renders as text on the turn and in the speaker list", async ({ page, watch }) => {
  await open(page, "?view=meetings&meetingId=1");
  const transcript = page.getByRole("list", { name: "Transcript" });
  const turn = transcript.getByRole("button", { name: /onerror=alert\(1\)/ });
  await expect(turn).toContainText(PAYLOAD);
  await expect(page.getByRole("region", { name: "Speakers" })).toContainText(PAYLOAD);
  await turn.click();
  expect(await page.locator("img[src='x'], img[onerror]").count()).toBe(0);
  expect(watch.dialogs).toEqual([]);
});
