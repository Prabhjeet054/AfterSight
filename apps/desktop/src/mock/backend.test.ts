import { resolve } from "node:path";
import { readFileSync } from "node:fs";
import { expect, test } from "vitest";

import { FRAMES_PER_DAY, generateFrames } from "./fixtures";
import { MOCK_COMMANDS, MockDaemon } from "./backend";

test("the mock answers exactly the commands the Rust side registers", () => {
  const lib = readFileSync(resolve("src-tauri/src/lib.rs"), "utf8");
  const block = /pub const COMMANDS: &\[&str\] = &\[([\s\S]*?)\];/.exec(lib)?.[1] ?? "";
  const rust = [...block.matchAll(/"([a-z_]+)"/g)].map((match) => match[1] ?? "");
  expect([...MOCK_COMMANDS].sort() as string[]).toEqual(rust.sort());
});

test("fixtures hold about 10,000 frames per full day, oldest first", () => {
  const now = new Date(2026, 11, 10, 23, 0).getTime();
  const frames = generateFrames(now);
  expect(frames.length).toBe(3 * FRAMES_PER_DAY);
  expect(frames.every((frame, i) => i === 0 || frame.ts >= (frames[i - 1]?.ts ?? 0))).toBe(true);
});

test("the mock pages a day, refuses what the Rust side refuses, and erases", async () => {
  const now = new Date(2026, 11, 10, 23, 0).getTime();
  const mock = new MockDaemon({ now });
  const backend = mock.backend();
  const start = new Date(2026, 11, 10).getTime();
  const index = (await backend.invoke("timeline_day", { from: start, to: start + 86_399_999 })) as {
    frames: unknown[];
  };
  expect(index.frames.length).toBe(FRAMES_PER_DAY);
  const refusal = (call: Promise<unknown>) => call.then(() => null, (error: unknown) => error);
  expect(await refusal(backend.invoke("timeline_day", { from: 5, to: 4 }))).toEqual({
    code: "invalid_input",
    message: "a timeline window is at most one day",
  });
  expect(await refusal(backend.invoke("revoke_token", { id: 1 }))).toMatchObject({ code: "invalid_input" });
  expect(
    await refusal(backend.invoke("update_privacy", { update: { scrub_level: "standard" }, confirmWeaken: false })),
  ).toMatchObject({ code: "needs_confirmation" });
  expect(await refusal(backend.invoke("delete_all_data", { confirm: "yes" }))).toMatchObject({ code: "invalid_input" });
  await backend.invoke("delete_all_data", { confirm: "delete all data" });
  expect(mock.frameCount).toBe(0);
});
