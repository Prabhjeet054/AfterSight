// Client tests against a fake daemon on a real Unix socket and on loopback TCP.
// The Rust contract tests check the real daemon against openapi.json; these
// check that the client speaks that contract and never leaks its token.

import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";
import { inspect } from "node:util";

import {
  AftersightClient,
  ApiError,
  BadRequestError,
  ERRORS,
  ForbiddenError,
  NotFoundError,
  ProtocolError,
  TransportError,
  UnauthorizedError,
  type SearchPage,
  type Settings,
} from "../src/index.ts";
import { errorCodeValues } from "../src/schema.ts";
import openapi from "../openapi.json" with { type: "json" };

const TOKEN = `as_admin_7_${"A".repeat(43)}`;

interface Seen {
  method: string;
  url: string;
  headers: IncomingMessage["headers"];
  body: string;
}

type Reply = { status: number; type?: string; body: string | Buffer };
let reply: (seen: Seen) => Reply = () => ({ status: 200, body: "{}" });
const seen: Seen[] = [];

function handler(req: IncomingMessage, res: ServerResponse): void {
  const chunks: Buffer[] = [];
  req.on("data", (chunk: Buffer) => chunks.push(chunk));
  req.on("end", () => {
    const request = {
      method: req.method ?? "",
      url: req.url ?? "",
      headers: req.headers,
      body: Buffer.concat(chunks).toString("utf8"),
    };
    seen.push(request);
    const out = reply(request);
    res.writeHead(out.status, { "content-type": out.type ?? "application/json" });
    res.end(out.body);
  });
}

function json(status: number, body: unknown): Reply {
  return { status, body: JSON.stringify(body) };
}

let dir = "";
let socketPath = "";
let unixServer: Server;
let tcpServer: Server;
let port = 0;

before(async () => {
  dir = mkdtempSync(join(tmpdir(), "as-client-"));
  socketPath = join(dir, "aftersight.sock");
  unixServer = createServer(handler);
  tcpServer = createServer(handler);
  await new Promise<void>((resolve) => unixServer.listen(socketPath, resolve));
  await new Promise<void>((resolve) => tcpServer.listen(0, "127.0.0.1", resolve));
  port = (tcpServer.address() as AddressInfo).port;
});

after(async () => {
  await new Promise((resolve) => unixServer.close(resolve));
  await new Promise((resolve) => tcpServer.close(resolve));
  rmSync(dir, { recursive: true, force: true });
});

function client(): AftersightClient {
  return new AftersightClient({ token: TOKEN, endpoint: { socketPath } });
}

function last(): Seen {
  const request = seen.at(-1);
  assert.ok(request, "no request reached the server");
  return request;
}

describe("construction", () => {
  test("a token is required and malformed ones are refused without being echoed", () => {
    const endpoint = { socketPath: "/nowhere" };
    // @ts-expect-error: the token is required.
    assert.throws(() => new AftersightClient({ endpoint }), TypeError);
    assert.throws(() => new AftersightClient({ token: "", endpoint }), TypeError);
    const nearMiss = `as_root_1_${"S".repeat(43)}`;
    assert.throws(
      () => new AftersightClient({ token: nearMiss, endpoint }),
      (error: Error) => error instanceof TypeError && !error.message.includes(nearMiss),
    );
  });

  test("only loopback TCP hosts are accepted", () => {
    // @ts-expect-error: other hosts are not part of the type either.
    assert.throws(() => new AftersightClient({ token: TOKEN, endpoint: { port: 1, host: "0.0.0.0" } }));
    assert.throws(() => new AftersightClient({ token: TOKEN, endpoint: { port: 70_000 } }));
  });

  test("the token never appears in inspect, JSON, or string forms", () => {
    const c = client();
    for (const text of [inspect(c), JSON.stringify(c), String(c), inspect(c, { showHidden: true, depth: 9 })]) {
      assert.ok(!text.includes(TOKEN), text);
      assert.ok(!text.includes("A".repeat(43)), text);
    }
    assert.equal(c.scope, "admin");
  });
});

describe("requests", () => {
  test("the bearer goes in Authorization only, over the Unix socket", async () => {
    reply = () => json(200, { untrusted: true, hits: [], next: null });
    const page: SearchPage = await client().search({ q: "a b&c", limit: 5 });
    assert.deepEqual(page.hits, []);
    const request = last();
    assert.equal(request.method, "GET");
    assert.equal(request.url, "/v1/search?q=a+b%26c&limit=5");
    assert.equal(request.headers.authorization, `Bearer ${TOKEN}`);
    assert.equal(request.headers.host, "localhost");
    assert.ok(!request.url.includes(TOKEN));
  });

  test("ping sends no token", async () => {
    reply = () => json(200, { ok: true });
    assert.deepEqual(await client().ping(), { ok: true });
    assert.equal(last().headers.authorization, undefined);
  });

  test("the CLI session sends no token; doctor and export do", async () => {
    reply = () => json(200, { scope: "read", token: TOKEN });
    await client().cliSession("read");
    assert.equal(last().headers.authorization, undefined);
    assert.equal(last().body, '{"scope":"read"}');
    reply = () => json(200, { checks: [] });
    await client().doctor();
    assert.equal(last().headers.authorization, `Bearer ${TOKEN}`);
    reply = () => json(200, { audit_id: 7 });
    assert.deepEqual(await client().startExport({ from: 0, to: 1 }), { audit_id: 7 });
    assert.equal(last().body, '{"from":0,"to":1}');
  });

  test("bodies are JSON with a JSON content type, including an empty resume", async () => {
    reply = () => json(200, { paused: true, until: null });
    await client().pauseCapture({ minutes: 5 });
    assert.equal(last().body, '{"minutes":5}');
    assert.equal(last().headers["content-type"], "application/json");
    await client().resumeCapture();
    assert.equal(last().body, "{}");
    reply = () => json(200, { revoked: true });
    await client().revokeToken(3);
    assert.equal(last().method, "DELETE");
    assert.equal(last().url, "/v1/tokens/3");
    assert.equal(last().headers["content-type"], "application/json");
  });

  test("TCP sends the exact Host header the daemon requires", async () => {
    reply = () => json(200, { ok: true });
    const tcp = new AftersightClient({ token: TOKEN, endpoint: { port } });
    await tcp.health();
    assert.equal(last().headers.host, `127.0.0.1:${port}`);
    const named = new AftersightClient({ token: TOKEN, endpoint: { port, host: "localhost" } });
    await named.health();
    assert.equal(last().headers.host, `localhost:${port}`);
  });

  test("frame images come back as bytes", async () => {
    reply = () => ({ status: 200, type: "image/jpeg", body: Buffer.from([0xff, 0xd8, 0xff]) });
    const bytes = await client().getFrameImage(42);
    assert.deepEqual([...bytes], [0xff, 0xd8, 0xff]);
    assert.equal(last().url, "/v1/frames/42/image");
    await assert.rejects(client().getFrame(0), TypeError);
    await assert.rejects(client().getFrame(1.5), TypeError);
  });

  test("a token-named query parameter is never built", async () => {
    const params = { q: "x", token: TOKEN } as unknown as Parameters<AftersightClient["search"]>[0];
    await assert.rejects(client().search(params), (error: Error) => !error.message.includes(TOKEN));
  });
});

