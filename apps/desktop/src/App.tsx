// Chooses onboarding or the main view, and follows the tray's events.

import { useEffect } from "react";

import { onEvent, type Status } from "./lib/ipc";
import { MainView } from "./components/MainView";
import { Onboarding } from "./components/Onboarding";
import { describe, useApp } from "./store";

export function App() {
  const screen = useApp((state) => state.screen);
  const load = useApp((state) => state.load);
  const setStatus = useApp((state) => state.setStatus);
  const setError = useApp((state) => state.setError);
  const askForget = useApp((state) => state.askForget);
  const askDontRecord = useApp((state) => state.askDontRecord);

  useEffect(() => {
    load().catch((error: unknown) => {
      setError(describe(error));
    });
  }, [load, setError]);

  useEffect(() => {
    const health = onEvent("health", (payload) => {
      setStatus(payload as Status);
    });
    const forget = onEvent("confirm-forget", (payload) => {
      if (typeof payload === "number" && Number.isInteger(payload) && payload > 0 && payload <= 1_440) {
        askForget(payload);
      }
    });
    const dontRecord = onEvent("confirm-dont-record", () => {
      askDontRecord(true);
    });
    return () => {
      void health.then((stop) => {
        stop();
      });
      void forget.then((stop) => {
        stop();
      });
      void dontRecord.then((stop) => {
        stop();
      });
    };
  }, [setStatus, askForget, askDontRecord]);

  if (screen === "loading") {
    return <p className="p-8 text-muted">Connecting to Aftersight…</p>;
  }
  return screen === "onboarding" ? <Onboarding /> : <MainView />;
}
