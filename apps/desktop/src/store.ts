// App state: daemon status, settings, and which screen is shown.

import { create } from "zustand";

import { CommandError, ipc, type DesktopSettings, type Status } from "./lib/ipc";

export type Screen = "loading" | "onboarding" | "main";

interface AppState {
  readonly screen: Screen;
  readonly status: Status | null;
  readonly settings: DesktopSettings | null;
  readonly error: string | null;
  /** Minutes the tray asked to forget; the confirmation dialog is open. */
  readonly forgetMinutes: number | null;
  load: () => Promise<void>;
  setStatus: (status: Status) => void;
  setSettings: (settings: DesktopSettings) => void;
  setError: (error: string | null) => void;
  finishOnboarding: (status: Status) => void;
  askForget: (minutes: number | null) => void;
}

/** A sentence for any thrown value. Never includes a stack. */
export function describe(error: unknown): string {
  if (error instanceof CommandError) {
    return error.message;
  }
  return "Something went wrong.";
}

export const useApp = create<AppState>()((set) => ({
  screen: "loading",
  status: null,
  settings: null,
  error: null,
  forgetMinutes: null,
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
}));
