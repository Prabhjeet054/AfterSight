// Settings: the pause shortcut and the background service. Exclusions and
// everything else about what is kept live on the Privacy screen.

import * as Separator from "@radix-ui/react-separator";
import { useEffect, useState, type KeyboardEvent } from "react";

import { shortcutFromKey, shortcutLabel } from "../lib/format";
import { ipc, type DaemonStatus } from "../lib/ipc";
import { describe, useApp } from "../store";
import { Button, Notice } from "./ui";

const SERVICE_TEXT: Readonly<Record<DaemonStatus["service"], string>> = {
  enabled: "Installed. Starts at login and restarts if it stops.",
  not_registered: "Not installed. Nothing is recorded.",
  requires_approval: "Waiting for your approval in System Settings > General > Login Items.",
  not_found: "This build has no bundled service. Use `aftersight service install`.",
};

export function SettingsPanel() {
  return (
    <div className="mx-auto flex max-w-3xl flex-col gap-6 p-5">
      <h1 className="text-lg font-semibold text-fg">Settings</h1>
      <ShortcutSetting />
      <Separator.Root className="h-px bg-line" />
      <ServiceSetting />
      <Separator.Root className="h-px bg-line" />
      <section className="flex gap-2" aria-label="About">
        <Button variant="ghost" onClick={() => void ipc.openLink("privacy_policy")}>
          Privacy policy
        </Button>
        <Button variant="ghost" onClick={() => void ipc.openLink("project")}>
          About Aftersight
        </Button>
      </section>
    </div>
  );
}

function ShortcutSetting() {
  const settings = useApp((state) => state.settings);
  const setSettings = useApp((state) => state.setSettings);
  const [recording, setRecording] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  const save = async (shortcut: string) => {
    setMessage(null);
    try {
      setSettings(await ipc.setPauseShortcut(shortcut));
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const onKey = (event: KeyboardEvent<HTMLButtonElement>) => {
    if (!recording) {
      return;
    }
    event.preventDefault();
    if (event.code === "Escape") {
      setRecording(false);
      return;
    }
    const shortcut = shortcutFromKey(event);
    if (shortcut !== null) {
      setRecording(false);
      void save(shortcut);
    }
  };

  return (
    <section className="flex flex-col gap-3" aria-labelledby="shortcut">
      <h2 id="shortcut" className="font-medium text-fg">
        Pause shortcut
      </h2>
      <p className="text-sm text-muted">
        Toggles pause from any app. Use Control, Option, or Command with a letter, digit, or F1–F12.
      </p>
      <div className="flex items-center gap-2">
        <Button
          onKeyDown={onKey}
          onClick={() => {
            setRecording(true);
          }}
          onBlur={() => {
            setRecording(false);
          }}
          aria-live="polite"
          className="min-w-32 font-mono"
        >
          {recording ? "Press keys…" : shortcutLabel(settings?.pause_shortcut ?? "")}
        </Button>
        <Button variant="ghost" onClick={() => void save("Alt+Super+P")}>
          Reset to ⌥⌘P
        </Button>
        <Button variant="ghost" onClick={() => void save("")}>
          Turn off
        </Button>
      </div>
      {message !== null && <Notice tone="error">{message}</Notice>}
    </section>
  );
}

function ServiceSetting() {
  const [status, setStatus] = useState<DaemonStatus | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    ipc
      .daemonStatus()
      .then(setStatus)
      .catch((error: unknown) => {
        setMessage(describe(error));
      });
  }, []);

  const run = async (action: () => Promise<DaemonStatus>) => {
    setBusy(true);
    setMessage(null);
    try {
      setStatus(await action());
    } catch (error: unknown) {
      setMessage(describe(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="flex flex-col gap-3" aria-labelledby="service">
      <h2 id="service" className="font-medium text-fg">
        Background service
      </h2>
      <p className="text-sm text-muted">
        {status === null ? "Checking…" : SERVICE_TEXT[status.service]}
        {status !== null && (status.reachable ? " Running." : " Not running.")}
      </p>
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div className="flex gap-2">
        <Button disabled={busy} onClick={() => void run(ipc.startDaemon)}>
          {status?.service === "enabled" ? "Restart" : "Start"}
        </Button>
        <Button
          variant="danger"
          disabled={busy || status?.service !== "enabled"}
          onClick={() => void run(ipc.stopDaemon)}
        >
          Stop recording service
        </Button>
        {status?.service === "requires_approval" && (
          <Button onClick={() => void ipc.openLoginItems()}>Open Login Items</Button>
        )}
      </div>
    </section>
  );
}
