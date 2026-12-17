// The window after onboarding: a sidebar, the recording status with pause
// controls, the current screen, and app-wide keyboard shortcuts.

import { useEffect, type ReactNode } from "react";

import { minutesLeft, shortcutLabel } from "../lib/format";
import { ipc } from "../lib/ipc";
import { describe, useApp, VIEWS, type View } from "../store";
import { CommandPalette, HelpDialog } from "./CommandPalette";
import { ForgetDialog } from "./ForgetDialog";
import { DontRecordDialog, MeetingBanner } from "./Audio";
import { AskScreen } from "./AskScreen";
import { MeetingsScreen } from "./Meetings";
import { FrameViewer } from "./FrameViewer";
import { PrivacyScreen } from "./PrivacyScreen";
import { SearchScreen } from "./SearchScreen";
import { SettingsPanel } from "./SettingsPanel";
import { StatusScreen } from "./StatusScreen";
import { TimelineScreen } from "./TimelineScreen";
import { Button, Kbd, Notice, StatusDot } from "./ui";

const SCREENS: Readonly<Record<View, () => ReactNode>> = {
  timeline: () => <TimelineScreen />,
  search: () => <SearchScreen />,
  privacy: () => <PrivacyScreen />,
  status: () => <StatusScreen />,
  settings: () => <SettingsPanel />,
  meetings: () => <MeetingsScreen />,
  ask: () => <AskScreen />,
};

/** True when a key press belongs to a text field, not to the app. */
export function typingIn(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  return target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName);
}

/** App-wide shortcuts: ⌘K, ⌘1–7, "/", "?". */
export function useGlobalKeys(): void {
  const setView = useApp((state) => state.setView);
  const setPalette = useApp((state) => state.setPalette);
  const setHelp = useApp((state) => state.setHelp);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const { paletteOpen, frameId, helpOpen, forgetMinutes, dontRecordConfirm } = useApp.getState();
      if (event.metaKey && !event.altKey && !event.ctrlKey && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPalette(!paletteOpen);
        return;
      }
      const modal = paletteOpen || frameId !== null || helpOpen || forgetMinutes !== null || dontRecordConfirm;
      if (event.metaKey && !event.altKey && !event.ctrlKey && !event.shiftKey) {
        const view = VIEWS.find((entry) => entry.key === event.key);
        if (view !== undefined && !modal) {
          event.preventDefault();
          setView(view.id);
        }
        return;
      }
      if (modal || typingIn(event.target) || event.ctrlKey || event.altKey || event.metaKey) {
        return;
      }
      if (event.key === "/") {
        event.preventDefault();
        setView("search");
        // Already on Search: the box exists, so focus it now.
        document.getElementById("search-input")?.focus();
      } else if (event.key === "?") {
        event.preventDefault();
        setHelp(true);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
    };
  }, [setView, setPalette, setHelp]);
}

export function MainView() {
  const status = useApp((state) => state.status);
  const setStatus = useApp((state) => state.setStatus);
  const error = useApp((state) => state.error);
  const setError = useApp((state) => state.setError);
  const askForget = useApp((state) => state.askForget);
  const dontRecordConfirm = useApp((state) => state.dontRecordConfirm);
  const askDontRecord = useApp((state) => state.askDontRecord);
  const view = useApp((state) => state.view);
  const setView = useApp((state) => state.setView);
  const setPalette = useApp((state) => state.setPalette);
  const shortcut = useApp((state) => state.settings?.pause_shortcut ?? "");
  useGlobalKeys();

  const act = async (action: () => Promise<unknown>) => {
    setError(null);
    try {
      await action();
      setStatus(await ipc.status());
    } catch (failure: unknown) {
      setError(describe(failure));
    }
  };

  const left = status === null ? null : minutesLeft(status.paused_until);

  return (
    <div className="flex h-full">
      <nav aria-label="Sections" className="flex w-48 shrink-0 flex-col gap-1 border-r border-line bg-surface p-3">
        <p className="px-2 pb-2 text-sm font-semibold text-fg">Aftersight</p>
        {VIEWS.map((entry) => (
          <button
            key={entry.id}
            type="button"
            aria-current={view === entry.id ? "page" : undefined}
            aria-keyshortcuts={`Meta+${entry.key}`}
            onClick={() => {
              setView(entry.id);
            }}
            className={`flex items-center justify-between rounded-md px-2 py-1.5 text-left text-sm focus-visible:outline-2 focus-visible:outline-accent ${
              view === entry.id ? "bg-raised font-medium text-fg" : "text-fg-soft hover:bg-raised"
            }`}
          >
            {entry.label}
            <span className="text-[11px] text-faint">⌘{entry.key}</span>
          </button>
        ))}
        <div className="mt-auto flex flex-col gap-2 px-2 text-xs text-faint">
          <button
            type="button"
            onClick={() => {
              setPalette(true);
            }}
            className="flex items-center justify-between rounded-md border border-line px-2 py-1.5 text-left text-muted hover:bg-raised focus-visible:outline-2 focus-visible:outline-accent"
          >
            Search & commands <Kbd>⌘K</Kbd>
          </button>
          <p>
            Press <Kbd>?</Kbd> for shortcuts
          </p>
        </div>
      </nav>
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex items-center gap-3 border-b border-line px-5 py-3">
          {status !== null && <StatusDot state={status.state} />}
          <div className="min-w-0 flex-1" role="status" aria-live="polite">
            <p className="text-sm font-medium capitalize text-fg">{status?.state ?? "…"}</p>
            <p className="truncate text-xs text-muted">
              {status?.reason}
              {status?.paused === true && left !== null && ` · ${left} min left`}
              {status?.audio === "live" && " · Audio: recording"}
              {status?.audio === "muted" && " · Audio: muted"}
            </p>
          </div>
          {status?.paused === true ? (
            <Button variant="primary" onClick={() => void act(ipc.resume)}>
              Resume
            </Button>
          ) : (
            <>
              <Button onClick={() => void act(() => ipc.pause(15))} title={`Toggle anywhere with ${shortcutLabel(shortcut)}`}>
                Pause 15 min
              </Button>
              <Button onClick={() => void act(() => ipc.pause(60))}>Pause 1 h</Button>
            </>
          )}
          <Button
            variant="ghost"
            onClick={() => {
              askForget(15);
            }}
          >
            Forget…
          </Button>
        </header>
        <MeetingBanner />
        {error !== null && (
          <div className="px-5 pt-3">
            <Notice tone="error">{error}</Notice>
          </div>
        )}
        <main className="min-h-0 flex-1 overflow-y-auto">{SCREENS[view]()}</main>
      </div>
      <FrameViewer />
      <CommandPalette />
      <HelpDialog />
      <ForgetDialog />
      <DontRecordDialog
        open={dontRecordConfirm}
        onClose={() => {
          askDontRecord(false);
        }}
      />
    </div>
  );
}
