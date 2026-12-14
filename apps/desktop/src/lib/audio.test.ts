import { resolve } from "node:path";
import { readFileSync } from "node:fs";
import { expect, test } from "vitest";

import { MOCK_JURISDICTIONS } from "../mock/backend";
import { groupJurisdictions, LEGAL_ANCHORS } from "./audio";

test("the audio consent text still matches docs/LEGAL_AUDIO.md", () => {
  const doc = readFileSync(resolve("../../docs/LEGAL_AUDIO.md"), "utf8");
  for (const anchor of LEGAL_ANCHORS) {
    expect(doc).toContain(anchor);
  }
});

test("the consent message is the one the daemon serves", () => {
  const routes = readFileSync(resolve("../../crates/aftersight-api/src/audio_routes.rs"), "utf8");
  // A Rust string continued with `\` drops the newline and the next indent.
  const message = /pub const CONSENT_MESSAGE: &str =\s*"([^"]+)";/.exec(routes)?.[1]?.replace(/\\\n\s*/g, "");
  expect(message).toBe(
    "I'm using a local note-taker that transcribes this call on my device. Let me know if you'd prefer I turn it off.",
  );
});

test("the picker groups the United States first, each group by name", () => {
  const groups = groupJurisdictions(MOCK_JURISDICTIONS);
  expect(groups.map((group) => group.label)).toEqual(["United States", "Other countries and regions"]);
  expect(groups[0]?.entries.map((entry) => entry.code)).toEqual(["US-CA", "US-CT", "US-NY", "US", "US-WA"]);
  expect(groups[1]?.entries.map((entry) => entry.code)).toEqual(["DE", "IN", "GB"]);
});
