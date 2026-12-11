import AxeBuilder from "@axe-core/playwright";

import { expect, test } from "./fixtures";
import { SCREENS } from "./screens";

const TAGS = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa", "best-practice"];

for (const colorScheme of ["light", "dark"] as const) {
  test.describe(`${colorScheme} theme`, () => {
    test.use({ colorScheme });
    for (const screen of SCREENS) {
      test(`${screen.name} has no serious or critical axe violations`, async ({ page }) => {
        if (screen.height !== undefined) {
          await page.setViewportSize({ width: 1280, height: screen.height });
        }
        await screen.show(page);
        const results = await new AxeBuilder({ page }).withTags(TAGS).analyze();
        const blocking = results.violations
          .filter((violation) => violation.impact === "serious" || violation.impact === "critical")
          .map((violation) => ({
            id: violation.id,
            impact: violation.impact,
            help: violation.help,
            targets: violation.nodes.slice(0, 5).map((node) => node.target.join(" ")),
          }));
        expect(blocking).toEqual([]);
        test.info().annotations.push({
          type: "axe",
          description: `${results.passes.length} rules passed; minor/moderate: ${
            results.violations
              .filter((violation) => violation.impact !== "serious" && violation.impact !== "critical")
              .map((violation) => violation.id)
              .join(", ") || "none"
          }`,
        });
      });
    }
  });
}
