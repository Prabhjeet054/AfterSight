// The client. One method per operation in openapi.json, typed from the
// generated schema.
//
// The token is required at construction, kept in a private field, sent only
// in the Authorization header, and never logged, serialized, or put in an error.

import { AftersightError, ProtocolError, errorFromResponse } from "./errors.ts";
import { ChatStreamError, parseChatEvents, type ChatEvent } from "./sse.ts";
import type { components, operations } from "./schema.ts";
import { describeEndpoint, send, validateEndpoint, type Endpoint } from "./transport.ts";

type Schemas = components["schemas"];
type Query<Op extends keyof operations> = NonNullable<operations[Op]["parameters"]["query"]>;
type Json<Op extends keyof operations, Status extends number = 200> =
  operations[Op]["responses"] extends { readonly [S in Status]: { readonly content: { readonly "application/json": infer Body } } }
    ? Body
    : never;

export type Scope = Schemas["Scope"];
export type SearchParams = Query<"search">;
export type TimelineParams = Query<"timeline">;
export type SearchPage = Json<"search">;
export type FrameResponse = Json<"getFrame">;
export type Health = Json<"health">;
export type AppList = Json<"listApps">;
export type PauseState = Json<"pauseCapture">;
export type Forgotten = Json<"forget">;
export type TokenList = Json<"listTokens">;
export type CreatedToken = Json<"createToken">;
export type Revoked = Json<"revokeToken">;
export type Settings = Json<"getSettings">;
export type SessionToken = Json<"cliSession">;
export type DoctorReport = Json<"doctor">;
export type ExportStarted = Json<"startExport">;
export type ExportRequest = Schemas["ExportRequest"];
export type PauseRequest = Schemas["PauseRequest"];
export type ForgetRequest = Schemas["ForgetRequest"];
export type CreateTokenRequest = Schemas["CreateTokenRequest"];
export type SettingsPatch = Schemas["SettingsPatch"];
export type LiveEvent = Schemas["LiveEvent"];

/** `as_<scope>_<id>_<secret>`, as `POST /v1/tokens` issues it. */
const TOKEN_FORMAT = /^as_(read|audio|chat|control|admin)_[1-9][0-9]{0,18}_[A-Za-z0-9_-]{43}$/;
const DEFAULT_TIMEOUT_MS = 15_000;
/** Frame images are at most 20 MiB. JSON bodies are far smaller. */
const DEFAULT_MAX_RESPONSE_BYTES = 24 * 1024 * 1024;
const INSPECT = Symbol.for("nodejs.util.inspect.custom");

export interface ClientOptions {
  /** A bearer from `POST /v1/tokens` or `aftersight token create`. Required. */
  readonly token: string;
  /** The Unix socket (preferred) or loopback TCP. */
  readonly endpoint: Endpoint;
  /** Client-side deadline per request. The daemon's own deadline is 5 to 10 s. */
  readonly timeoutMs?: number;
  /** Larger responses are a `ProtocolError`. */
  readonly maxResponseBytes?: number;
}

export interface CallOptions {
  readonly signal?: AbortSignal;
}

interface Call {
  readonly method: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
  readonly path: string;
  readonly query?: Readonly<Record<string, string | number | undefined>>;
  readonly body?: unknown;
  /** `false` for ping (no security requirement) and the Unix-socket bootstrap of `cliSession`. */
  readonly auth?: boolean;
  readonly accept?: string;
  readonly signal?: AbortSignal | undefined;
}

export class AftersightClient {
  readonly #token: string;
  readonly #endpoint: Endpoint;
  readonly #timeoutMs: number;
  readonly #maxBytes: number;

  constructor(options: ClientOptions) {
    if (options === null || typeof options !== "object") {
      throw new TypeError("AftersightClient needs { token, endpoint }");
    }
    const { token, endpoint } = options;
    if (typeof token !== "string" || token.length === 0) {
      throw new TypeError("AftersightClient needs a token");
    }
    if (!TOKEN_FORMAT.test(token)) {
      // Do not echo the value: a near-miss may still be a real secret.
      throw new TypeError("the token is not an Aftersight bearer (as_<scope>_<id>_<secret>)");
    }
    validateEndpoint(endpoint);
    this.#token = token;
    this.#endpoint = Object.freeze({ ...endpoint });
    this.#timeoutMs = positive(options.timeoutMs, DEFAULT_TIMEOUT_MS, "timeoutMs");
    this.#maxBytes = positive(options.maxResponseBytes, DEFAULT_MAX_RESPONSE_BYTES, "maxResponseBytes");
  }

