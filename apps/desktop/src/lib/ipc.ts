// The only path from the UI to the daemon: the app's own Tauri commands.
// Each wrapper matches a command in src-tauri/src/commands.rs. Bearer tokens
// never reach this side; the Rust process holds them.

import { invoke } from "@tauri-apps/api/core";

export type TrayState = "recording" | "paused" | "degraded" | "faulted";

export interface Status {
  readonly state: TrayState;
  readonly reason: string;
  readonly paused: boolean;
  readonly paused_until: number | null;
}

export interface SearchHit {
  readonly frame_id: number;
  readonly ts: number;
  readonly app: string;
  readonly window_title: string | null;
  readonly snippet: string;
  readonly rank: number;
}

export interface SearchPage {
  readonly untrusted: true;
  readonly hits: readonly SearchHit[];
  readonly next: string | null;
}

export interface SearchRequest {
  readonly q: string;
  readonly app?: string;
  readonly from?: number;
  readonly to?: number;
  readonly limit?: number;
  readonly cursor?: string;
}

export interface Frame {
  readonly id: number;
  readonly ts: number;
  readonly monitor_id: number;
  readonly app: string;
  readonly bundle_id: string;
  readonly window_title: string | null;
  readonly url: string | null;
  readonly text: string;
  readonly text_source: "ax" | "ocr" | "none";
  readonly redaction_count: number;
}

export interface FrameResponse {
  readonly untrusted: true;
  readonly frame: Frame;
}

export interface AppCount {
  readonly bundle_id: string;
  readonly name: string;
  readonly frames: number;
}

export interface PauseState {
  readonly paused: boolean;
  readonly until: number | null;
}

export interface DesktopSettings {
  readonly capture_enabled: boolean;
  readonly excluded_bundle_ids: readonly string[];
  readonly default_excluded_bundle_ids: readonly string[];
  readonly pause_shortcut: string;
}

export interface PermissionGrants {
  readonly screen_recording: boolean;
  readonly accessibility: boolean;
}

export type PermissionKind = "screen_recording" | "accessibility";

export type TestCaptureReason =
  | "no_screen_recording"
  | "paused"
  | "locked"
  | "excluded"
  | "private_window"
  | "secure_field"
  | "protected"
  | "secret"
  | "disk"
  | "busy"
  | "timeout"
  | "error";

export interface TestCapture {
  readonly outcome: "stored" | "skipped" | "failed";
  readonly frame_id: number | null;
  readonly reason: TestCaptureReason | null;
}

export type ServiceStatus = "not_registered" | "enabled" | "requires_approval" | "not_found";

export interface DaemonStatus {
  readonly service: ServiceStatus;
  readonly reachable: boolean;
}

export type Link =
  | "screen_recording_settings"
  | "accessibility_settings"
  | "privacy_policy"
  | "project";

export type ErrorCode =
  | "invalid_input"
  | "daemon_unavailable"
  | "denied"
  | "unauthorized"
  | "forbidden"
  | "not_found"
  | "needs_confirmation"
  | "busy"
  | "rejected"
  | "protocol"
  | "service";

/** A command failure: a stable code and a sentence to show. */
export class CommandError extends Error {
  readonly code: ErrorCode;

  constructor(code: ErrorCode, message: string) {
    super(message);
    this.name = "CommandError";
    this.code = code;
  }
}

function isErrorShape(value: unknown): value is { code: ErrorCode; message: string } {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { code?: unknown }).code === "string" &&
    typeof (value as { message?: unknown }).message === "string"
  );
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (error: unknown) {
    if (isErrorShape(error)) {
      throw new CommandError(error.code, error.message);
    }
    throw new CommandError("protocol", "The app could not complete that request.");
  }
}

export const ipc = {
  status: () => call<Status>("get_status"),
  search: (request: SearchRequest) => call<SearchPage>("search", { request }),
  timeline: (request: SearchRequest) => call<SearchPage>("timeline", { request }),
  frame: (id: number) => call<FrameResponse>("get_frame", { id }),
  apps: () => call<{ untrusted: true; apps: readonly AppCount[] }>("list_apps"),
  pause: (minutes: number | null) => call<PauseState>("pause", { minutes }),
  resume: () => call<PauseState>("resume"),
  forgetLast: (minutes: number) => call<{ frames_removed: number }>("forget_last", { minutes }),
  settings: () => call<DesktopSettings>("get_settings"),
  setExcludedApps: (bundleIds: readonly string[], confirmWeaken: boolean) =>
    call<DesktopSettings>("set_excluded_apps", { bundleIds, confirmWeaken }),
  setPauseShortcut: (shortcut: string) =>
    call<DesktopSettings>("set_pause_shortcut", { shortcut }),
  permissions: () => call<PermissionGrants>("get_permissions"),
  requestPermission: (kind: PermissionKind) =>
    call<PermissionGrants>("request_permission", { kind }),
  testCapture: () => call<TestCapture>("run_test_capture"),
  enableCapture: () => call<Status>("enable_capture"),
  daemonStatus: () => call<DaemonStatus>("daemon_status"),
  startDaemon: () => call<DaemonStatus>("start_daemon"),
  stopDaemon: () => call<DaemonStatus>("stop_daemon"),
  openLoginItems: () => call<null>("open_login_items"),
  openLink: (link: Link) => call<null>("open_link", { link }),
} as const;

/** URL of a frame image, served by the app's `aftersight-frame` protocol. */
export function frameImageUrl(id: number): string {
  if (!Number.isSafeInteger(id) || id <= 0) {
    throw new CommandError("invalid_input", "The frame id must be a positive integer.");
  }
  return `aftersight-frame://localhost/${id}`;
}
