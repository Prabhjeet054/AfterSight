// Settings: the pause shortcut, audio, the background service, and updates.
// Exclusions and everything else about what is kept live on the Privacy screen.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import * as Separator from "@radix-ui/react-separator";
import { useEffect, useState, type KeyboardEvent } from "react";

import { shortcutFromKey, shortcutLabel } from "../lib/format";
import { ipc, type DaemonStatus, type UpdateInfo } from "../lib/ipc";
import { describe, useApp } from "../store";
import { AudioSettings } from "./Audio";
import { ModelSettings } from "./ModelSettings";
import { SearchSettings } from "./SearchSettings";
import { Button, Notice } from "./ui";

const SERVICE_TEXT: Readonly<Record<DaemonStatus["service"], string>> = {
  enabled: "Installed. Starts at login and restarts if it stops.",
  not_registered: "Not installed. Nothing is recorded.",
  requires_approval: "Waiting for your approval in System Settings > General > Login Items.",
  not_found: "Not installed. Nothing is recorded.",
};

export function SettingsPanel() {
  return (
    <div className="mx-auto flex max-w-3xl flex-col gap-7 px-8 pb-10 pt-7">
      <h1 className="text-[26px] leading-tight text-fg">Settings</h1>
      <ShortcutSetting />
      <Separator.Root className="h-px bg-line" />
      <section className="flex flex-col gap-3" aria-labelledby="audio">
        <h2 id="audio" className="text-[17px] font-bold text-fg">
          Audio
        </h2>
        <AudioSettings />
      </section>
      <Separator.Root className="h-px bg-line" />
      <section className="flex flex-col gap-3" aria-labelledby="models">
        <h2 id="models" className="text-[17px] font-bold text-fg">
          Models
        </h2>
        <ModelSettings />
      </section>
      <Separator.Root className="h-px bg-line" />
      <section className="flex flex-col gap-3" aria-labelledby="search-settings">
        <h2 id="search-settings" className="text-[17px] font-bold text-fg">
          Search
        </h2>
        <SearchSettings />
      </section>
      <Separator.Root className="h-px bg-line" />
      <ServiceSetting />
      <Separator.Root className="h-px bg-line" />
      <UpdateSetting />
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
      <h2 id="shortcut" className="text-[17px] font-bold text-fg">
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
      <h2 id="service" className="text-[17px] font-bold text-fg">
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

/**
 * Updates are checked only when the user asks: a check is a request to the
 * release server, and Aftersight makes no network request on its own. The app
 * verifies the package's signature and version before it installs anything.
 */
function UpdateSetting() {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [message, setMessage] = useState<{ tone: "error" | "ok"; text: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [confirming, setConfirming] = useState(false);

  const check = async () => {
    setBusy(true);
    setMessage(null);
    try {
      setInfo(await ipc.checkForUpdate());
    } catch (error: unknown) {
      setInfo(null);
      setMessage({ tone: "error", text: describe(error) });
    } finally {
      setBusy(false);
    }
  };

  const install = async (version: string) => {
    setBusy(true);
    setMessage(null);
    try {
      await ipc.installUpdate(version);
      setMessage({ tone: "ok", text: "Installed. Aftersight is restarting." });
    } catch (error: unknown) {
      setMessage({ tone: "error", text: describe(error) });
    } finally {
      setBusy(false);
    }
  };

  const version = info?.available === true ? info.version : null;
  return (
    <section className="flex flex-col gap-3" aria-labelledby="updates">
      <h2 id="updates" className="text-[17px] font-bold text-fg">
        Updates
      </h2>
      <p className="text-sm text-muted">
        Checking contacts the release server on GitHub. Aftersight never checks on its own.
      </p>
      {info !== null && !info.available && (
        <Notice tone="info">Aftersight {info.current} is the latest version.</Notice>
      )}
      {version !== null && (
        <div className="flex flex-col gap-1 rounded-md border border-line p-3 text-sm">
          <p className="font-medium text-fg">Version {version} is available</p>
          <p className="text-muted">You have {info?.current}.</p>
          {info?.notes != null && <p className="whitespace-pre-wrap text-fg-soft">{info.notes}</p>}
        </div>
      )}
      {message !== null && <Notice tone={message.tone}>{message.text}</Notice>}
      <div className="flex gap-2">
        <Button disabled={busy} onClick={() => void check()}>
          Check for updates
        </Button>
        {version !== null && (
          <Button
            variant="primary"
            disabled={busy}
            onClick={() => {
              setConfirming(true);
            }}
          >
            Install {version}…
          </Button>
        )}
      </div>
      <AlertDialog.Root open={confirming} onOpenChange={setConfirming}>
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
          <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[26rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
            <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">Install {version}?</AlertDialog.Title>
            <AlertDialog.Description className="text-sm text-fg-soft">
              Aftersight checks the package&apos;s signature and version, replaces the app and the background
              service, and restarts both. Recording resumes when they are back.
            </AlertDialog.Description>
            <div className="flex justify-end gap-2">
              <AlertDialog.Cancel asChild>
                <Button>Not now</Button>
              </AlertDialog.Cancel>
              <AlertDialog.Action asChild>
                <Button
                  variant="primary"
                  onClick={() => {
                    if (version !== null) {
                      void install(version);
                    }
                  }}
                >
                  Install and restart
                </Button>
              </AlertDialog.Action>
            </div>
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </section>
  );
}