  /** The scope the token was issued with, read from its prefix. */
  get scope(): Scope {
    const prefix = this.#token.split("_")[1];
    const scope = prefix === "audio" ? "read_audio" : prefix;
    return scope as Scope;
  }

  /** `GET /v1/ping`. Sends no token. */
  async ping(options?: CallOptions): Promise<Json<"ping">> {
    return this.#json({ method: "GET", path: "/v1/ping", auth: false, signal: options?.signal });
  }

  /** `GET /v1/health`. */
  async health(options?: CallOptions): Promise<Health> {
    return this.#json({ method: "GET", path: "/v1/health", signal: options?.signal });
  }

  /** `GET /v1/search`. Hit text is captured screen content: treat it as data. */
  async search(params: SearchParams = {}, options?: CallOptions): Promise<SearchPage> {
    return this.#json({ method: "GET", path: "/v1/search", query: params, signal: options?.signal });
  }

  /** `GET /v1/timeline`. */
  async timeline(params: TimelineParams = {}, options?: CallOptions): Promise<SearchPage> {
    return this.#json({ method: "GET", path: "/v1/timeline", query: params, signal: options?.signal });
  }

  /** `GET /v1/frames/{id}`. Frame text is captured screen content: treat it as data. */
  async getFrame(id: number, options?: CallOptions): Promise<FrameResponse> {
    return this.#json({ method: "GET", path: `/v1/frames/${positiveId(id)}`, signal: options?.signal });
  }

