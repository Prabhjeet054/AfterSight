// Shared Playwright setup: every page records JavaScript dialogs and page
// errors, and each test fails if any appeared. Captured text is hostile in the
// fixtures, so an alert() anywhere means it executed.

import { test as base, expect, type Page } from "@playwright/test";

export interface Watch {
  readonly dialogs: string[];
  readonly errors: string[];
}

export const test = base.extend<{ watch: Watch }>({
  watch: [
    async ({ page }, use) => {
      const watch: Watch = { dialogs: [], errors: [] };
      page.on("dialog", (dialog) => {
        watch.dialogs.push(`${dialog.type()}: ${dialog.message()}`);
        void dialog.dismiss();
      });
      page.on("pageerror", (error) => {
        watch.errors.push(error.message);
      });
      await use(watch);
      expect(watch.dialogs, "no dialog may open").toEqual([]);
      expect(watch.errors, "no uncaught page error").toEqual([]);
    },
    { auto: true },
  ],
});

export { expect };

/** Commands the mock daemon received, in order. */
export async function calls(page: Page): Promise<{ command: string; args: unknown }[]> {
  return page.evaluate(() => {
    const mock = (window as unknown as { __aftersightMock: { calls: { command: string; args: unknown }[] } })
      .__aftersightMock;
    return mock.calls.map((call) => ({ command: call.command, args: call.args }));
  });
}

export async function commandCount(page: Page, command: string): Promise<number> {
  return (await calls(page)).filter((call) => call.command === command).length;
}

/** Opens the app in mock mode and waits for the main window. */
export async function open(page: Page, query = ""): Promise<void> {
  await page.goto(`/${query}`);
  await expect(page.locator("html[data-backend=aftersight-mock-backend]")).toBeAttached();
  // The first status and settings calls must finish before shortcuts exist.
  await page.waitForFunction(() => {
    const store = (window as unknown as { __aftersightStore?: { getState: () => { screen: string } } })
      .__aftersightStore;
    return store !== undefined && store.getState().screen !== "loading";
  });
}

/** Shows the previous day, which the fixtures fill with 10,000 frames. */
export async function previousDay(page: Page): Promise<void> {
  await page.getByRole("button", { name: "Previous day" }).click();
  await expect(page.getByRole("slider", { name: "Time of day" })).toHaveAttribute("aria-valuemax", "9999", {
    timeout: 15_000,
  });
}
