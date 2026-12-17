import { calls, commandCount, expect, open, previousDay, test } from "./fixtures";

test("search: typing, highlighted results, app filter, keyboard, and Enter opens the frame", async ({ page }) => {
  await open(page, "?view=search");
  const box = page.getByRole("combobox", { name: "Search what you have seen" });
  await expect(box).toBeFocused();
  await box.pressSequentially("quarterly", { delay: 30 });
  const results = page.getByRole("listbox", { name: "Results" }).getByRole("option");
  // An empty box lists recent frames; wait for the search itself.
  await expect(page.getByRole("status").filter({ hasText: /\d+\+? results/ })).toBeVisible();
  await expect(results.first()).toBeVisible();
  // Debounced: one search for the whole word, not one per keystroke.
  const searches = (await calls(page)).filter((call) => call.command === "search");
  expect(searches.map((call) => (call.args as { request: { q: string } }).request.q)).toEqual(["quarterly"]);
  await expect(results.first().locator("mark").first()).toHaveText(/quarterly/i);

  // Filter to the app of the first hit: every row is then from that app.
  const labels = (await page.getByLabel("App").locator("option").allTextContents()).filter((label) => label !== "All apps");
  const firstRow = (await results.first().textContent()) ?? "";
  const app = labels.find((label) => firstRow.includes(label));
  expect(app, `an app label in "${firstRow}"`).toBeDefined();
  await page.getByLabel("App").selectOption({ label: app ?? "" });
  await expect.poll(async () => (await calls(page)).filter((call) => call.command === "search").length).toBe(2);
  const filtered = (await calls(page)).filter((call) => call.command === "search")[1];
  expect((filtered?.args as { request: { app?: string } }).request.app).toMatch(/^[a-z0-9.-]+$/i);
  await expect
    .poll(async () => {
      const rows = await results.allTextContents();
      return rows.length > 0 && rows.every((row) => row.includes(app ?? "∅"));
    })
    .toBe(true);

  await page.getByLabel("App").selectOption({ label: "All apps" });
  await box.fill("owner");
  await expect
    .poll(async () => {
      const last = (await calls(page)).filter((call) => call.command === "search").at(-1);
      const request = (last?.args as { request: { q: string; app?: string } } | undefined)?.request;
      return request === undefined ? null : { q: request.q, app: request.app ?? null };
    })
    .toEqual({ q: "owner", app: null });
  await expect(results.first().locator("mark").first()).toHaveText(/owner/i);
  await expect(results.locator("mark", { hasText: /quarterly/i })).toHaveCount(0);
  await box.press("ArrowDown");
  await box.press("ArrowDown");
  const chosen = await results.nth(2).getAttribute("id");
  await expect(box).toHaveAttribute("aria-activedescendant", chosen ?? "");
  await box.press("Enter");
  const viewer = page.getByRole("dialog");
  await expect(viewer).toBeVisible();
  await expect(viewer.getByLabel("Captured text")).toContainText(/owner/i);
  await expect(viewer.getByRole("button", { name: /^Redacted Email address/ }).first()).toBeVisible();
});

test("frame viewer: buttons and arrow keys step through time; Esc closes", async ({ page }) => {
  await open(page);
  await previousDay(page);
  const slider = page.getByRole("slider", { name: "Time of day" });
  await slider.focus();
  await slider.press("Home");
  await slider.press("PageDown");
  const valueText = await slider.getAttribute("aria-valuetext");
  await slider.press("Enter");
  const viewer = page.getByRole("dialog");
  const title = viewer.getByRole("heading").first();
  // "App · time" once the frame has loaded; the same app the slider announced.
  await expect(title).toHaveText(/ · /);
  const app = (await title.textContent())?.split(" · ")[0] ?? "∅";
  expect(valueText).toContain(`, ${app}`);

  const times: string[] = [];
  const time = async () => (await viewer.locator("dd").nth(3).textContent()) ?? "";
  times.push(await time());
  await viewer.getByRole("button", { name: "Next frame" }).click();
  await expect.poll(time).not.toBe(times[0]);
  times.push(await time());
  await page.keyboard.press("ArrowRight");
  await expect.poll(time).not.toBe(times[1]);
  times.push(await time());
  expect(new Date(times[1] ?? "").getTime()).toBeGreaterThanOrEqual(new Date(times[0] ?? "").getTime());
  expect(new Date(times[2] ?? "").getTime()).toBeGreaterThanOrEqual(new Date(times[1] ?? "").getTime());
  await page.keyboard.press("ArrowLeft");
  await expect.poll(time).toBe(times[1]);
  await viewer.getByRole("button", { name: "Previous frame" }).click();
  await expect.poll(time).toBe(times[0]);
  await page.keyboard.press("Escape");
  await expect(viewer).toBeHidden();
  await expect(slider).toBeFocused();
});

