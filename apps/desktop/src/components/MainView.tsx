// The window after onboarding: status and pause controls, search, settings.

import * as Tabs from "@radix-ui/react-tabs";

import { minutesLeft } from "../lib/format";
import { ipc } from "../lib/ipc";
import { describe, useApp } from "../store";
import { ForgetDialog } from "./ForgetDialog";
import { SearchPanel } from "./SearchPanel";
import { SettingsPanel } from "./SettingsPanel";
import { Button, Notice, StatusDot } from "./ui";

export function MainView() {
  const status = useApp((state) => state.status);
  const setStatus = useApp((state) => state.setStatus);
  const error = useApp((state) => state.error);
  const setError = useApp((state) => state.setError);
  const askForget = useApp((state) => state.askForget);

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
    <div className="flex h-full flex-col">
      <header className="flex items-center gap-3 border-b border-slate-800 px-5 py-3">
        {status !== null && <StatusDot state={status.state} />}
        <div className="flex-1">
          <p className="text-sm font-medium capitalize text-slate-100">{status?.state ?? "…"}</p>
          <p className="text-xs text-slate-400">
            {status?.reason}
            {status?.paused === true && left !== null && ` · ${left} min left`}
          </p>
        </div>
        {status?.paused === true ? (
          <Button variant="primary" onClick={() => void act(ipc.resume)}>
            Resume
          </Button>
        ) : (
          <>
            <Button onClick={() => void act(() => ipc.pause(15))}>Pause 15 min</Button>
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
      {error !== null && (
        <div className="px-5 pt-3">
          <Notice tone="error">{error}</Notice>
        </div>
      )}
      <Tabs.Root defaultValue="search" className="flex min-h-0 flex-1 flex-col">
        <Tabs.List aria-label="Sections" className="flex gap-1 border-b border-slate-800 px-5">
          {(["search", "settings"] as const).map((tab) => (
            <Tabs.Trigger
              key={tab}
              value={tab}
              className="border-b-2 border-transparent px-3 py-2 text-sm capitalize text-slate-400 data-[state=active]:border-teal-400 data-[state=active]:text-slate-100"
            >
              {tab}
            </Tabs.Trigger>
          ))}
        </Tabs.List>
        <Tabs.Content value="search" className="min-h-0 flex-1 overflow-y-auto">
          <SearchPanel />
        </Tabs.Content>
        <Tabs.Content value="settings" className="min-h-0 flex-1 overflow-y-auto">
          <SettingsPanel />
        </Tabs.Content>
      </Tabs.Root>
      <ForgetDialog />
    </div>
  );
}
