// `SCREENSHOTS=1 bun run e2e -- e2e/phase1-screenshots.spec.ts` writes
// docs/screenshots/phase1/<screen>-<theme>.png.

import { resolve } from "node:path";

import { test } from "./fixtures";
import { PHASE1_SCREENS } from "./phase1-screens";
import { FIXED_NOW } from "./screens";

const OUT = resolve(process.cwd(), "../../docs/screenshots/phase1");

test.skip(process.env["SCREENSHOTS"] !== "1", "set SCREENSHOTS=1");

for (const colorScheme of ["light", "dark"] as const) {
  test.describe(colorScheme, () => {
    test.use({ colorScheme });
    for (const screen of PHASE1_SCREENS) {
      test(screen.name, async ({ page }) => {
        await page.clock.setFixedTime(FIXED_NOW);
        await page.setViewportSize({ width: 1280, height: screen.height ?? 820 });
        await screen.show(page);
        await page.waitForTimeout(600);
        await page.screenshot({
          path: `${OUT}/${screen.name}-${colorScheme}.png`,
          caret: "hide",
          animations: "disabled",
        });
      });
    }
  });
}
