// First run: background service, what is and is not captured, exclusions,
// Screen Recording, Accessibility, a test capture, audio (optional, off unless
// the user turns it on), then capture on.
//
// Continuous capture stays off until the last step: the daemon writes its
// first settings with capture disabled, and only "Start recording" turns it on.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import * as Checkbox from "@radix-ui/react-checkbox";
import { useCallback, useEffect, useState, type SubmitEvent } from "react";

import { shortcutLabel, testCaptureMessage } from "../lib/format";
import {
  CommandError,
  frameImageUrl,
  ipc,
  type Frame,
  type PermissionGrants,
  type PermissionKind,
  type TestCapture,
} from "../lib/ipc";
import { CAPTURED, LIMITATION, NEVER_CAPTURED, SCRUBBED, STORED } from "../lib/privacy";
import { describe, useApp } from "../store";
import { AudioSetup } from "./Audio";
import { Button, Notice } from "./ui";

export const STEPS = [
  "service",
  "privacy",
  "exclusions",
  "screen_recording",
  "accessibility",
  "test",
  "audio",
  "enable",
] as const;
export type Step = (typeof STEPS)[number];

const TITLES: Readonly<Record<Step, string>> = {
  service: "Start the background service",
  privacy: "What Aftersight keeps, and what it never does",
  exclusions: "Apps that are never captured",
  screen_recording: "Allow Screen Recording",
  accessibility: "Allow Accessibility",
  test: "Try one capture",
  audio: "Turn on audio",
  enable: "Start recording",
};

export function Onboarding({ initial }: { readonly initial?: Step }) {
  const settings = useApp((state) => state.settings);
  const [step, setStep] = useState<Step>(initial ?? (settings === null ? "service" : "privacy"));
  const index = STEPS.indexOf(step);
  const next = useCallback(() => {
    const following = STEPS[STEPS.indexOf(step) + 1];
    if (following !== undefined) {
      setStep(following);
    }
  }, [step]);

  return (
    <main className="mx-auto flex h-full max-w-2xl flex-col gap-6 px-8 py-10">
      <header className="flex flex-col gap-2">
        <p className="text-xs uppercase tracking-wider text-muted">
          Step {index + 1} of {STEPS.length}
        </p>
        <h1 className="text-2xl font-semibold text-fg">{TITLES[step]}</h1>
        <ol className="flex gap-1" aria-label="Progress">
          {STEPS.map((name, position) => (
            <li
              key={name}
              aria-current={name === step ? "step" : undefined}
              className={`h-1 flex-1 rounded ${position <= index ? "bg-accent" : "bg-control"}`}
            />
          ))}
        </ol>
      </header>
      <section className="flex flex-1 flex-col gap-4 overflow-y-auto">
        {step === "service" && <ServiceStep onDone={next} />}
        {step === "privacy" && <PrivacyStep onDone={next} />}
        {step === "exclusions" && <ExclusionsStep onDone={next} />}
        {step === "screen_recording" && <PermissionStep kind="screen_recording" onDone={next} />}
        {step === "accessibility" && <PermissionStep kind="accessibility" onDone={next} />}
        {step === "test" && <TestStep onDone={next} />}
        {step === "audio" && <AudioSetup onDone={next} onSkip={next} />}
        {step === "enable" && <EnableStep />}
      </section>
    </main>
  );
}

