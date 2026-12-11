import { resolve } from "node:path";
import { readFileSync } from "node:fs";
import { expect, test } from "vitest";

import { DOC_ANCHORS, NEVER_CAPTURED } from "./privacy";

test("the onboarding summary still matches docs/PRIVACY.md", () => {
  const doc = readFileSync(resolve("../../docs/PRIVACY.md"), "utf8");
  for (const anchor of DOC_ANCHORS) {
    expect(doc).toContain(anchor);
  }
  expect(NEVER_CAPTURED.length).toBe(6);
});
