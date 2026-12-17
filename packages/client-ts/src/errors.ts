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

/** A stable model error code such as `AS-MODEL-003`. */
export type ModelErrorCode = components["schemas"]["ModelErrorCode"];

/** The daemon refused a model install, delete, or manifest check. */
export class ModelError extends AftersightError {
  override name = "ModelError";
  readonly code: ModelErrorCode;
  readonly status: number;

  constructor(code: ModelErrorCode, status: number, message: string) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

/** `AS-MODEL-001`: the manifest signature did not verify. */
export class ModelSignatureError extends ModelError {
  override name = "ModelSignatureError";
}
/** `AS-MODEL-002`: the signed manifest breaks a rule. */
export class ModelManifestError extends ModelError {
  override name = "ModelManifestError";
}
/** `AS-MODEL-003`: a file's size or hash does not match the manifest. */
export class ModelIntegrityError extends ModelError {
  override name = "ModelIntegrityError";
}
/** `AS-MODEL-004`: the licence is not on the allowlist. */
export class ModelLicenceError extends ModelError {
  override name = "ModelLicenceError";
}
/** `AS-MODEL-005`: the download could not finish. */
export class ModelNetworkError extends ModelError {
  override name = "ModelNetworkError";
}
/** `AS-MODEL-006`: not enough free disk space. */
export class ModelDiskError extends ModelError {
  override name = "ModelDiskError";
}
/** `AS-MODEL-007`: the id is not in the signed manifest. */
export class ModelNotInManifestError extends ModelError {
  override name = "ModelNotInManifestError";
}
/** `AS-MODEL-008`: the model is not installed. */
export class ModelNotInstalledError extends ModelError {
  override name = "ModelNotInstalledError";
}
/** `AS-MODEL-009`: the download was cancelled. */
export class ModelCancelledError extends ModelError {
  override name = "ModelCancelledError";
}
/** `AS-MODEL-010`: this install is not allowed. */
export class ModelNotAllowedError extends ModelError {
  override name = "ModelNotAllowedError";
}
/** `AS-MODEL-011`: a folder operation failed. */
export class ModelIoError extends ModelError {
  override name = "ModelIoError";
}

type ModelErrorClass = new (code: ModelErrorCode, status: number, message: string) => ModelError;

/** Each model code, its class, and the one status that carries it. */
export const MODEL_ERRORS = {
  "AS-MODEL-001": [ModelSignatureError, 409],
  "AS-MODEL-002": [ModelManifestError, 409],
  "AS-MODEL-003": [ModelIntegrityError, 409],
  "AS-MODEL-004": [ModelLicenceError, 409],
  "AS-MODEL-005": [ModelNetworkError, 503],
  "AS-MODEL-006": [ModelDiskError, 503],
  "AS-MODEL-007": [ModelNotInManifestError, 404],
  "AS-MODEL-008": [ModelNotInstalledError, 404],
  "AS-MODEL-009": [ModelCancelledError, 409],
  "AS-MODEL-010": [ModelNotAllowedError, 409],
  "AS-MODEL-011": [ModelIoError, 503],
} as const satisfies { readonly [Code in ModelErrorCode]: readonly [ModelErrorClass, number] };

function modelErrorFrom(status: number, code: unknown, message: unknown): ModelError | undefined {
  if (typeof code !== "string" || !Object.hasOwn(MODEL_ERRORS, code)) {
    return undefined;
  }
  const modelCode = code as ModelErrorCode;
  const [ErrorClass, expected] = MODEL_ERRORS[modelCode];
  if (expected !== status) {
    return undefined;
  }
  const text = typeof message === "string" && message.length > 0 ? message : modelCode;
  return new ErrorClass(modelCode, status, text.slice(0, 128));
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
  const model = modelErrorFrom(status, code, message);
  if (model !== undefined) {
    return model;
  }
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