test("forget needs confirmation: Cancel deletes nothing, Forget deletes that minute only", async ({ page }) => {
  await open(page);
  await previousDay(page);
  const slider = page.getByRole("slider", { name: "Time of day" });
  await slider.focus();
  await slider.press("Home");
  await slider.press("Enter");
  const viewer = page.getByRole("dialog");
  await viewer.getByRole("button", { name: "Forget this minute" }).click();
  let confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("Forget this minute?");
  await confirm.getByRole("button", { name: "Cancel" }).click();
  await expect(confirm).toBeHidden();
  expect(await commandCount(page, "forget_range")).toBe(0);
  await expect(viewer).toBeVisible();

  await viewer.getByRole("button", { name: "Forget this minute" }).click();
  confirm = page.getByRole("alertdialog");
  await confirm.getByRole("button", { name: "Forget" }).click();
  await expect(viewer).toBeHidden();
  const forgets = (await calls(page)).filter((call) => call.command === "forget_range");
  expect(forgets).toHaveLength(1);
  const { from, to } = forgets[0]?.args as { from: number; to: number };
  expect([from % 60_000, to - from]).toEqual([0, 59_999]);
  // The day reloads without that minute.
  await expect(slider).not.toHaveAttribute("aria-valuemax", "9999");

  // The header's "Forget…" (the tray's flow) also asks first.
  await page.getByRole("button", { name: "Forget…" }).click();
  confirm = page.getByRole("alertdialog");
  await expect(confirm).toContainText("Forget the last 15 minutes?");
  await page.keyboard.press("Escape");
  await expect(confirm).toBeHidden();
  expect(await commandCount(page, "forget_last")).toBe(0);
});

test("delete all data needs two confirmations and the typed phrase, then returns to setup", async ({ page }) => {
  await open(page, "?view=privacy");
  await page.getByRole("button", { name: "Delete all data…" }).click();
  const dialog = page.getByRole("alertdialog");
  await expect(dialog.getByRole("heading")).toHaveText("Delete all data?");
  // First confirmation can be backed out of.
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();

  await page.getByRole("button", { name: "Delete all data…" }).click();
  await dialog.getByRole("button", { name: "Continue…" }).click();
  await expect(dialog.getByRole("heading")).toHaveText("This cannot be undone");
  const phrase = dialog.getByLabel("Confirmation phrase");
  const go = dialog.getByRole("button", { name: "Delete everything" });
  for (const wrong of ["", "delete all", "Delete all data", "delete all data.", "DELETE ALL DATA"]) {
    await phrase.fill(wrong);
    await expect(go).toBeDisabled();
    await phrase.press("Enter");
  }
  expect(await commandCount(page, "delete_all_data")).toBe(0);
  await phrase.fill("delete all data");
  await expect(go).toBeEnabled();
  await go.click();
  expect((await calls(page)).filter((call) => call.command === "delete_all_data").map((call) => call.args)).toEqual([
    { confirm: "delete all data", removeModels: false },
  ]);
  // The restarted daemon has capture off, so the app is back at setup.
  await expect(page.getByRole("heading", { level: 1 })).not.toHaveText("Privacy", { timeout: 15_000 });
  await expect(page.getByText(/Aftersight|background service/i).first()).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Sections" })).toBeHidden();
});
