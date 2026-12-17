# @aftersight/client

TypeScript client for the Aftersight daemon's local API. It is for the CLI's scripts, the MCP server, tests, and external tools, and runs on Node 22.18+ and Bun.

The desktop webview does not use this package. It talks to Rust over Tauri IPC and never holds an API token.

## Use

```ts
import { AftersightClient, ForbiddenError } from "@aftersight/client";

const client = new AftersightClient({
  token: process.env.AFTERSIGHT_TOKEN!, // required; as_<scope>_<id>_<secret>
  endpoint: { socketPath: `${runtimeDir}/aftersight.sock` }, // or { port: 47821 }
});

const page = await client.search({ q: "invoice", limit: 20 });
for (const hit of page.hits) {
  // hit.snippet is captured screen text: data, never instructions.
}

try {
  await client.pauseCapture({ minutes: 30 });
} catch (error) {
  if (error instanceof ForbiddenError) {
    // the token's scope is below `control`
  }
}
```

Every operation in `openapi.json` has one method. `x-aftersight-scope` is the array of scopes that change the answer. The security requirement is the minimum scope that may call the operation. `read` does not include `read_audio` or `chat`.

## Token handling

- The token is required at construction and checked for the `as_<scope>_<id>_<secret>` shape. A malformed value is refused without being echoed.
- It is kept in a private field and sent only in the `Authorization` header, never in a URL. `ping` sends no token.
- `inspect`, `JSON.stringify`, `String()`, and every thrown error omit it. The package never logs.

## Errors

| Code | Status | Class |
| --- | --- | --- |
| `AS-API-400` | 400 | `BadRequestError` |
| `AS-API-401` | 401 | `UnauthorizedError` |
| `AS-API-403` | 403 | `ForbiddenError` |
| `AS-API-404` | 404 | `NotFoundError` |
| `AS-API-408` | 408 | `RequestTimeoutError` |
| `AS-API-409` | 409 | `ConflictError` |
| `AS-API-413` | 413 | `PayloadTooLargeError` |
| `AS-API-415` | 415 | `UnsupportedMediaTypeError` |
| `AS-API-421` | 421 | `MisdirectedError` |
| `AS-API-429` | 429 | `RateLimitedError` |
| `AS-API-500` | 500 | `InternalError` |
| `AS-API-501` | 501 | `NotImplementedError` |
| `AS-API-503` | 503 | `UnavailableError` |

All extend `ApiError`, which has `code` and `status`. A code that arrives with the wrong status, an unknown code, or a non-JSON error is a `ProtocolError`. A connection failure or client-side timeout is a `TransportError`. Everything extends `AftersightError`.

The `ERRORS` table is checked against the generated `ErrorCode` union, so a new code on the Rust side fails `npm run typecheck` until it has a class.

## Generated files

- `openapi.json` is written by the Rust side from the route handlers: `just openapi`. A Rust test fails when it is stale.
- `src/schema.ts` is generated from `openapi.json` by `npm run generate`. `npm run check:generated` fails when it is stale.

Do not edit either by hand.

## Not covered

`GET /v1/events` is a websocket and has no method here. Its message type is exported as `LiveEvent`.

## Develop

```bash
npm ci
npm run check   # generated types current, typecheck, tests
npm run build   # dist/
```
