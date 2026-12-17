// App state: daemon status, settings, navigation, and the day index cache.

import { create } from "zustand";

import { CommandError, ipc, type DayIndex, type DesktopSettings, type Status } from "./lib/ipc";

export type Screen = "loading" | "onboarding" | "main";

export type View = "timeline" | "search" | "privacy" | "status" | "settings" | "meetings" | "ask";

export const VIEWS: readonly { readonly id: View; readonly label: string; readonly key: string }[] = [
  { id: "timeline", label: "Timeline", key: "1" },
  { id: "search", label: "Search", key: "2" },
  { id: "privacy", label: "Privacy", key: "3" },
  { id: "status", label: "Status", key: "4" },
  { id: "settings", label: "Settings", key: "5" },
  { id: "meetings", label: "Meetings", key: "6" },
  { id: "ask", label: "Ask", key: "7" },
];

export type DayEntry =
  | { readonly state: "loading" }
  | { readonly state: "ready"; readonly index: DayIndex }
  | { readonly state: "error"; readonly error: string };

/** Days kept in memory; the oldest-used is dropped first. */
const MAX_DAYS = 4;

interface AppState {
  readonly screen: Screen;
  readonly status: Status | null;
  readonly settings: DesktopSettings | null;
  readonly error: string | null;
  /** Minutes the tray asked to forget; the confirmation dialog is open. */
  readonly forgetMinutes: number | null;
  /** The tray asked to confirm "Don't record this meeting". */
  readonly dontRecordConfirm: boolean;
  readonly view: View;
  /** The meeting open on the Meetings screen. */
  readonly meetingId: number | null;
  /** A transcript moment to highlight in that meeting, Unix milliseconds. */
  readonly meetingAt: number | null;
  /** A question the command palette handed to Ask. Empty opens the screen only. */
  readonly askQuestion: string | null;
  /** The frame open in the viewer. */
  readonly frameId: number | null;
  readonly paletteOpen: boolean;
  readonly helpOpen: boolean;
  /** Search box text, kept across views so ⌘K → "Search for…" can hand off. */
  readonly query: string;
  /** Day indexes by local-midnight start. */
  readonly days: Readonly<Record<number, DayEntry>>;
  /** Bumped when history changes (forget, delete), so views reload. */
  readonly dataVersion: number;
  load: () => Promise<void>;
  setStatus: (status: Status) => void;
  setSettings: (settings: DesktopSettings) => void;
  setError: (error: string | null) => void;
  finishOnboarding: (status: Status) => void;
  askForget: (minutes: number | null) => void;
  askDontRecord: (open: boolean) => void;
  setView: (view: View) => void;
  openMeeting: (id: number | null) => void;
  openMeetingAt: (id: number, at: number) => void;
  /** Opens Ask. A non-empty question is sent once the screen is showing. */
  setAsk: (question: string) => void;
  openFrame: (id: number | null) => void;
  setPalette: (open: boolean) => void;
  setHelp: (open: boolean) => void;
  setQuery: (query: string) => void;
  ensureDay: (dayStart: number, dayEnd: number) => void;
  historyChanged: () => void;
  restartAfterErase: () => void;
}

/** A sentence for any thrown value. Never includes a stack. */
export function describe(error: unknown): string {
  if (error instanceof CommandError) {
    return error.message;
  }
  return "Something went wrong.";
}

let dayOrder: number[] = [];

export const useApp = create<AppState>()((set, get) => ({
  screen: "loading",
  status: null,
  settings: null,
  error: null,
  forgetMinutes: null,
  dontRecordConfirm: false,
  view: "timeline",
  meetingId: null,
  meetingAt: null,
  askQuestion: null,
  frameId: null,
  paletteOpen: false,
  helpOpen: false,
  query: "",
  days: {},
  dataVersion: 0,
  load: async () => {
    const status = await ipc.status();
    try {
      const settings = await ipc.settings();
      set({
        status,
        settings,
        error: null,
        screen: settings.capture_enabled ? "main" : "onboarding",
      });
    } catch (error: unknown) {
      // No daemon yet: onboarding starts with the background service.
      set({ status, settings: null, error: describe(error), screen: "onboarding" });
    }
  },
  setStatus: (status) => {
    set({ status });
  },
  setSettings: (settings) => {
    set({ settings });
  },
  setError: (error) => {
    set({ error });
  },
  finishOnboarding: (status) => {
    set((state) => ({
      status,
      screen: "main",
      settings: state.settings === null ? null : { ...state.settings, capture_enabled: true },
    }));
  },
  askForget: (minutes) => {
    set({ forgetMinutes: minutes });
  },
  askDontRecord: (open) => {
    set({ dontRecordConfirm: open });
  },
  setView: (view) => {
    set({ view, paletteOpen: false });
  },
  openMeeting: (meetingId) => {
    set({ meetingId, meetingAt: null, view: "meetings", paletteOpen: false });
  },
  openMeetingAt: (meetingId, meetingAt) => {
    set({ meetingId, meetingAt, view: "meetings", paletteOpen: false });
  },
  setAsk: (askQuestion) => {
    set({ askQuestion, view: "ask", paletteOpen: false });
  },
  openFrame: (frameId) => {
    set({ frameId, paletteOpen: false });
  },
  setPalette: (paletteOpen) => {
    set({ paletteOpen });
  },
  setHelp: (helpOpen) => {
    set({ helpOpen });
  },
  setQuery: (query) => {
    set({ query });
  },
  ensureDay: (dayStart, dayEnd) => {
    dayOrder = [dayStart, ...dayOrder.filter((day) => day !== dayStart)];
    const existing = get().days[dayStart];
    if (existing !== undefined && existing.state !== "error") {
      return;
    }
    const evicted = dayOrder.slice(MAX_DAYS);
    dayOrder = dayOrder.slice(0, MAX_DAYS);
    const version = get().dataVersion;
    set((state) => {
      const days: Record<number, DayEntry> = { ...state.days, [dayStart]: { state: "loading" } };
      for (const day of evicted) {
        // eslint-disable-next-line @typescript-eslint/no-dynamic-delete -- bounded cache keyed by day
        delete days[day];
      }
      return { days };
    });
    ipc
      .timelineDay(dayStart, dayEnd)
      .then((index) => {
        if (get().dataVersion === version) {
          set((state) => ({ days: { ...state.days, [dayStart]: { state: "ready", index } } }));
        }
      })
      .catch((error: unknown) => {
        if (get().dataVersion === version) {
          set((state) => ({
            days: { ...state.days, [dayStart]: { state: "error", error: describe(error) } },
          }));
        }
      });
  },
  historyChanged: () => {
    dayOrder = [];
    set((state) => ({ days: {}, dataVersion: state.dataVersion + 1 }));
  },
  restartAfterErase: () => {
    dayOrder = [];
    set((state) => ({
      screen: "loading",
      days: {},
      frameId: null,
      dataVersion: state.dataVersion + 1,
      status: null,
      settings: null,
    }));
    // The daemon exits after erasing; launchd starts a fresh one with
    // capture off, and `load` then lands on onboarding.
    const started = Date.now();
    const retry = () => {
      get()
        .load()
        .catch(() => {
          if (Date.now() - started < 90_000) {
            setTimeout(retry, 2_000);
          } else {
            set({ screen: "onboarding", error: "The background service has not restarted yet." });
          }
        });
    };
    setTimeout(retry, 1_500);
  },
}));
