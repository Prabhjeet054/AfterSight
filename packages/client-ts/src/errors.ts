// Typed errors. Every API error code maps to one class. The map below is
// checked against the generated `ErrorCode` union, so a new code on the Rust
// side fails `npm run typecheck` until it has a class here.
//
// No error carries the request, its headers, or the token.

import type { components } from "./schema.ts";

/** A stable API error code such as `AS-API-401`. */
export type ErrorCode = components["schemas"]["ErrorCode"];

/** Base class for everything this client throws. */
export class AftersightError extends Error {
  override name = "AftersightError";
}

/** The daemon answered with a documented `{code, message}` error. */
export class ApiError extends AftersightError {
  override name = "ApiError";
  /** Stable code. Branch on this (or on the subclass), not on `message`. */
  readonly code: ErrorCode;
  /** HTTP status. Each code has exactly one. */
  readonly status: number;

  constructor(code: ErrorCode, status: number, message: string) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

/** `AS-API-400`: a parameter or body failed validation. */
export class BadRequestError extends ApiError {
  override name = "BadRequestError";
}
/** `AS-API-401`: the token is missing, malformed, wrong, or revoked. */
export class UnauthorizedError extends ApiError {
  override name = "UnauthorizedError";
}
/** `AS-API-403`: the token's scope is too low, or the Origin was refused. */
export class ForbiddenError extends ApiError {
  override name = "ForbiddenError";
}
/** `AS-API-404`: no such route or record. */
export class NotFoundError extends ApiError {
  override name = "NotFoundError";
}
/** `AS-API-408`: the request ran past the route deadline. */
export class RequestTimeoutError extends ApiError {
  override name = "RequestTimeoutError";
}
/** `AS-API-409`: the settings change weakens privacy without `confirm_weaken`. */
export class ConflictError extends ApiError {
  override name = "ConflictError";
}
/** `AS-API-413`: the body, or the stored image, is too large. */
export class PayloadTooLargeError extends ApiError {
  override name = "PayloadTooLargeError";
}
/** `AS-API-415`: TCP only, the content type is not JSON. */
export class UnsupportedMediaTypeError extends ApiError {
  override name = "UnsupportedMediaTypeError";
}
/** `AS-API-421`: TCP only, the Host header was refused. */
export class MisdirectedError extends ApiError {
  override name = "MisdirectedError";
}
/** `AS-API-429`: the rate limit, or this token's single image slot, is exhausted. */
export class RateLimitedError extends ApiError {
  override name = "RateLimitedError";
}
/** `AS-API-500`: the request failed inside the daemon. */
export class InternalError extends ApiError {
  override name = "InternalError";
}
/** `AS-API-501`: the route is not available in this build. */
export class NotImplementedError extends ApiError {
  override name = "NotImplementedError";
}
/** `AS-API-503`: the database, token store, or capture control is unavailable. */
export class UnavailableError extends ApiError {
  override name = "UnavailableError";
}

/** The socket or TCP connection failed, or the client-side deadline passed. */
export class TransportError extends AftersightError {
  override name = "TransportError";
}

/** The daemon's answer was not what the contract allows. */
export class ProtocolError extends AftersightError {
  override name = "ProtocolError";
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

type ApiErrorClass = new (code: ErrorCode, status: number, message: string) => ApiError;

/** Each code, its class, and the one status that carries it. */
export const ERRORS = {
  "AS-API-400": [BadRequestError, 400],
  "AS-API-401": [UnauthorizedError, 401],
  "AS-API-403": [ForbiddenError, 403],
  "AS-API-404": [NotFoundError, 404],
  "AS-API-408": [RequestTimeoutError, 408],
  "AS-API-409": [ConflictError, 409],
  "AS-API-413": [PayloadTooLargeError, 413],
  "AS-API-415": [UnsupportedMediaTypeError, 415],
  "AS-API-421": [MisdirectedError, 421],
  "AS-API-429": [RateLimitedError, 429],
  "AS-API-500": [InternalError, 500],
  "AS-API-501": [NotImplementedError, 501],
  "AS-API-503": [UnavailableError, 503],
} as const satisfies { readonly [Code in ErrorCode]: readonly [ApiErrorClass, number] };

const MAX_MESSAGE = 128;

function isErrorCode(value: unknown): value is ErrorCode {
  return typeof value === "string" && Object.hasOwn(ERRORS, value);
}

/**
 * Turns an error response into a typed error. A body that is not a documented
 * error, or whose code does not belong to the status, is a `ProtocolError`.
 * The returned message is the daemon's fixed sentence, never echoed input.
 */
export function errorFromResponse(status: number, body: string): AftersightError {
  let parsed: unknown;
  try {
    parsed = JSON.parse(body);
  } catch {
    return new ProtocolError(status, `HTTP ${status} without a JSON error body`);
  }
  if (typeof parsed !== "object" || parsed === null) {
    return new ProtocolError(status, `HTTP ${status} with a malformed error body`);
  }
  const { code, message } = parsed as { code?: unknown; message?: unknown };
  if (!isErrorCode(code)) {
    return new ProtocolError(status, `HTTP ${status} with an unknown error code`);
  }
  const [ErrorClass, expected] = ERRORS[code];
  if (expected !== status) {
    return new ProtocolError(status, `${code} arrived with HTTP ${status}, not ${expected}`);
  }
  const text = typeof message === "string" && message.length > 0 ? message : code;
  return new ErrorClass(code, status, text.slice(0, MAX_MESSAGE));
}
