// An in-memory stand-in for the Tauri commands, used by `VITE_MOCK=1` (the UI
// in a plain browser) and by component tests. It mirrors the Rust commands'
// shapes and their main refusals; it is never part of a production build.

import type {
  Backend,
  CatalogApp,
  DayFrame,
  DesktopSettings,
  Frame,
  Health,
  PrivacySettings,
  PrivacyUpdate,
  SearchHit,
  SearchRequest,
  Status,
  TokenSummary,
} from "../lib/ipc";
import { DELETE_ALL_PHRASE } from "../lib/ipc";
import { appColor } from "../lib/timeline";
import { APPS, frameDetail, frameSvg, generateFrames, MOCK_MARKER, type FixtureFrame } from "./fixtures";

export interface MockOptions {
  /** Milliseconds each command takes. */
  readonly latency?: number;
  /** Start before onboarding is done. */
  readonly onboarding?: boolean;
  readonly now?: number;
}

class Refusal extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

const DEFAULT_EXCLUDED = ["com.agilebits.onepassword7", "com.apple.keychainaccess", "com.bitwarden.desktop"];
const DEFAULT_MCP = ["com.apple.mail", "com.tinyspeck.slackmacgap"];

/** Every command the mock answers. Kept equal to src-tauri's COMMANDS by a test. */
export const MOCK_COMMANDS = [
  "get_status",
  "search",
  "timeline",
  "get_frame",
  "list_apps",
  "pause",
  "resume",
  "forget_last",
  "get_settings",
  "set_excluded_apps",
  "set_pause_shortcut",
  "get_permissions",
  "request_permission",
  "run_test_capture",
  "enable_capture",
  "daemon_status",
  "start_daemon",
  "stop_daemon",
  "open_login_items",
  "open_link",
  "get_health",
  "timeline_day",
  "forget_range",
  "get_storage",
  "list_tokens",
  "revoke_token",
  "get_privacy",
  "update_privacy",
  "app_catalog",
  "delete_all_data",
  "check_for_update",
  "install_update",
] as const;

export class MockDaemon {
  private updateChecked = false;
  /** Versions `install_update` accepted; the real app restarts instead. */
  readonly updatesInstalled: string[] = [];
  private frames: FixtureFrame[];
  private readonly details = new Map<number, Frame>();
  private readonly images = new Map<number, string>();
  private readonly listeners = new Map<string, Set<(payload: unknown) => void>>();
  private pausedUntil: number | null | "open" = null;
  private captureEnabled: boolean;
  private privacy: PrivacySettings;
  private shortcut = "Alt+Super+P";
  private tokens: TokenSummary[];
  private captured = 0;
  readonly calls: { command: string; args: Record<string, unknown> | undefined }[] = [];
  readonly latency: number;
  readonly now: number;

  constructor(options: MockOptions = {}) {
    this.latency = options.latency ?? 0;
    this.now = options.now ?? Date.now();
    this.frames = generateFrames(this.now);
    this.captureEnabled = options.onboarding !== true;
    this.privacy = {
      excluded_bundle_ids: [...DEFAULT_EXCLUDED],
      default_excluded_bundle_ids: DEFAULT_EXCLUDED,
      excluded_window_title_patterns: ["*Private Browsing*"],
      scrub_level: "strict",
      skip_private_browsing: true,
      keep_days: 30,
      max_storage_gb: 20,
      mcp_excluded_bundle_ids: [...DEFAULT_MCP],
      default_mcp_excluded_bundle_ids: DEFAULT_MCP,
    };
    this.tokens = [
      { id: 1, name: "desktop", scope: "admin", created_at: this.now - 86_400_000, last_used_at: this.now },
      { id: 2, name: "cli-session-501", scope: "admin", created_at: this.now - 3_600_000, last_used_at: null },
      { id: 3, name: "claude-desktop", scope: "read", created_at: this.now - 7 * 86_400_000, last_used_at: this.now - 60_000 },
      { id: 4, name: "backup-script", scope: "read", created_at: this.now - 30 * 86_400_000, last_used_at: null },
    ];
  }

  get frameCount(): number {
    return this.frames.length;
  }

  backend(): Backend {
    return {
      invoke: async (command, args) => {
        this.calls.push({ command, args });
        if (this.latency > 0) {
          await new Promise((resolve) => setTimeout(resolve, this.latency));
        }
        try {
          return this.handle(command, args ?? {});
        } catch (error: unknown) {
          if (error instanceof Refusal) {
            // Shaped like the Rust CommandError the real IPC rejects with.
            // eslint-disable-next-line @typescript-eslint/only-throw-error -- mirrors Tauri's rejection value
            throw { code: error.code, message: error.message };
          }
          throw error;
        }
      },
      listen: (event, handler) => {
        const set = this.listeners.get(event) ?? new Set();
        set.add(handler);
        this.listeners.set(event, set);
        return Promise.resolve(() => {
          set.delete(handler);
        });
      },
      frameUrl: (id) => this.imageUrl(id),
    };
  }

