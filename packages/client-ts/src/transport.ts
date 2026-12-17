// HTTP/1.1 over the daemon's Unix socket or 127.0.0.1, with `node:http`, which
// Node and Bun both provide. The desktop webview does not use this: it talks
// to Rust over Tauri IPC.

import { request as httpRequest, type IncomingHttpHeaders } from "node:http";

import { ProtocolError, TransportError } from "./errors.ts";

/** Where the daemon listens. */
export type Endpoint =
  /** The Unix socket, normally `<runtime_dir>/aftersight.sock`. Preferred. */
  | { readonly socketPath: string }
  /** Loopback TCP. Only when `api.tcp_enabled` is on. The host is fixed. */
  | { readonly port: number; readonly host?: "127.0.0.1" | "localhost" };

export interface RawRequest {
  readonly method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  readonly path: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly body?: string;
  readonly timeoutMs: number;
  readonly maxBytes: number;
  readonly signal?: AbortSignal | undefined;
}

export interface RawResponse {
  readonly status: number;
  readonly headers: IncomingHttpHeaders;
  readonly body: Buffer;
}

export function describeEndpoint(endpoint: Endpoint): string {
  return "socketPath" in endpoint
    ? `unix:${endpoint.socketPath}`
    : `${endpoint.host ?? "127.0.0.1"}:${endpoint.port}`;
}

export function validateEndpoint(endpoint: Endpoint): void {
  if ("socketPath" in endpoint) {
    if (typeof endpoint.socketPath !== "string" || endpoint.socketPath.length === 0) {
      throw new TypeError("socketPath must be a non-empty path");
    }
    return;
  }
  const { port, host } = endpoint;
  if (!Number.isInteger(port) || port < 1 || port > 65_535) {
    throw new TypeError("port must be an integer from 1 to 65535");
  }
  if (host !== undefined && host !== "127.0.0.1" && host !== "localhost") {
    // The daemon binds 127.0.0.1 only and rejects any other Host header.
    throw new TypeError('host must be "127.0.0.1" or "localhost"');
  }
}

export function send(endpoint: Endpoint, raw: RawRequest): Promise<RawResponse> {
  const target =
    "socketPath" in endpoint
      ? { socketPath: endpoint.socketPath, host: "localhost" }
      : { host: "127.0.0.1", port: endpoint.port };
  // The daemon checks Host on TCP: exactly 127.0.0.1:<port> or localhost:<port>.
  const host =
    "socketPath" in endpoint ? "localhost" : `${endpoint.host ?? "127.0.0.1"}:${endpoint.port}`;
  const headers: Record<string, string> = { ...raw.headers, host };
  if (raw.body !== undefined) {
    headers["content-length"] = String(Buffer.byteLength(raw.body));
  }

  return new Promise<RawResponse>((resolve, reject) => {
    let settled = false;
    const fail = (error: Error): void => {
      if (!settled) {
        settled = true;
        reject(error);
      }
    };
    const req = httpRequest(
      { ...target, method: raw.method, path: raw.path, headers, signal: raw.signal },
      (res) => {
        const chunks: Buffer[] = [];
        let size = 0;
        res.on("data", (chunk: Buffer) => {
          size += chunk.length;
          if (size > raw.maxBytes) {
            res.destroy();
            fail(new ProtocolError(res.statusCode ?? 0, "the response is larger than allowed"));
            return;
          }
          chunks.push(chunk);
        });
        res.on("error", () => fail(new TransportError("the response was interrupted")));
        res.on("end", () => {
          if (settled) {
            return;
          }
          settled = true;
          resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(chunks) });
        });
      },
    );
    req.setTimeout(raw.timeoutMs, () => {
      req.destroy();
      fail(new TransportError(`no response from the daemon within ${raw.timeoutMs} ms`));
    });
    // The underlying error can include the socket path or address, which is
    // fine, but never headers: those hold the bearer.
    req.on("error", (error: NodeJS.ErrnoException) => {
      const reason = raw.signal?.aborted ? "aborted" : (error.code ?? "connection failed");
      fail(new TransportError(`cannot reach the daemon at ${describeEndpoint(endpoint)} (${reason})`));
    });
    if (raw.body !== undefined) {
      req.write(raw.body);
    }
    req.end();
  });
}
