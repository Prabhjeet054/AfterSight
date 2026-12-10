import { expect, test } from "bun:test";

import { DOC_ANCHORS, NEVER_CAPTURED } from "./privacy";

test("the onboarding summary still matches docs/PRIVACY.md", async () => {
  const doc = await Bun.file(new URL("../../../../docs/PRIVACY.md", import.meta.url)).text();
  for (const anchor of DOC_ANCHORS) {
    expect(doc).toContain(anchor);
  }
  expect(NEVER_CAPTURED.length).toBe(6);
});