  emit(event: string, payload: unknown): void {
    for (const handler of this.listeners.get(event) ?? []) {
      handler(payload);
    }
  }

  private imageUrl(id: number): string {
    const cached = this.images.get(id);
    if (cached !== undefined) {
      return cached;
    }
    const row = this.frames.find((frame) => frame.id === id);
    const svg = row === undefined ? "<svg xmlns='http://www.w3.org/2000/svg'/>" : frameSvg(this.detail(row), appColor(row.app));
    const url =
      typeof URL.createObjectURL === "function"
        ? URL.createObjectURL(new Blob([svg], { type: "image/svg+xml" }))
        : `blob:mock/${id}`;
    this.images.set(id, url);
    // Bounded: revoke the oldest once many have been made.
    if (this.images.size > 400) {
      const [oldest] = this.images;
      if (oldest !== undefined) {
        this.images.delete(oldest[0]);
        if (typeof URL.revokeObjectURL === "function") {
          URL.revokeObjectURL(oldest[1]);
        }
      }
    }
    return url;
  }

  private detail(row: FixtureFrame): Frame {
    let frame = this.details.get(row.id);
    if (frame === undefined) {
      frame = frameDetail(row);
      this.details.set(row.id, frame);
    }
    return frame;
  }

  private paused(): boolean {
    if (this.pausedUntil === "open") {
      return true;
    }
    return this.pausedUntil !== null && this.pausedUntil > Date.now();
  }

  private status(): Status {
    const paused = this.paused();
    return {
      state: paused ? "paused" : "recording",
      reason: paused ? "Paused" : this.captureEnabled ? "Recording" : "Recording is off until setup finishes",
      paused,
      paused_until: typeof this.pausedUntil === "number" ? this.pausedUntil : null,
    };
  }

  private health(): Health {
    const paused = this.paused();
    const skips = Array.from({ length: 16 }, (_, index) => (index < 13 ? [5321, 12, 4, 0, 187, 9, 3, 0, 0, 0, 0, 1, 2][index] ?? 0 : 0));
    this.captured += 3;
    return {
      state: paused ? "paused" : "running",
      reasons: [],
      last_frame_persisted_at: this.frames.at(-1)?.ts ?? null,
      last_trigger_at: Date.now() - 2_000,
      disk_free_bytes: 212_000_000_000,
      db_ok: true,
      permissions: { screen_recording: true, accessibility: true },
      recovery: null,
      healthy: true,
      pause: { paused, until: typeof this.pausedUntil === "number" ? this.pausedUntil : null },
      metrics: {
        frames_captured: 8_412 + this.captured,
        frames_skipped_same: 5_321,
        frames_dropped_backpressure: 2,
        ocr_runs: 1_204,
        scrub_hits: 377,
        db_write_errors: 0,
        gate_skips: skips,
      },
    };
  }

  private filtered(request: SearchRequest): FixtureFrame[] {
    const app = request.app;
    const appMatches = (row: FixtureFrame) =>
      app === undefined || row.app === app || APPS[row.appIndex]?.bundle_id === app;
    return this.frames.filter(
      (row) =>
        (request.from === undefined || row.ts >= request.from) &&
        (request.to === undefined || row.ts <= request.to) &&
        appMatches(row),
    );
  }

  private page(rows: FixtureFrame[], request: SearchRequest, snippet: (frame: Frame) => string) {
    const limit = Math.min(200, Math.max(1, request.limit ?? 50));
    const offset = request.cursor === undefined ? 0 : Number(request.cursor);
    const newest = rows.slice().reverse();
    const slice = newest.slice(offset, offset + limit);
    const hits: SearchHit[] = slice.map((row) => {
      const frame = this.detail(row);
      return { frame_id: row.id, ts: row.ts, app: row.app, window_title: frame.window_title, snippet: snippet(frame), rank: 1 };
    });
    const next = offset + limit < newest.length ? String(offset + limit) : null;
    return { untrusted: true as const, hits, next };
  }

  private search(request: SearchRequest) {
    const words = request.q
      .toLowerCase()
      .split(/\s+/)
      .filter((word) => word.length > 0);
    if (words.length === 0) {
      throw new Refusal("invalid_input", "the query is empty");
    }
    const rows = this.filtered(request).filter((row) => {
      const frame = this.detail(row);
      const haystack = `${frame.text}\n${frame.window_title ?? ""}`.toLowerCase();
      return words.every((word) => haystack.includes(word.replace(/\*$/, "")));
    });
    return this.page(rows, request, (frame) => {
      const lower = frame.text.toLowerCase();
      const at = Math.max(0, lower.indexOf(words[0] ?? ""));
      const start = Math.max(0, at - 40);
      const body = frame.text.slice(start, start + 160).replace(/\n/g, " ");
      return `${start > 0 ? "…" : ""}${body}${start + 160 < frame.text.length ? "…" : ""}`;
    });
  }