function ServiceStep({ onDone }: { readonly onDone: () => void }) {
  const setSettings = useApp((state) => state.setSettings);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [approval, setApproval] = useState(false);

  const start = async () => {
    setBusy(true);
    setMessage(null);
    try {
      const status = await ipc.startDaemon();
      if (status.service === "requires_approval") {
        setApproval(true);
        setMessage("macOS needs you to allow Aftersight in Login Items.");
      } else if (status.reachable) {
        setSettings(await ipc.settings());
        onDone();
      } else {
        setMessage("The service started but is not answering yet. Try again in a moment.");
      }
    } catch (error: unknown) {
      setMessage(describe(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <p className="text-fg-soft">
        Aftersight records in a small background service, aftersightd. It keeps running when this
        window is closed, and starts when you log in. You can stop it from Settings at any time.
      </p>
      <p className="text-fg-soft">
        Starting it does not start recording. Recording begins only at the last step.
      </p>
      {message !== null && <Notice tone="warn">{message}</Notice>}
      <div className="flex gap-2">
        <Button variant="primary" disabled={busy} onClick={() => void start()}>
          {busy ? "Starting…" : "Start the service"}
        </Button>
        {approval && <Button onClick={() => void ipc.openLoginItems()}>Open Login Items</Button>}
      </div>
    </>
  );
}

function PrivacyStep({ onDone }: { readonly onDone: () => void }) {
  return (
    <>
      <p className="text-fg-soft">{STORED}</p>
      <div className="grid gap-4 md:grid-cols-2">
        <div className="rounded-lg border border-line-strong p-4">
          <h2 className="mb-2 font-medium text-fg">What is captured</h2>
          <ul className="list-disc space-y-1 pl-5 text-sm text-fg-soft">
            {CAPTURED.map((line) => (
              <li key={line}>{line}</li>
            ))}
          </ul>
        </div>
        <div className="rounded-lg border border-ok/50 p-4">
          <h2 className="mb-2 font-medium text-fg">What is never captured</h2>
          <ul className="list-disc space-y-1 pl-5 text-sm text-fg-soft">
            {NEVER_CAPTURED.map((line) => (
              <li key={line}>{line}</li>
            ))}
          </ul>
        </div>
      </div>
      <p className="text-sm text-fg-soft">{SCRUBBED}</p>
      <Notice tone="warn">{LIMITATION}</Notice>
      <div className="flex gap-2">
        <Button variant="primary" onClick={onDone}>
          I understand
        </Button>
        <Button variant="ghost" onClick={() => void ipc.openLink("privacy_policy")}>
          Read the full privacy page
        </Button>
      </div>
    </>
  );
}

const BUNDLE_ID = /^[A-Za-z0-9._-]{1,255}$/;

export function ExclusionsStep({
  onDone,
  saveLabel = "Save and continue",
}: {
  readonly onDone: () => void;
  readonly saveLabel?: string;
}) {
  const settings = useApp((state) => state.settings);
  const setSettings = useApp((state) => state.setSettings);
  const [selected, setSelected] = useState<readonly string[]>(settings?.excluded_bundle_ids ?? []);
  const [known, setKnown] = useState<readonly string[]>(() => [
    ...new Set([
      ...(settings?.default_excluded_bundle_ids ?? []),
      ...(settings?.excluded_bundle_ids ?? []),
    ]),
  ]);
  const [draft, setDraft] = useState("");
  const [message, setMessage] = useState<string | null>(null);
  const [confirming, setConfirming] = useState(false);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    ipc
      .apps()
      .then((list) => {
        setKnown((current) => [...new Set([...current, ...list.apps.map((app) => app.bundle_id)])]);
      })
      .catch(() => {
        // A first run has no history; the defaults are enough.
      });
  }, []);

  const toggle = (id: string, on: boolean) => {
    setSelected((current) => (on ? [...current, id] : current.filter((item) => item !== id)));
  };

  const add = (event: SubmitEvent) => {
    event.preventDefault();
    const id = draft.trim();
    if (!BUNDLE_ID.test(id)) {
      setMessage("Enter a bundle id such as com.example.App.");
      return;
    }
    setMessage(null);
    setKnown((current) => (current.includes(id) ? current : [...current, id]));
    setSelected((current) => (current.includes(id) ? current : [...current, id]));
    setDraft("");
  };

  const save = async (confirmWeaken: boolean) => {
    setBusy(true);
    setMessage(null);
    try {
      setSettings(await ipc.setExcludedApps(selected, confirmWeaken));
      setConfirming(false);
      onDone();
    } catch (error: unknown) {
      if (error instanceof CommandError && error.code === "needs_confirmation") {
        setConfirming(true);
      } else {
        setMessage(describe(error));
      }
    } finally {
      setBusy(false);
    }
  };

  const removed = (settings?.excluded_bundle_ids ?? []).filter((id) => !selected.includes(id));

  return (
    <>
      <p className="text-fg-soft">
        Nothing is captured while one of these apps is in front. Password managers and System
        Settings are on the list already. Add any app you never want recorded.
      </p>
      <ul className="max-h-72 space-y-1 overflow-y-auto rounded-lg border border-line-strong p-3">
        {known.map((id) => (
          <li key={id} className="flex items-center gap-3">
            <Checkbox.Root
              id={`exclude-${id}`}
              checked={selected.includes(id)}
              onCheckedChange={(state) => {
                toggle(id, state === true);
              }}
              className="flex size-4 items-center justify-center rounded border border-line-strong data-[state=checked]:border-accent data-[state=checked]:bg-accent"
            >
              <Checkbox.Indicator className="text-[10px] font-bold text-on-accent">✓</Checkbox.Indicator>
            </Checkbox.Root>
            <label htmlFor={`exclude-${id}`} className="font-mono text-sm text-fg">
              {id}
            </label>
          </li>
        ))}
      </ul>
      <form className="flex gap-2" onSubmit={add}>
        <label className="sr-only" htmlFor="exclude-add">
          Bundle id to exclude
        </label>
        <input
          id="exclude-add"
          value={draft}
          maxLength={255}
          spellCheck={false}
          autoComplete="off"
          placeholder="com.example.App"
          onChange={(event) => {
            setDraft(event.target.value);
          }}
          className="flex-1 rounded-md border border-line-strong bg-surface px-3 py-1.5 font-mono text-sm text-fg"
        />
        <Button type="submit">Add</Button>
      </form>
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div>
        <Button variant="primary" disabled={busy} onClick={() => void save(false)}>
          {saveLabel}
        </Button>
      </div>
      <AlertDialog.Root open={confirming} onOpenChange={setConfirming}>
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
          <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[28rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-5">
            <AlertDialog.Title className="text-lg font-semibold text-fg">
              Record these apps?
            </AlertDialog.Title>
            <AlertDialog.Description className="text-sm text-fg-soft">
              You removed {removed.length === 1 ? "an app" : `${removed.length} apps`} from the
              exclusion list. Their windows will be captured and searchable.
            </AlertDialog.Description>
            <ul className="font-mono text-xs text-fg-soft">
              {removed.map((id) => (
                <li key={id}>{id}</li>
              ))}
            </ul>
            <div className="flex justify-end gap-2">
              <AlertDialog.Cancel asChild>
                <Button>Keep them excluded</Button>
              </AlertDialog.Cancel>
              <AlertDialog.Action asChild>
                <Button variant="danger" onClick={() => void save(true)}>
                  Record them
                </Button>
              </AlertDialog.Action>
            </div>
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </>
  );
}

const WHY: Readonly<Record<PermissionKind, { why: string; how: string; link: "screen_recording_settings" | "accessibility_settings" }>> = {
  screen_recording: {
    why: "Aftersight needs Screen Recording to take its still images. macOS asks once; the system shows a recording indicator while it is allowed.",
    how: "Click Allow, then turn on aftersightd in System Settings > Privacy & Security > Screen & System Audio Recording. macOS may ask to restart the service.",
    link: "screen_recording_settings",
  },
  accessibility: {
    why: "Accessibility lets Aftersight read the text of the window in front, and know when a password field is focused so it can skip that moment. Without it, text comes from on-device recognition of the image, and password fields cannot be detected.",
    how: "Click Allow, then turn on aftersightd in System Settings > Privacy & Security > Accessibility.",
    link: "accessibility_settings",
  },
};

export function PermissionStep({
  kind,
  onDone,
}: {
  readonly kind: PermissionKind;
  readonly onDone: () => void;
}) {
  const [grants, setGrants] = useState<PermissionGrants | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [asked, setAsked] = useState(false);
  const granted = grants?.[kind] ?? false;
  const copy = WHY[kind];

  const check = useCallback(async () => {
    try {
      setGrants(await ipc.permissions());
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  }, []);

  useEffect(() => {
    const poll = () => {
      ipc
        .permissions()
        .then(setGrants)
        .catch((error: unknown) => {
          setMessage(describe(error));
        });
    };
    poll();
    const timer = window.setInterval(poll, 2_000);
    return () => {
      window.clearInterval(timer);
    };
  }, []);

  const request = async () => {
    setMessage(null);
    try {
      setGrants(await ipc.requestPermission(kind));
      setAsked(true);
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const restart = async () => {
    try {
      await ipc.startDaemon();
      await check();
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  return (
    <>
      <h2 className="font-medium text-fg">Why</h2>
      <p className="text-fg-soft">{copy.why}</p>
      <p className="text-sm text-muted">{copy.how}</p>
      {granted ? (
        <Notice tone="ok">Allowed. Verified with the background service.</Notice>
      ) : (
        <Notice tone="info">{asked ? "Waiting for permission…" : "Not allowed yet."}</Notice>
      )}
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div className="flex flex-wrap gap-2">
        {granted ? (
          <Button variant="primary" onClick={onDone}>
            Continue
          </Button>
        ) : (
          <>
            <Button variant="primary" onClick={() => void request()}>
              Allow
            </Button>
            <Button onClick={() => void ipc.openLink(copy.link)}>Open System Settings</Button>
            {asked && <Button onClick={() => void restart()}>Restart the service</Button>}
            {kind === "accessibility" && (
              <Button variant="ghost" onClick={onDone}>
                Continue without it
              </Button>
            )}
          </>
        )}
      </div>
    </>
  );
}

export function TestStep({ onDone }: { readonly onDone: () => void }) {
  const [result, setResult] = useState<TestCapture | null>(null);
  const [frame, setFrame] = useState<Frame | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const run = async () => {
    setBusy(true);
    setMessage(null);
    setFrame(null);
    try {
      const outcome = await ipc.testCapture();
      setResult(outcome);
      if (outcome.outcome === "stored" && outcome.frame_id !== null) {
        setFrame((await ipc.frame(outcome.frame_id)).frame);
      }
    } catch (error: unknown) {
      setMessage(describe(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <p className="text-fg-soft">
        This window hides for a moment while Aftersight captures whatever app is in front, using
        the same rules as normal recording. You will see exactly what was stored: the image and its
        text after secrets were removed.
      </p>
      {message !== null && <Notice tone="error">{message}</Notice>}
      {result !== null && result.outcome !== "stored" && (
        <Notice tone="warn">{testCaptureMessage(result.reason)}</Notice>
      )}
      {frame !== null && (
        <div className="space-y-3 rounded-lg border border-line-strong p-3">
          <p className="text-sm text-muted">
            {frame.app}
            {frame.window_title !== null && ` — ${frame.window_title}`}
          </p>
          <img
            src={frameImageUrl(frame.id)}
            alt={`The test capture of ${frame.app}`}
            className="max-h-64 w-full rounded border border-line-strong object-contain"
          />
          <h2 className="text-sm font-medium text-fg">
            Stored text ({frame.redaction_count} redacted)
          </h2>
          <pre className="max-h-48 overflow-auto whitespace-pre-wrap rounded bg-canvas p-3 text-xs text-fg-soft">
            {frame.text === "" ? "(no text)" : frame.text}
          </pre>
        </div>
      )}
      <div className="flex gap-2">
        <Button variant={frame === null ? "primary" : "secondary"} disabled={busy} onClick={() => void run()}>
          {busy ? "Capturing…" : frame === null ? "Capture once" : "Capture again"}
        </Button>
        {frame !== null && (
          <Button variant="primary" onClick={onDone}>
            This looks right
          </Button>
        )}
      </div>
    </>
  );
}

function EnableStep() {
  const finish = useApp((state) => state.finishOnboarding);
  const settings = useApp((state) => state.settings);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  const enable = async () => {
    setBusy(true);
    setMessage(null);
    try {
      finish(await ipc.enableCapture());
    } catch (error: unknown) {
      setMessage(describe(error));
      setBusy(false);
    }
  };

  return (
    <>
      <p className="text-fg-soft">
        Aftersight will now record in the background. The menu bar icon shows whether it is
        recording, paused, or has a problem.
      </p>
      <ul className="list-disc space-y-1 pl-5 text-sm text-fg-soft">
        <li>
          Pause from the menu bar
          {settings !== null && settings.pause_shortcut !== "" && (
            <>
              , or press{" "}
              <kbd className="rounded bg-raised px-1">{shortcutLabel(settings.pause_shortcut)}</kbd>
            </>
          )}
          .
        </li>
        <li>Forget the last 15 minutes from the menu bar at any time.</li>
        <li>Change excluded apps and the shortcut in Settings.</li>
      </ul>
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div>
        <Button variant="primary" disabled={busy} onClick={() => void enable()}>
          {busy ? "Starting…" : "Start recording"}
        </Button>
      </div>
    </>
  );
}
