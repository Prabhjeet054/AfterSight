import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, test } from "vitest";

import shown from "./model-attributions.json";

const here = dirname(fileURLToPath(import.meta.url));
const manifest = JSON.parse(readFileSync(resolve(here, "../../../../models/manifest.json"), "utf8")) as {
  models: { id: string; version: string; licence: string; notes: string }[];
};

test("the About list matches the signed manifest", () => {
  expect(shown.map((model) => model.id)).toEqual(manifest.models.map((model) => model.id));
  for (const [index, model] of manifest.models.entries()) {
    expect(shown[index]?.version).toBe(model.version);
    expect(shown[index]?.licence).toBe(model.licence);
    expect(shown[index]?.notes).toBe(model.notes);
  }
});
