// Hostile captured content: `<img src=x onerror=alert(1)>`, <script>, and
// `javascript:` URLs in a frame's text, window title, and URL field. The
// `watch` fixture fails the test if any dialog opens or any error is thrown.

import { expect, open, test } from "./fixtures";

const HOSTILE_FRAME = 997;

test("hostile frame text, title, and URL render as text in the frame viewer", async ({ page }) => {
  await open(page, `?frame=${HOSTILE_FRAME}`);
  const viewer = page.getByRole("dialog");
  const text = viewer.getByLabel("Captured text");
  await expect(text).toContainText("<img src=x onerror=alert(1)>");
  await expect(text).toContainText("<script>alert(document.domain)</script>");
  await expect(text).toContainText('<a href="javascript:alert(3)">here</a>');
  await expect(viewer.getByText("javascript:alert(document.cookie)")).toBeVisible();
  await expect(viewer.getByText("<img src=x onerror=alert(4)> Inbox")).toBeVisible();

  // Nothing from the text became an element: one image (the frame), no
  // scripts beyond the bundle, no links at all, no inline handlers.
  expect(await viewer.locator("img").count()).toBe(1);
  expect(await page.locator("img[src='x'], img[onerror]").count()).toBe(0);
  expect(await page.locator("a").count()).toBe(0);
  expect(await page.locator("[href^='javascript:' i], [src^='javascript:' i]").count()).toBe(0);
  const scripts = await page.locator("script").evaluateAll((nodes) => nodes.map((node) => node.getAttribute("src")));
  expect(scripts.every((src) => src !== null && src.startsWith("/assets/"))).toBe(true);

  // Clicking the URL and the text does nothing.
  await viewer.getByText("javascript:alert(document.cookie)").click();
  await text.click();
  await page.waitForTimeout(300);
  await expect(page).toHaveURL(/\?frame=997$/);
});

test("hostile text in search results and the palette renders as text", async ({ page }) => {
  await open(page, "?view=search");
  await page.getByRole("combobox", { name: "Search what you have seen" }).fill("onerror");
  const results = page.getByRole("listbox", { name: "Results" }).getByRole("option");
  await expect(results.first()).toContainText("<img src=x onerror=");
  await expect(results.first().locator("mark").first()).toHaveText("onerror");
  expect(await page.locator("img").count()).toBe(0);

  await page.keyboard.press("Meta+k");
  const palette = page.getByRole("combobox", { name: "Search or run a command" });
  await palette.fill("javascript");
  await expect(page.getByRole("listbox", { name: "Commands and results" })).toContainText("javascript:alert");
  expect(await page.locator("a, img").count()).toBe(0);
  await page.waitForTimeout(300);
});

test("the CSP-free browser build still never evaluates captured text (runtime probe)", async ({ page }) => {
  // A canary global that the payloads would have to call through alert/eval.
  await page.addInitScript(() => {
    (window as unknown as { __executed: string[] }).__executed = [];
    const record = (name: string) => (...args: unknown[]) => {
      (window as unknown as { __executed: string[] }).__executed.push(`${name}(${args.join(",")})`);
    };
    window.alert = record("alert");
  });
  await open(page, `?frame=${HOSTILE_FRAME}`);
  await expect(page.getByRole("dialog").getByLabel("Captured text")).toContainText("onerror");
  await page.getByRole("button", { name: "Next frame" }).click();
  await page.getByRole("button", { name: "Previous frame" }).click();
  await page.waitForTimeout(500);
  expect(await page.evaluate(() => (window as unknown as { __executed: string[] }).__executed)).toEqual([]);
});