  private remove(from: number, to: number): { frames_removed: number } {
    const before = this.frames.length;
    this.frames = this.frames.filter((row) => row.ts < from || row.ts > to);
    return { frames_removed: before - this.frames.length };
  }

  private catalog(): CatalogApp[] {
    const installed: CatalogApp[] = APPS.map((app, index) => ({
      bundle_id: app.bundle_id,
      name: app.name,
      running: index < 5,
      installed: true,
    }));
    return [
      ...installed,
      { bundle_id: "com.agilebits.onepassword7", name: "1Password 7", running: true, installed: true },
      { bundle_id: "com.apple.keychainaccess", name: "Keychain Access", running: false, installed: true },
      { bundle_id: "com.spotify.client", name: "Spotify", running: true, installed: true },
      { bundle_id: "com.apple.MobileSMS", name: "Messages", running: true, installed: true },
    ].sort((a, b) => a.name.localeCompare(b.name));
  }

  private updatePrivacy(update: PrivacyUpdate, confirm: boolean): PrivacySettings {
    const current = this.privacy;
    const removes = (before: readonly string[], after: readonly string[] | undefined) =>
      after !== undefined && before.some((id) => !after.includes(id));
    const weaker =
      removes(current.excluded_bundle_ids, update.excluded_bundle_ids) ||
      removes(current.excluded_window_title_patterns, update.excluded_window_title_patterns) ||
      removes(current.mcp_excluded_bundle_ids, update.mcp_excluded_bundle_ids) ||
      (update.scrub_level === "standard" && current.scrub_level === "strict") ||
      (update.skip_private_browsing === false && current.skip_private_browsing) ||
      (update.keep_days !== undefined && update.keep_days > current.keep_days);
    if (Object.keys(update).length === 0) {
      throw new Refusal("invalid_input", "nothing to change");
    }
    if (update.keep_days !== undefined && (update.keep_days < 1 || update.keep_days > 3650)) {
      throw new Refusal("invalid_input", "history is kept 1 to 3650 days");
    }
    if (weaker && !confirm) {
      throw new Refusal("needs_confirmation", "This change makes capture less private.");
    }
    this.privacy = { ...current, ...update };
    return this.privacy;
  }

  private settings(): DesktopSettings {
    return {
      capture_enabled: this.captureEnabled,
      excluded_bundle_ids: this.privacy.excluded_bundle_ids,
      default_excluded_bundle_ids: DEFAULT_EXCLUDED,
      pause_shortcut: this.shortcut,
    };
  }

