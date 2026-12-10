// Chooses onboarding or the main view, and follows the tray's events.

import { listen } from "@tauri-apps/api/event";
import { useEffect } from "react";

import type { Status } from "./lib/ipc";
import { MainView } from "./components/MainView";
import { Onboarding } from "./components/Onboarding";
import { describe, useApp } from "./store";

export function App() {
  const screen = useApp((state) => state.screen);
  const load = useApp((state) => state.load);
  const setStatus = useApp((state) => state.setStatus);
  const setError = useApp((state) => state.setError);
  const askForget = useApp((state) => state.askForget);

  useEffect(() => {
    load().catch((error: unknown) => {
      setError(describe(error));
    });
  }, [load, setError]);

  useEffect(() => {
    const health = listen<Status>("health", (event) => {
      setStatus(event.payload);
    });
    const forget = listen<number>("confirm-forget", (event) => {
      if (Number.isInteger(event.payload) && event.payload > 0 && event.payload <= 1_440) {
        askForget(event.payload);
      }
    });
    return () => {
      void health.then((stop) => {
        stop();
      });
      void forget.then((stop) => {
        stop();
      });
    };
  }, [setStatus, askForget]);

  if (screen === "loading") {
    return <p className="p-8 text-slate-400">Connecting to Aftersight…</p>;
  }
  return screen === "onboarding" ? <Onboarding /> : <MainView />;
}
