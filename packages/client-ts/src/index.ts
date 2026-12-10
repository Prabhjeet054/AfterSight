// Aftersight local API client for Node and Bun: the CLI, the MCP server, tests,
// and external tools. The desktop webview uses Tauri IPC, not this client.

export { AftersightClient } from "./client.ts";
export type {
  AppList,
  CallOptions,
  ClientOptions,
  CreatedToken,
  CreateTokenRequest,
  DoctorReport,
  ExportRequest,
  ExportStarted,
  ForgetRequest,
  Forgotten,
  FrameResponse,
  Health,
  LiveEvent,
  PauseRequest,
  PauseState,
  Revoked,
  Scope,
  SearchPage,
  SearchParams,
  SessionToken,
  Settings,
  SettingsPatch,
  TimelineParams,
  TokenList,
} from "./client.ts";
export {
  AftersightError,
  ApiError,
  BadRequestError,
  ConflictError,
  ERRORS,
  ForbiddenError,
  InternalError,
  MisdirectedError,
  NotFoundError,
  NotImplementedError,
  PayloadTooLargeError,
  ProtocolError,
  RateLimitedError,
  RequestTimeoutError,
  TransportError,
  UnauthorizedError,
  UnavailableError,
  UnsupportedMediaTypeError,
  errorFromResponse,
} from "./errors.ts";
export type { ErrorCode } from "./errors.ts";
export type { Endpoint } from "./transport.ts";
export type { components, operations, paths } from "./schema.ts";