  private handle(command: string, args: Record<string, unknown>): unknown {
    const number = (key: string) => {
      const value = args[key];
      if (typeof value !== "number" || !Number.isSafeInteger(value)) {
        throw new Refusal("invalid_input", `${key} must be an integer`);
      }
      return value;
    };
    switch (command) {
      case "get_status":
        return this.status();
      case "get_health":
        return this.health();
      case "search":
        return this.search(args["request"] as SearchRequest);
      case "timeline": {
        const request = args["request"] as SearchRequest;
        return this.page(this.filtered(request), request, (frame) => frame.text.slice(0, 500));
      }
      case "timeline_day": {
        const from = number("from");
        const to = number("to");
        if (from < 0 || from > to || to - from > 26 * 3_600_000) {
          throw new Refusal("invalid_input", "a timeline window is at most one day");
        }
        const rows = this.filtered({ q: "", from, to });
        const frames: DayFrame[] = rows.slice(-20_000).map(({ id, ts, app, title }) => ({ id, ts, app, title }));
        return { frames, truncated: rows.length > 20_000 };
      }
      case "get_frame": {
        const id = number("id");
        const row = this.frames.find((frame) => frame.id === id);
        if (id <= 0) {
          throw new Refusal("invalid_input", "the frame id must be positive");
        }
        if (row === undefined) {
          throw new Refusal("not_found", "That frame no longer exists.");
        }
        return { untrusted: true, frame: this.detail(row) };
      }
      case "list_apps": {
        const counts = new Map<number, number>();
        for (const row of this.frames) {
          counts.set(row.appIndex, (counts.get(row.appIndex) ?? 0) + 1);
        }
        return {
          untrusted: true,
          apps: [...counts].map(([index, frames]) => ({
            bundle_id: APPS[index]?.bundle_id ?? "",
            name: APPS[index]?.name ?? "",
            frames,
          })),
        };
      }
      case "pause": {
        const minutes = args["minutes"];
        this.pausedUntil = typeof minutes === "number" ? Date.now() + minutes * 60_000 : "open";
        this.emit("health", this.status());
        return { paused: true, until: typeof this.pausedUntil === "number" ? this.pausedUntil : null };
      }
      case "resume":
        this.pausedUntil = null;
        this.emit("health", this.status());
        return { paused: false, until: null };
      case "forget_last": {
        const minutes = number("minutes");
        return this.remove(Date.now() - minutes * 60_000, Date.now());
      }
      case "forget_range": {
        const from = number("from");
        const to = number("to");
        if (from < 0 || from > to || to - from > 86_400_000) {
          throw new Refusal("invalid_input", "forget covers at most 24 hours at a time");
        }
        return this.remove(from, to);
      }
      case "get_settings":
        return this.settings();
      case "set_excluded_apps":
        this.privacy = { ...this.privacy, excluded_bundle_ids: args["bundleIds"] as string[] };
        return this.settings();
      case "set_pause_shortcut":
        this.shortcut = String(args["shortcut"]);
        return this.settings();
      case "get_permissions":
      case "request_permission":
        return { screen_recording: true, accessibility: true };
      case "run_test_capture":
        return { outcome: "stored", frame_id: this.frames.at(-1)?.id ?? null, reason: null };
      case "enable_capture":
        this.captureEnabled = true;
        return this.status();
      case "daemon_status":
      case "start_daemon":
        return { service: "enabled", reachable: true };
      case "stop_daemon":
        return { service: "not_registered", reachable: false };
      case "open_login_items":
      case "open_link":
        return null;
      case "get_storage": {
        const media = this.frames.length * 180_000;
        return {
          used_bytes: media + 412_000_000,
          media_bytes: media,
          cap_bytes: this.privacy.max_storage_gb * 1_000_000_000,
          disk_free_bytes: 212_000_000_000,
          partial: false,
        };
      }
      case "list_tokens":
        return { tokens: this.tokens };
      case "revoke_token": {
        const id = number("id");
        const token = this.tokens.find((entry) => entry.id === id);
        if (token === undefined) {
          throw new Refusal("not_found", "no such token");
        }
        if (token.name === "desktop" || token.name.startsWith("cli-session")) {
          throw new Refusal("invalid_input", "this is the app's or the CLI's own session token");
        }
        this.tokens = this.tokens.filter((entry) => entry.id !== id);
        return { revoked: true };
      }
      case "get_privacy":
        return this.privacy;
      case "update_privacy":
        return this.updatePrivacy(args["update"] as PrivacyUpdate, args["confirmWeaken"] === true);
      case "app_catalog":
        return this.catalog();
      case "delete_all_data":
        if (args["confirm"] !== DELETE_ALL_PHRASE) {
          throw new Refusal("invalid_input", "type `delete all data` to confirm");
        }
        this.frames = [];
        this.details.clear();
        this.captureEnabled = false;
        return { key_destroyed: true, files_removed: true, restarting: true };
      case "check_for_update":
        this.updateChecked = true;
        return {
          available: true,
          current: "0.1.0",
          version: "0.1.1",
          date: "2026-12-18T09:00:00Z",
          notes: "Fixes from the first testers. <b>Notes are shown as text.</b>",
        };
      case "install_update":
        if (!this.updateChecked || args["version"] !== "0.1.1") {
          throw new Refusal("update", "Check for updates again before installing.");
        }
        this.updatesInstalled.push(args["version"]);
        return null;
      default:
        throw new Refusal("forbidden", `unknown command ${command}`);
    }
  }
}

/** Installs a mock daemon as the app's backend. Browser-mock mode only. */
export async function installMock(): Promise<MockDaemon> {
  const { setBackend } = await import("../lib/ipc");
  const params = new URLSearchParams(window.location.search);
  const daemon = new MockDaemon({ latency: 40, onboarding: params.has("onboarding") });
  setBackend(daemon.backend());
  document.documentElement.dataset["backend"] = MOCK_MARKER;
  // Browser tests read the mock's call log and state through this handle.
  (window as unknown as { __aftersightMock?: MockDaemon }).__aftersightMock = daemon;
  // Deep links for development and screenshots: ?view=search&q=plan&frame=997&palette
  const { useApp, VIEWS } = await import("../store");
  (window as unknown as { __aftersightStore?: typeof useApp }).__aftersightStore = useApp;
  const view = VIEWS.find((entry) => entry.id === params.get("view"));
  const frame = Number(params.get("frame"));
  useApp.setState({
    ...(view === undefined ? {} : { view: view.id }),
    ...(params.has("q") ? { query: params.get("q") ?? "" } : {}),
    ...(Number.isSafeInteger(frame) && frame > 0 ? { frameId: frame } : {}),
    paletteOpen: params.has("palette"),
  });
  return daemon;
}
