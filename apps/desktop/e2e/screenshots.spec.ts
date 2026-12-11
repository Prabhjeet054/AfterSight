// `bun run screenshots` writes docs/screenshots/phase0/<screen>-<theme>.png.
// Skipped in a normal e2e run so the docs do not change on every run.

import { resolve } from "node:path";

import { test } from "./fixtures";
import { FIXED_NOW, SCREENS } from "./screens";

const OUT = resolve(process.cwd(), "../../docs/screenshots/phase0");

test.skip(process.env["SCREENSHOTS"] !== "1", "set SCREENSHOTS=1 (bun run screenshots)");

for (const colorScheme of ["light", "dark"] as const) {
  test.describe(colorScheme, () => {
    test.use({ colorScheme });
    for (const screen of SCREENS) {
      test(screen.name, async ({ page }) => {
        await page.clock.setFixedTime(FIXED_NOW);
        await page.setViewportSize({ width: 1280, height: screen.height ?? 820 });
        await screen.show(page);
        // Let thumbnails load and the caret settle out of the shot.
        await page.waitForTimeout(600);
        await page.screenshot({ path: `${OUT}/${screen.name}-${colorScheme}.png`, caret: "hide", animations: "disabled" });
      });
    }
  });
}