describe("errors", () => {
  test("every documented code maps to its typed error", async () => {
    assert.deepEqual([...errorCodeValues].sort(), Object.keys(ERRORS).sort());
    for (const code of errorCodeValues) {
      const [ErrorClass, status] = ERRORS[code];
      reply = () => json(status, { code, message: "fixed sentence" });
      const error = await client().health().catch((caught: unknown) => caught);
      assert.ok(error instanceof ErrorClass, `${code} -> ${String(error)}`);
      assert.ok(error instanceof ApiError);
      assert.equal(error.code, code);
      assert.equal(error.status, status);
      assert.equal(error.message, "fixed sentence");
      assert.ok(!inspect(error).includes(TOKEN));
    }
  });

  test("the code-to-status table matches openapi.json", () => {
    const schemas = openapi.components.schemas as Record<string, { allOf?: unknown[] }>;
    for (const [code, [ErrorClass, status]] of Object.entries(ERRORS)) {
      const schemaName = Object.keys(schemas).find((name) =>
        JSON.stringify(schemas[name]?.allOf ?? []).includes(`"const":"${code}"`),
      );
      assert.ok(schemaName, `no error schema for ${code}`);
      const documented = Object.values(openapi.paths).some((item) =>
        Object.values(item).some((operation) => {
          const response = (operation as { responses?: Record<string, unknown> }).responses?.[status];
          return JSON.stringify(response ?? {}).includes(`#/components/schemas/${schemaName}`);
        }),
      );
      // 501 is declared for routes that are not served yet.
      assert.ok(documented || status === 501, `${code} (${ErrorClass.name}) is not documented at ${status}`);
    }
  });

  test("common errors surface as their subclasses", async () => {
    reply = () => json(401, { code: "AS-API-401", message: "authentication required" });
    await assert.rejects(client().health(), UnauthorizedError);
    reply = () => json(403, { code: "AS-API-403", message: "the token does not allow this request" });
    await assert.rejects(client().listTokens(), ForbiddenError);
    reply = () => json(404, { code: "AS-API-404", message: "the frame was not found" });
    await assert.rejects(client().getFrame(9), NotFoundError);
    reply = () => json(400, { code: "AS-API-400", message: "limit is out of range" });
    await assert.rejects(client().search({ limit: 0 }), BadRequestError);
  });

  test("off-contract answers are protocol errors", async () => {
    reply = () => json(404, { code: "AS-API-401", message: "wrong status for the code" });
    await assert.rejects(client().health(), ProtocolError);
    reply = () => json(418, { code: "AS-API-418", message: "unknown" });
    await assert.rejects(client().health(), ProtocolError);
    reply = () => ({ status: 500, type: "text/plain", body: "boom" });
    await assert.rejects(client().health(), ProtocolError);
    reply = () => ({ status: 200, type: "text/html", body: "<html>" });
    await assert.rejects(client().health(), ProtocolError);
    reply = () => ({ status: 200, body: "{not json" });
    await assert.rejects(client().health(), ProtocolError);
  });

  test("oversized responses are refused", async () => {
    reply = () => ({ status: 200, body: Buffer.alloc(4096, 0x20) });
    const small = new AftersightClient({ token: TOKEN, endpoint: { socketPath }, maxResponseBytes: 1024 });
    await assert.rejects(small.health(), ProtocolError);
  });

  test("an unreachable socket is a transport error that does not leak the token", async () => {
    const gone = new AftersightClient({ token: TOKEN, endpoint: { socketPath: join(dir, "missing.sock") } });
    await assert.rejects(gone.health(), (error: Error) => {
      assert.ok(error instanceof TransportError);
      assert.ok(!inspect(error).includes(TOKEN));
      return true;
    });
  });
});

// Compile-time checks: the generated types carry the server's shapes.
function typeChecks(page: SearchPage, settings: Settings): void {
  const hit = page.hits[0];
  if (hit) {
    hit.snippet satisfies string;
    hit.window_title satisfies string | null;
    // @ts-expect-error: responses are readonly.
    hit.snippet = "";
  }
  page.untrusted satisfies true;
  settings.privacy.scrub_level satisfies "strict" | "standard";
  settings.capture.jpeg_quality satisfies number;
}
void typeChecks;
