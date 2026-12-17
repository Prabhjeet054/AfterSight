// The pinned Phase 0 search client against a live Phase 1 daemon.
//
// Bun runs this file. The socket and bearer come from the environment. Without
// them the case is skipped, so a plain `bun test` does not need a daemon.

import { expect, test } from "bun:test";
import { connect } from "node:net";

import { readPhase0Search } from "./search.ts";

const socketPath = process.env["AFTERSIGHT_SOCKET"];
const token = process.env["AFTERSIGHT_TOKEN"];
const live = typeof socketPath === "string" && socketPath.length > 0 && typeof token === "string";

function get(path: string): Promise<unknown> {
  const socket = socketPath;
  const bearer = token;
  if (socket === undefined || bearer === undefined) {
    throw new Error("the daemon is not configured");
  }
  return new Promise((resolve, reject) => {
    const stream = connect(socket);
    const timer = setTimeout(() => {
      stream.destroy();
      reject(new Error("the daemon did not answer"));
    }, 2_000);
    let raw = Buffer.alloc(0);
    stream.on("data", (chunk: Buffer) => {
      raw = Buffer.concat([raw, chunk]);
      const split = raw.indexOf("\r\n\r\n");
      if (split < 0) {
        return;
      }
      const head = raw.subarray(0, split).toString("utf8");
      const body = raw.subarray(split + 4);
      const status = Number(/^HTTP\/1\.[01] (\d+)/.exec(head)?.[1] ?? 0);
      const length = Number(/content-length:\s*(\d+)/i.exec(head)?.[1]);
      if (!Number.isFinite(length) || body.length < length) {
        return;
      }
      clearTimeout(timer);
      stream.end();
      if (status !== 200) {
        reject(new Error(`HTTP ${status}`));
        return;
      }
      try {
        resolve(JSON.parse(body.subarray(0, length).toString("utf8")) as unknown);
      } catch {
        reject(new Error("the search page is not JSON"));
      }
    });
    stream.on("error", () => {
      clearTimeout(timer);
      reject(new Error("the daemon socket could not be read"));
    });
    stream.on("connect", () => {
      stream.write(
        `GET ${path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\nAuthorization: Bearer ${bearer}\r\n\r\n`,
      );
    });
  });
}

test.skipIf(!live)("phase 0 search against the phase 1 daemon", async () => {
  const queried = await get("/v1/search?q=alpha&limit=5");
  const page = readPhase0Search(queried);
  expect(page.untrusted).toBe(true);
  expect(page.hits.length).toBeGreaterThan(0);
  const hit = page.hits[0];
  expect(hit).toBeDefined();
  if (hit === undefined) {
    return;
  }
  expect(hit.frame_id).toBeGreaterThan(0);
  expect(hit.ts).toBeGreaterThan(0);
  expect(hit.app.length).toBeGreaterThan(0);
  expect(hit.snippet.includes("alpha")).toBe(true);
  expect(Number.isFinite(hit.rank)).toBe(true);
  expect(page.next === null || typeof page.next === "string").toBe(true);
  const raw = queried as Record<string, unknown>;
  expect("transcripts" in raw).toBe(false);

  const listed = readPhase0Search(await get("/v1/search?limit=5"));
  expect(listed.untrusted).toBe(true);
  expect(listed.hits.length).toBeGreaterThan(0);
  expect(listed.hits[0]?.frame_id).toBe(hit.frame_id);
}, 10_000);