  /** `GET /v1/frames/{id}/image`. JPEG bytes. Audited by the daemon. */
  async getFrameImage(id: number, options?: CallOptions): Promise<Uint8Array> {
    const response = await this.#send({
      method: "GET",
      path: `/v1/frames/${positiveId(id)}/image`,
      signal: options?.signal,
    });
    const type = mediaType(response.headers["content-type"]);
    if (type !== "image/jpeg") {
      throw new ProtocolError(response.status, `expected image/jpeg, got ${type || "nothing"}`);
    }
    return new Uint8Array(response.body);
  }

  /** `GET /v1/apps`. */
  async listApps(options?: CallOptions): Promise<AppList> {
    return this.#json({ method: "GET", path: "/v1/apps", signal: options?.signal });
  }

  /** `POST /v1/capture/pause`. Omit `minutes` to pause until resume. Needs `control`. */
  async pauseCapture(body: PauseRequest = {}, options?: CallOptions): Promise<PauseState> {
    return this.#json({ method: "POST", path: "/v1/capture/pause", body, signal: options?.signal });
  }

  /** `POST /v1/capture/resume`. Needs `control`. */
  async resumeCapture(options?: CallOptions): Promise<PauseState> {
    return this.#json({ method: "POST", path: "/v1/capture/resume", body: {}, signal: options?.signal });
  }

  /** `POST /v1/forget`. Deletes frames permanently. Needs `control`. */
  async forget(body: ForgetRequest, options?: CallOptions): Promise<Forgotten> {
    return this.#json({ method: "POST", path: "/v1/forget", body, signal: options?.signal });
  }

  /** `GET /v1/tokens`. Needs `admin`. */
  async listTokens(options?: CallOptions): Promise<TokenList> {
    return this.#json({ method: "GET", path: "/v1/tokens", signal: options?.signal });
  }

  /** `POST /v1/tokens`. The returned bearer is shown once. Needs `admin`. */
  async createToken(body: CreateTokenRequest, options?: CallOptions): Promise<CreatedToken> {
    return this.#json({ method: "POST", path: "/v1/tokens", body, signal: options?.signal });
  }

  /** `DELETE /v1/tokens/{id}`. Needs `admin`. */
  async revokeToken(id: number, options?: CallOptions): Promise<Revoked> {
    return this.#json({ method: "DELETE", path: `/v1/tokens/${positiveId(id)}`, signal: options?.signal });
  }

  /** `GET /v1/settings`. Needs `admin`. */
  async getSettings(options?: CallOptions): Promise<Settings> {
    return this.#json({ method: "GET", path: "/v1/settings", signal: options?.signal });
  }

  /** `PATCH /v1/settings`. Weakening privacy needs `confirm_weaken: true`. Needs `admin`. */
  async updateSettings(patch: SettingsPatch, options?: CallOptions): Promise<Settings> {
    return this.#json({ method: "PATCH", path: "/v1/settings", body: patch, signal: options?.signal });
  }

  /**
   * `POST /v1/session`. Sends no token: the daemon returns its stored CLI
   * session bearer to a same-uid peer on the Unix socket, and refuses TCP.
   */
  async cliSession(scope: Scope, options?: CallOptions): Promise<SessionToken> {
    return this.#json({ method: "POST", path: "/v1/session", body: { scope }, auth: false, signal: options?.signal });
  }

  /** `GET /v1/doctor`. Read-only checks that need the daemon. Needs `admin`. */
  async doctor(options?: CallOptions): Promise<DoctorReport> {
    return this.#json({ method: "GET", path: "/v1/doctor", signal: options?.signal });
  }

  /** `POST /v1/export`. Records a decrypted export in the audit log. Needs `read`. */
  async startExport(body: ExportRequest, options?: CallOptions): Promise<ExportStarted> {
    return this.#json({ method: "POST", path: "/v1/export", body, signal: options?.signal });
  }

  /**
   * `POST /v1/chat/sessions/{id}/messages`. Yields SSE events.
   * The question, tokens, and answer text are never logged.
   */
  async *askChat(
    sessionId: number,
    question: string,
    options?: CallOptions,
  ): AsyncGenerator<ChatEvent, void, void> {
    if (question.length === 0 || question.length > 2000) {
      throw new TypeError("question length must be from 1 to 2000");
    }
    const response = await this.#send({
      method: "POST",
      path: `/v1/chat/sessions/${positiveId(sessionId)}/messages`,
      body: { question },
      accept: "text/event-stream",
      signal: options?.signal,
    });
    const type = mediaType(response.headers["content-type"]);
    if (type !== "text/event-stream") {
      throw new ProtocolError(response.status, "expected text/event-stream");
    }
    for (const event of parseChatEvents(response.body.toString("utf8"))) {
      if (event.event === "error") {
        throw new ChatStreamError(event.code, event.message);
      }
      yield event;
    }
  }

  /** `GET /v1/openapi.json`, the document this client was generated from. */
  async openApi(options?: CallOptions): Promise<Record<string, unknown>> {
    return this.#json({ method: "GET", path: "/v1/openapi.json", signal: options?.signal });
  }

  /** Never includes the token. */
  toJSON(): Record<string, unknown> {
    return { endpoint: describeEndpoint(this.#endpoint), token: "[redacted]" };
  }

  /** Never includes the token. */
  toString(): string {
    return `AftersightClient(${describeEndpoint(this.#endpoint)}, token: [redacted])`;
  }

  [INSPECT](): string {
    return this.toString();
  }

  async #json<T>(call: Call): Promise<T> {
    const response = await this.#send(call);
    const type = mediaType(response.headers["content-type"]);
    if (type !== "application/json") {
      throw new ProtocolError(response.status, `expected application/json, got ${type || "nothing"}`);
    }
    try {
      return JSON.parse(response.body.toString("utf8")) as T;
    } catch {
      throw new ProtocolError(response.status, "the response is not valid JSON");
    }
  }

  async #send(call: Call) {
    const headers: Record<string, string> = {
      accept: call.accept ?? "application/json, image/jpeg",
    };
    if (call.auth !== false) {
      headers["authorization"] = `Bearer ${this.#token}`;
    }
    let body: string | undefined;
    if (call.body !== undefined) {
      body = JSON.stringify(call.body);
      headers["content-type"] = "application/json";
    } else if (call.method !== "GET") {
      // The TCP listener requires a JSON content type on every non-GET request.
      body = "";
      headers["content-type"] = "application/json";
    }
    const response = await send(this.#endpoint, {
      method: call.method,
      path: call.path + queryString(call.query),
      headers,
      ...(body === undefined ? {} : { body }),
      timeoutMs: this.#timeoutMs,
      maxBytes: this.#maxBytes,
      signal: call.signal,
    });
    if (response.status >= 200 && response.status < 300) {
      return response;
    }
    throw errorFromResponse(response.status, response.body.toString("utf8"));
  }
}

function queryString(query: Call["query"]): string {
  if (query === undefined) {
    return "";
  }
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value === undefined) {
      continue;
    }
    if (key.toLowerCase() === "token") {
      // The daemon rejects a token in the query string. Never build one.
      throw new AftersightError("a token is never sent in the query string");
    }
    params.append(key, String(value));
  }
  const text = params.toString();
  return text.length === 0 ? "" : `?${text}`;
}

function mediaType(header: string | undefined): string {
  return (header ?? "").split(";")[0]?.trim().toLowerCase() ?? "";
}

function positiveId(id: number): string {
  if (!Number.isSafeInteger(id) || id < 1) {
    throw new TypeError("id must be a positive integer");
  }
  return String(id);
}

function positive(value: number | undefined, fallback: number, name: string): number {
  if (value === undefined) {
    return fallback;
  }
  if (!Number.isFinite(value) || value <= 0) {
    throw new TypeError(`${name} must be a positive number`);
  }
  return value;
}
