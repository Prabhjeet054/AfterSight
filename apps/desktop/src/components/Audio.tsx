// Audio (Prompt 12): the "Turn on audio" flow, the meeting consent notice,
// and the audio section of Settings.
//
// Order matters and the daemon enforces it: nothing prompts, downloads, or
// records before "I understand" (`audio_consent`). Then the Microphone
// prompt, then system audio, then the models, then `audio_enable`.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from "react";

import {
  ALWAYS_WARNING,
  AUDIO_RECORDED,
  AUDIO_TEXT_VERSION,
  BIOMETRIC_NOTICE,
  groupJurisdictions,
  MODES,
  NOT_LEGAL_ADVICE,
  OTHER_VOICES,
  RULE_TEXT,
  WHY_MICROPHONE,
  WHY_SYSTEM_AUDIO,
} from "../lib/audio";
import { shortcutFromKey, shortcutLabel } from "../lib/format";
import {
  CommandError,
  ipc,
  type AudioMode,
  type AudioPreview,
  type AudioStatus,
  type ConsentAck,
  type JurisdictionList,
  type MeetingNoticeLevel,
} from "../lib/ipc";
import { describe, useApp } from "../store";
import { CheckIcon } from "./icons";
import { Button, Notice } from "./ui";

const MODE_ORDER: readonly AudioMode[] = ["meetings_only", "always", "mic_only"];
const MODEL_POLL_MS = 1_000;
/** How often the banner checks for a meeting. */
export const MEETING_POLL_MS = 2_000;

function useJurisdictions(): JurisdictionList | null {
  const [list, setList] = useState<JurisdictionList | null>(null);
  useEffect(() => {
    let live = true;
    ipc
      .audioJurisdictions()
      .then((answer) => {
        if (live) {
          setList(answer);
        }
      })
      .catch(() => {
        // The picker says the list is loading; the daemon may be starting.
      });
    return () => {
      live = false;
    };
  }, []);
  return list;
}

/** Polls the daemon's audio state every `every` ms (0: once). */
export function useAudioStatus(every: number): [AudioStatus | null, (next: AudioStatus) => void] {
  const [status, setStatus] = useState<AudioStatus | null>(null);
  useEffect(() => {
    let live = true;
    const poll = () => {
      ipc
        .audioStatus()
        .then((answer) => {
          if (live) {
            setStatus(answer);
          }
        })
        .catch(() => {
          // Shown as unknown; the tray shows the daemon is unreachable.
        });
    };
    poll();
    const timer = every > 0 ? window.setInterval(poll, every) : undefined;
    return () => {
      live = false;
      window.clearInterval(timer);
    };
  }, [every]);
  return [status, setStatus];
}

function JurisdictionPicker({
  list,
  value,
  onChange,
}: {
  readonly list: JurisdictionList | null;
  readonly value: string;
  readonly onChange: (code: string) => void;
}) {
  return (
    <div className="flex flex-col gap-1">
      <label htmlFor="audio-jurisdiction" className="text-sm font-medium text-fg">
        Where are you?
      </label>
      <select
        id="audio-jurisdiction"
        value={value}
        disabled={list === null}
        onChange={(event) => {
          onChange(event.target.value);
        }}
        className="rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg"
      >
        <option value="">{list === null ? "Loading…" : "Choose a state or country"}</option>
        {list !== null &&
          groupJurisdictions(list.jurisdictions).map((group) => (
            <optgroup key={group.label} label={group.label}>
              {group.entries.map((entry) => (
                <option key={entry.code} value={entry.code}>
                  {entry.name} ({entry.code})
                </option>
              ))}
            </optgroup>
          ))}
      </select>
    </div>
  );
}

type Stage =
  | "explain"
  | "why_microphone"
  | "microphone"
  | "why_system"
  | "system_audio"
  | "models"
  | "test"
  | "enable"
  | "done";

const STAGE_TEXT: Readonly<Record<"microphone" | "system_audio" | "models" | "test" | "enable", string>> = {
  microphone: "Asking for the microphone",
  system_audio: "Asking to record the sound your Mac plays",
  models: "Installing the voice detector and the speech-to-text model",
  test: "A 10-second check, then the scrubbed transcript",
  enable: "Turning audio on",
};

/**
 * The "Turn on audio" flow. `onDone` gets the enabled status; `onSkip`, when
 * given, offers "Not now" (onboarding: audio stays off).
 */
export function AudioSetup({
  onDone,
  onSkip,
}: {
  readonly onDone: (status: AudioStatus) => void;
  readonly onSkip?: () => void;
}) {
  const list = useJurisdictions();
  const [jurisdiction, setJurisdiction] = useState("");
  const [mode, setMode] = useState<AudioMode>("meetings_only");
  const [alwaysOk, setAlwaysOk] = useState(false);
  const [stage, setStage] = useState<Stage>("explain");
  const [message, setMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [preview, setPreview] = useState<AudioPreview | null>(null);
  const rule = list?.jurisdictions.find((entry) => entry.code === jurisdiction)?.rule ?? null;
  const ready = jurisdiction !== "" && (mode !== "always" || alwaysOk);

  const waitForModels = async (): Promise<boolean> => {
    for (;;) {
      const status = await ipc.audioStatus();
      if (status.models === "ready") {
        return true;
      }
      if (status.models === "failed" || status.models === "missing") {
        return false;
      }
      await new Promise((resolve) => setTimeout(resolve, MODEL_POLL_MS));
    }
  };

  // Consent is posted on "I understand", before any OS prompt. Later stages
  // stop so the user can read why, then the scrubbed check, before enable.
  const run = async (start: Stage) => {
    let from = start;
    setBusy(true);
    setMessage(null);
    try {
      if (from === "explain") {
        await ipc.audioConsent({
          jurisdiction,
          mode,
          understood: true,
          textVersion: AUDIO_TEXT_VERSION,
          confirmAlways: mode === "always" && alwaysOk,
        });
        setStage("why_microphone");
        return;
      }
      if (from === "why_microphone" || from === "microphone") {
        setStage("microphone");
        const grants = await ipc.audioRequestPermission("microphone");
        if (grants.microphone !== "authorized") {
          setMessage(
            "The microphone is not allowed. Turn on aftersightd in System Settings > Privacy & Security > Microphone, then try again.",
          );
          return;
        }
        if (mode === "mic_only") {
          setStage("models");
          from = "models";
        } else {
          setStage("why_system");
          return;
        }
      }
      if (from === "why_system" || from === "system_audio") {
        setStage("system_audio");
        const grants = await ipc.audioRequestPermission("system_audio");
        if (grants.system_audio === "unsupported") {
          setMessage("This Mac cannot record system sound (macOS 14.2 or later is needed). Only your microphone will be recorded.");
        } else if (grants.system_audio !== "requested") {
          setMessage(
            "System audio was not allowed. Approve the macOS prompt for Aftersight, then try again.",
          );
          return;
        }
        setStage("models");
        from = "models";
      }
      if (from === "models") {
        setStage("models");
        const status = await ipc.audioStatus();
        if (status.models !== "ready") {
          await ipc.audioInstallModels();
          if (!(await waitForModels())) {
            setMessage(
              "The speech models could not be installed. The signed model list must verify, and the download must finish.",
            );
            return;
          }
        }
        setStage("test");
        return;
      }
      if (from === "test") {
        setStage("test");
        setPreview(await ipc.audioPreview());
        return;
      }
      if (from === "enable") {
        setStage("enable");
        const status = await ipc.audioEnable();
        setStage("done");
        onDone(status);
      }
    } catch (error: unknown) {
      if (error instanceof CommandError && error.code === "needs_confirmation" && start !== "explain") {
        setStage("explain");
      }
      setMessage(describe(error));
    } finally {
      setBusy(false);
    }
  };

  if (stage === "why_microphone" || stage === "why_system") {
    const microphone = stage === "why_microphone";
    return (
      <div className="flex flex-col gap-3">
        <h2 className="text-[20px] font-bold text-fg">{microphone ? "Why the microphone" : "Why system audio"}</h2>
        <p className="text-sm text-fg-soft">{microphone ? WHY_MICROPHONE : WHY_SYSTEM_AUDIO}</p>
        {message !== null && <Notice tone="warn">{message}</Notice>}
        <div className="flex gap-2">
          <Button variant="primary" disabled={busy} onClick={() => void run(stage)}>
            Continue
          </Button>
          {onSkip !== undefined && (
            <Button variant="ghost" onClick={onSkip}>
              Keep audio off
            </Button>
          )}
        </div>
      </div>
    );
  }

  if (stage !== "explain") {
    const steps: readonly ("microphone" | "system_audio" | "models" | "test" | "enable")[] =
      mode === "mic_only"
        ? ["microphone", "models", "test", "enable"]
        : ["microphone", "system_audio", "models", "test", "enable"];
    const position = stage === "done" ? steps.length : steps.indexOf(stage);
    return (
      <div className="flex flex-col gap-3">
        <ol className="space-y-1 text-sm" aria-label="Turning on audio">
          {steps.map((name, index) => (
            <li
              key={name}
              className={`flex items-center gap-2 ${index < position ? "text-ok" : index === position ? "font-semibold text-fg" : "text-faint"}`}
            >
              <span aria-hidden="true" className="flex w-4 justify-center">
                {index < position ? (
                  <CheckIcon size={14} />
                ) : (
                  <span className={`inline-block size-1.5 rounded-full ${index === position ? "bg-accent" : "bg-line-strong"}`} />
                )}
              </span>
              {index < position && <span className="sr-only">Done: </span>}
              {STAGE_TEXT[name]}
            </li>
          ))}
        </ol>
        {stage === "models" && busy && (
          <p role="progressbar" aria-valuetext="Installing the speech models">
            Installing the speech models…
          </p>
        )}
        {stage === "test" && preview === null && (
          <div className="flex flex-col gap-2">
            <p className="text-sm text-fg-soft">
              Record a 10-second check. The scrubbed transcript is shown before audio is turned on.
            </p>
            <div>
              <Button variant="primary" disabled={busy} onClick={() => void run("test")}>
                {busy ? "Listening for 10 seconds…" : "Record a 10-second test"}
              </Button>
            </div>
          </div>
        )}
        {preview !== null && stage !== "done" && (
          <div className="flex flex-col gap-2">
            <h2 className="text-[17px] font-bold text-fg">Scrubbed transcript</h2>
            <p className="text-sm text-fg-soft">
              {preview.seconds} seconds. This is the text after secrets are removed.
            </p>
            <p className="rounded-md bg-canvas px-3 py-2 text-sm text-fg">{preview.text}</p>
            <div>
              <Button variant="primary" disabled={busy} onClick={() => void run("enable")}>
                Turn audio on
              </Button>
            </div>
          </div>
        )}
        {message !== null && <Notice tone="warn">{message}</Notice>}
        {message !== null && stage !== "done" && (
          <div className="flex gap-2">
            <Button variant="primary" disabled={busy} onClick={() => void run(stage)}>
              Try again
            </Button>
            {stage === "microphone" && (
              <Button onClick={() => void ipc.openLink("microphone_settings")}>Open System Settings</Button>
            )}
            {onSkip !== undefined && (
              <Button variant="ghost" onClick={onSkip}>
                Keep audio off
              </Button>
            )}
          </div>
        )}
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-4">
      <p className="text-fg-soft">
        Aftersight can also keep what is said, so you can search your meetings. Audio is off until
        you finish this step, and nothing is asked of macOS before you choose &quot;I understand&quot;.
      </p>
      <div className="rounded-lg border border-line-strong p-4">
        <h2 className="mb-2 text-[15px] font-bold text-fg">What is recorded</h2>
        <ul className="list-disc space-y-1 pl-5 text-sm text-fg-soft">
          {AUDIO_RECORDED.map((line) => (
            <li key={line}>{line}</li>
          ))}
        </ul>
      </div>
      <Notice tone="warn">{OTHER_VOICES}</Notice>
      <JurisdictionPicker list={list} value={jurisdiction} onChange={setJurisdiction} />
      {rule !== null && (
        <p className="text-sm text-fg-soft" data-testid="audio-rule">
          {RULE_TEXT[rule]}
        </p>
      )}
      <p className="text-xs text-muted">
        {NOT_LEGAL_ADVICE}{" "}
        <button type="button" className="underline" onClick={() => void ipc.openLink("audio_law")}>
          Read the table Aftersight uses
        </button>
        .
      </p>
      <fieldset className="flex flex-col gap-2">
        <legend className="mb-1 text-sm font-medium text-fg">When to record</legend>
        {MODE_ORDER.map((entry) => (
          <label key={entry} className="flex gap-2 text-sm">
            <input
              type="radio"
              name="audio-mode"
              value={entry}
              checked={mode === entry}
              onChange={() => {
                setMode(entry);
                setAlwaysOk(false);
              }}
            />
            <span>
              <span className="font-medium text-fg">{MODES[entry].title}</span>
              <span className="block text-fg-soft">{MODES[entry].text}</span>
            </span>
          </label>
        ))}
      </fieldset>
      {mode === "always" && (
        <label className="flex gap-2 text-sm">
          <input
            type="checkbox"
            checked={alwaysOk}
            onChange={(event) => {
              setAlwaysOk(event.target.checked);
            }}
          />
          <span className="text-fg-soft">{ALWAYS_WARNING} I still want Always mode.</span>
        </label>
      )}
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div className="flex gap-2">
        <Button variant="primary" disabled={!ready || busy} onClick={() => void run("explain")}>
          I understand
        </Button>
        {onSkip !== undefined && (
          <Button variant="ghost" onClick={onSkip}>
            Not now, keep audio off
          </Button>
        )}
      </div>
    </div>
  );
}

/** Why cloud transcription cannot be turned on now (P2-14). */
function cloudUnavailable(code: string | null, provider: string): string {
  switch (code) {
    case "consent_required":
      return `Transcribing in the cloud with ${provider} becomes available once the others agreed (Recording OK).`;
    case "cloud_offline":
      return "Offline mode is on, so cloud transcription is off.";
    case "cloud_budget":
      return "The monthly cloud budget is zero, so cloud transcription is off.";
    case "cloud_no_price":
      return "No price is known for the chosen speech-to-text model, so cloud transcription is off.";
    default:
      return `To transcribe in the cloud, add ${provider}'s key and model in Settings.`;
  }
}

/**
 * The meeting consent notice. Shown, without blocking anything, while a
 * meeting is in progress and audio is on. All-party: the full banner; until
 * "Recording OK" only the user's microphone is kept. One-party: a reminder.
 *
 * With a speech-to-text provider set up, it also offers to transcribe this
 * meeting (only this one) in the cloud (P2-14). The first time for each
 * provider a warning says that spoken secrets will reach it; while the
 * meeting is sent, the consent message to copy names the provider.
 */
export function MeetingBanner() {
  const [status, setStatus] = useAudioStatus(MEETING_POLL_MS);
  const list = useJurisdictions();
  const [dismissed, setDismissed] = useState<number | null>(null);
  const [copied, setCopied] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [cloudWarning, setCloudWarning] = useState(false);
  const meeting = status?.enabled === true ? status.meeting : null;
  const cloud = meeting !== null && status?.cloud_stt?.meeting === meeting.id ? status.cloud_stt : null;
  const cloudProvider = cloud?.provider ?? null;
  // While this meeting goes to the cloud, the message says where.
  const consentMessage =
    cloud?.enabled === true && cloud.consent_message !== null ? cloud.consent_message : (list?.consent_message ?? null);
  const shown = useRef<number | null>(null);

  useEffect(() => {
    if (meeting !== null && shown.current !== meeting.id) {
      shown.current = meeting.id;
      setCopied(false);
      setMessage(null);
    }
  }, [meeting]);

  const copy = useCallback(async () => {
    if (consentMessage === null) {
      return;
    }
    try {
      await navigator.clipboard.writeText(consentMessage);
      setCopied(true);
    } catch {
      setMessage("The message could not be copied. Select it and copy it yourself.");
    }
  }, [consentMessage]);

  if (status === null || meeting === null || dismissed === meeting.id) {
    return null;
  }
  const decide = async (decision: "recording_ok" | "dont_record") => {
    setMessage(null);
    try {
      await ipc.meetingDecision(decision);
      if (decision === "dont_record") {
        // Stopped and deleted; the daemon keeps nothing more of it.
        setDismissed(meeting.id);
        setStatus({ ...status, meeting: null });
      } else {
        setStatus({ ...status, meeting: { ...meeting, consented: true } });
      }
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const setCloud = async (enabled: boolean, warningAcknowledged: boolean) => {
    setMessage(null);
    try {
      const next = await ipc.meetingCloudStt(meeting.id, enabled, warningAcknowledged);
      setStatus({ ...status, cloud_stt: next });
      setCopied(false);
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const full = meeting.notice_required && !meeting.consented;
  return (
    <section
      aria-label="Meeting recording notice"
      data-testid={full ? "meeting-banner" : "meeting-reminder"}
      className={`flex flex-col gap-2 border-b px-5 ${full ? "border-warn/60 bg-warn/10 py-3" : "border-line py-2"}`}
    >
      {full ? (
        <>
          <p className="text-sm font-medium text-fg">
            A meeting started. Only your microphone is being recorded.
          </p>
          <p className="text-sm text-fg-soft">
            Where you are, everyone must agree before the others are recorded. Ask them, for example
            by pasting this message into the chat:
          </p>
          {consentMessage !== null && <p className="rounded bg-canvas px-3 py-2 text-sm text-fg select-all">{consentMessage}</p>}
        </>
      ) : (
        <p className="text-sm text-fg-soft">
          {meeting.consented
            ? "This meeting is being recorded. You chose Recording OK."
            : "This meeting is being recorded. Consider telling the others."}
        </p>
      )}
      {cloud !== null && cloudProvider !== null && (
        <p data-testid="cloud-stt-state" className={`text-sm ${cloud.enabled ? "text-fg" : "text-fg-soft"}`}>
          {cloud.enabled
            ? `This meeting's speech is being sent to ${cloudProvider.name} to transcribe. Copy the consent message so the others know.`
            : cloud.available
              ? `Transcribed on this device. You can have only this meeting transcribed by ${cloudProvider.name} instead.`
              : cloudUnavailable(cloud.unavailable, cloudProvider.name)}
        </p>
      )}
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div className="flex flex-wrap gap-2">
        <Button onClick={() => void copy()} disabled={consentMessage === null}>
          {copied ? "Copied" : "Copy consent message"}
        </Button>
        {cloud !== null && cloudProvider !== null && !cloud.enabled && (
          <Button
            disabled={!cloud.available}
            onClick={() => {
              if (cloud.warning_acknowledged) {
                void setCloud(true, false);
              } else {
                setCloudWarning(true);
              }
            }}
          >
            Transcribe this meeting in the cloud with {cloudProvider.name}
          </Button>
        )}
        {cloud?.enabled === true && (
          <Button onClick={() => void setCloud(false, false)}>Stop cloud transcription</Button>
        )}
        {full && (
          <Button variant="primary" onClick={() => void decide("recording_ok")}>
            Recording OK
          </Button>
        )}
        <Button variant="danger" onClick={() => void decide("dont_record")}>
          Don&apos;t record this meeting
        </Button>
        {!full && (
          <Button
            variant="ghost"
            onClick={() => {
              setDismissed(meeting.id);
            }}
          >
            Dismiss
          </Button>
        )}
      </div>
      {cloud !== null && cloudProvider !== null && (
        <Confirm
          open={cloudWarning}
          title={`Send this meeting's audio to ${cloudProvider.name}?`}
          text={`${cloud.warning ?? ""} Tell the others first, for example: "${cloud.consent_message ?? ""}"`}
          cancel="Keep it on this device"
          action={`Send to ${cloudProvider.name}`}
          onCancel={() => {
            setCloudWarning(false);
          }}
          onConfirm={() => {
            setCloudWarning(false);
            void setCloud(true, true);
          }}
        />
      )}
    </section>
  );
}

function MuteShortcut({ value, onSave }: { readonly value: string; readonly onSave: (next: string) => void }) {
  const [recording, setRecording] = useState(false);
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
      onSave(shortcut);
    }
  };
  return (
    <div className="flex items-center gap-2">
      <span id="mute-shortcut-label" className="text-sm text-fg-soft">
        Mute shortcut
      </span>
      <Button
        onKeyDown={onKey}
        onClick={() => {
          setRecording(true);
        }}
        onBlur={() => {
          setRecording(false);
        }}
        aria-live="polite"
        aria-describedby="mute-shortcut-label"
        className="min-w-32 font-mono"
      >
        {recording ? "Press keys…" : shortcutLabel(value)}
      </Button>
      <Button
        variant="ghost"
        onClick={() => {
          onSave("Alt+Super+M");
        }}
      >
        Reset to ⌥⌘M
      </Button>
    </div>
  );
}

const BUNDLE_ID = /^[A-Za-z0-9._-]{1,255}$/;

function AudioExclusions() {
  const settings = useApp((state) => state.settings);
  const setSettings = useApp((state) => state.setSettings);
  const [draft, setDraft] = useState("");
  const [message, setMessage] = useState<string | null>(null);
  const [removing, setRemoving] = useState<string | null>(null);
  const ids = settings?.excluded_bundle_ids_audio ?? [];

  const save = async (next: readonly string[], confirmWeaken: boolean) => {
    setMessage(null);
    try {
      setSettings(await ipc.setAudioExclusions(next, confirmWeaken));
      setRemoving(null);
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  return (
    <div className="flex flex-col gap-2">
      <h3 className="text-[15px] font-bold text-fg">Apps whose sound is never recorded</h3>
      <ul className="space-y-1">
        {ids.length === 0 && <li className="text-sm text-muted">None.</li>}
        {ids.map((id) => (
          <li key={id} className="flex items-center justify-between gap-2">
            <span className="font-mono text-sm text-fg">{id}</span>
            <Button
              variant="ghost"
              onClick={() => {
                setRemoving(id);
              }}
            >
              Remove
            </Button>
          </li>
        ))}
      </ul>
      <form
        className="flex gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          const id = draft.trim();
          if (!BUNDLE_ID.test(id)) {
            setMessage("Enter a bundle id such as com.spotify.client.");
            return;
          }
          setDraft("");
          if (!ids.includes(id)) {
            void save([...ids, id], false);
          }
        }}
      >
        <label className="sr-only" htmlFor="audio-exclude-add">
          Bundle id whose sound is never recorded
        </label>
        <input
          id="audio-exclude-add"
          value={draft}
          maxLength={255}
          spellCheck={false}
          autoComplete="off"
          placeholder="com.spotify.client"
          onChange={(event) => {
            setDraft(event.target.value);
          }}
          className="flex-1 rounded-md border border-line-strong bg-surface px-3 py-1.5 font-mono text-sm text-fg"
        />
        <Button type="submit">Add</Button>
      </form>
      {message !== null && <Notice tone="error">{message}</Notice>}
      <Confirm
        open={removing !== null}
        title="Record this app's sound?"
        text={`Sound from ${removing ?? ""} will be recorded and transcribed again.`}
        cancel="Keep it excluded"
        action="Record it"
        onCancel={() => {
          setRemoving(null);
        }}
        onConfirm={() => void save(ids.filter((id) => id !== removing), true)}
      />
    </div>
  );
}

function Confirm({
  open,
  title,
  text,
  cancel,
  action,
  onCancel,
  onConfirm,
}: {
  readonly open: boolean;
  readonly title: string;
  readonly text: string;
  readonly cancel: string;
  readonly action: string;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}) {
  return (
    <AlertDialog.Root
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          onCancel();
        }
      }}
    >
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <AlertDialog.Content className="fixed left-1/2 top-1/2 z-50 w-[30rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
          <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">{title}</AlertDialog.Title>
          <AlertDialog.Description className="text-sm text-fg-soft">{text}</AlertDialog.Description>
          <div className="flex justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button>{cancel}</Button>
            </AlertDialog.Cancel>
            <AlertDialog.Action asChild>
              <Button variant="danger" onClick={onConfirm}>
                {action}
              </Button>
            </AlertDialog.Action>
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}

/** Retention, devices, system audio, speaker memory, and consent history. */
function AudioExtras() {
  const settings = useApp((state) => state.settings);
  const setSettings = useApp((state) => state.setSettings);
  const [acks, setAcks] = useState<readonly ConsentAck[] | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [pending, setPending] = useState<"speakers" | "system" | "days" | null>(null);
  const [days, setDays] = useState(settings?.keep_audio_days ?? 7);

  useEffect(() => {
    let live = true;
    ipc
      .listConsentAcks()
      .then((list) => {
        if (live) {
          setAcks(list.acks);
        }
      })
      .catch((error: unknown) => {
        if (live) {
          setMessage(describe(error));
        }
      });
    return () => {
      live = false;
    };
  }, []);

  if (settings === null) {
    return null;
  }

  const save = async (update: Parameters<typeof ipc.updateAudioSettings>[0]) => {
    setMessage(null);
    try {
      setSettings(await ipc.updateAudioSettings(update));
      setPending(null);
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  return (
    <div className="flex flex-col gap-3">
      <label className="flex flex-col gap-1 text-sm">
        <span className="font-medium text-fg">Microphone</span>
        <select
          aria-label="Microphone"
          value={settings.devices}
          onChange={(event) => {
            if (event.target.value === "default") {
              void save({ devices: "default" });
            }
          }}
          className="rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg"
        >
          <option value="default">System default</option>
          {settings.devices === "selected" && <option value="selected">Selected devices</option>}
        </select>
      </label>
      <label className="flex gap-2 text-sm">
        <input
          type="checkbox"
          checked={settings.system_audio}
          onChange={(event) => {
            if (event.target.checked) {
              setPending("system");
            } else {
              void save({ system_audio: false });
            }
          }}
        />
        <span className="text-fg-soft">Record system audio (what the Mac plays). Microphone-only mode never does.</span>
      </label>
      <form
        className="flex items-end gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          if (days > settings.keep_audio_days) {
            setPending("days");
          } else {
            void save({ keep_audio_days: days });
          }
        }}
      >
        <label className="flex flex-col gap-1 text-sm">
          <span className="font-medium text-fg">Keep audio for</span>
          <input
            type="number"
            min={1}
            max={Math.min(365, settings.keep_days)}
            value={days}
            aria-describedby="keep-audio-hint"
            onChange={(event) => {
              setDays(Number(event.target.value));
            }}
            className="w-24 rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg"
          />
        </label>
        <Button type="submit">Save</Button>
      </form>
      <p id="keep-audio-hint" className="text-xs text-muted">
        1 to {Math.min(365, settings.keep_days)} days. Screen history is kept {settings.keep_days} days.
      </p>
      <label className="flex gap-2 text-sm">
        <input
          type="checkbox"
          checked={settings.remember_speakers}
          onChange={(event) => {
            if (event.target.checked) {
              setPending("speakers");
            } else {
              void save({ remember_speakers: false });
            }
          }}
        />
        <span className="text-fg-soft">Remember speakers across meetings. This keeps a voiceprint on this Mac.</span>
      </label>
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div>
        <h3 className="mb-1 text-[15px] font-bold text-fg">Consent history</h3>
        {acks === null ? (
          <p className="text-sm text-muted">Loading acknowledgements…</p>
        ) : acks.length === 0 ? (
          <p className="text-sm text-muted">No acknowledgements yet.</p>
        ) : (
          <ul className="space-y-1 text-sm text-fg-soft">
            {acks.map((ack) => (
              <li key={ack.id}>
                {ack.kind === "meeting_notice" ? "Meeting notice" : "Audio on"} · {ack.jurisdiction} · version{" "}
                {ack.text_version} · {new Date(ack.acked_at).toLocaleString()}
              </li>
            ))}
          </ul>
        )}
      </div>
      <Confirm
        open={pending === "system"}
        title="Record what the Mac plays?"
        text="System audio includes other people's voices during meetings."
        cancel="Leave it off"
        action="Record system audio"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => void save({ system_audio: true, confirm_weaken: true })}
      />
      <Confirm
        open={pending === "days"}
        title="Keep audio longer?"
        text={`Audio files will be kept ${days} days.`}
        cancel="Keep the current number"
        action="Keep longer"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => void save({ keep_audio_days: days, confirm_weaken: true })}
      />
      <Confirm
        open={pending === "speakers"}
        title="Remember speakers?"
        text={BIOMETRIC_NOTICE}
        cancel="Don't remember"
        action="I understand, remember speakers"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => void save({ remember_speakers: true, acknowledge_biometric: true, confirm_weaken: true })}
      />
    </div>
  );
}

/** Confirms the tray's "Don't record this meeting" before anything is deleted. */
export function DontRecordDialog({ open, onClose }: { readonly open: boolean; readonly onClose: () => void }) {
  const [message, setMessage] = useState<string | null>(null);
  return (
    <AlertDialog.Root
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          onClose();
        }
      }}
    >
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <AlertDialog.Content className="fixed left-1/2 top-1/2 z-50 w-[30rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
          <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">Don't record this meeting?</AlertDialog.Title>
          <AlertDialog.Description className="text-sm text-fg-soft">
            Aftersight stops this meeting and deletes what it has already kept of it.
          </AlertDialog.Description>
          {message !== null && <Notice tone="error">{message}</Notice>}
          <div className="flex justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button>Keep recording</Button>
            </AlertDialog.Cancel>
            <AlertDialog.Action asChild>
              <Button
                variant="danger"
                onClick={() => {
                  void ipc.meetingDecision("dont_record").then(onClose, (error: unknown) => {
                    setMessage(describe(error));
                  });
                }}
              >
                Don't record
              </Button>
            </AlertDialog.Action>
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}

/** The audio section of Settings. */
export function AudioSettings() {
  const settings = useApp((state) => state.settings);
  const setSettings = useApp((state) => state.setSettings);
  const [status, setStatus] = useAudioStatus(0);
  const list = useJurisdictions();
  const [setup, setSetup] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [pending, setPending] = useState<
    { readonly kind: "always" } | { readonly kind: "jurisdiction"; readonly code: string } | { readonly kind: "off" } | null
  >(null);

  const act = async (action: () => Promise<AudioStatus>) => {
    setMessage(null);
    try {
      setStatus(await action());
      setPending(null);
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const mute = async (muted: boolean) => {
    setMessage(null);
    try {
      await ipc.audioMute(muted);
      setStatus(await ipc.audioStatus());
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  const saveShortcut = async (shortcut: string) => {
    setMessage(null);
    try {
      setSettings(await ipc.setMuteShortcut(shortcut));
    } catch (error: unknown) {
      setMessage(describe(error));
    }
  };

  if (status === null) {
    return <p className="text-sm text-muted">Reading the audio settings…</p>;
  }
  if (!status.enabled) {
    return setup ? (
      <AudioSetup
        onDone={(next) => {
          setStatus(next);
          setSetup(false);
        }}
      />
    ) : (
      <div className="flex flex-col gap-2">
        <p className="text-sm text-muted">Audio is off. Nothing is heard or kept.</p>
        <div>
          <Button
            onClick={() => {
              setSetup(true);
            }}
          >
            Turn on audio…
          </Button>
        </div>
      </div>
    );
  }

  const place = list?.jurisdictions.find((entry) => entry.code === status.jurisdiction);
  return (
    <div className="flex flex-col gap-4">
      <Notice tone={status.muted ? "info" : "ok"}>
        {status.muted
          ? "Audio is on but muted: nothing is being kept."
          : "Audio is on. The menu bar icon shows a waveform while audio can be kept."}
      </Notice>
      <div className="flex items-center gap-2">
        <Button onClick={() => void mute(!status.muted)}>{status.muted ? "Unmute" : "Mute"}</Button>
        {settings !== null && <MuteShortcut value={settings.mute_audio_shortcut} onSave={(next) => void saveShortcut(next)} />}
      </div>
      <fieldset className="flex flex-col gap-2">
        <legend className="mb-1 text-sm font-medium text-fg">When to record</legend>
        {MODE_ORDER.map((entry) => (
          <label key={entry} className="flex gap-2 text-sm">
            <input
              type="radio"
              name="audio-settings-mode"
              value={entry}
              checked={status.mode === entry}
              onChange={() => {
                if (entry === "always") {
                  setPending({ kind: "always" });
                } else {
                  void act(() => ipc.audioSetMode(entry, false));
                }
              }}
            />
            <span>
              <span className="font-medium text-fg">{MODES[entry].title}</span>
              <span className="block text-fg-soft">{MODES[entry].text}</span>
            </span>
          </label>
        ))}
      </fieldset>
      <div className="flex flex-col gap-2">
        <JurisdictionPicker
          list={list}
          value={status.jurisdiction}
          onChange={(code) => {
            if (code !== "") {
              setPending({ kind: "jurisdiction", code });
            }
          }}
        />
        <p className="text-sm text-fg-soft">{RULE_TEXT[status.rule]}</p>
        <label className="flex gap-2 text-sm">
          <input
            type="checkbox"
            checked={status.meeting_notice === "always_ask"}
            disabled={status.rule === "all_party"}
            onChange={(event) => {
              const level: MeetingNoticeLevel = event.target.checked ? "always_ask" : "by_jurisdiction";
              void act(() => ipc.audioSetMeetingNotice(level));
            }}
          />
          <span className="text-fg-soft">
            Ask before recording others in every meeting, even where one-party consent applies
            {status.rule === "all_party" && " (already the case where you are)"}.
          </span>
        </label>
      </div>
      <AudioExtras />
      <AudioExclusions />
      {message !== null && <Notice tone="error">{message}</Notice>}
      <div>
        <Button
          variant="danger"
          onClick={() => {
            setPending({ kind: "off" });
          }}
        >
          Turn audio off
        </Button>
      </div>
      <Confirm
        open={pending?.kind === "always"}
        title="Record all the time?"
        text={ALWAYS_WARNING}
        cancel="Keep the current mode"
        action="Use Always mode"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => void act(() => ipc.audioSetMode("always", true))}
      />
      <Confirm
        open={pending?.kind === "jurisdiction"}
        title="Change where you are?"
        text={`${NOT_LEGAL_ADVICE} Aftersight will apply the rule for ${
          pending?.kind === "jurisdiction"
            ? (list?.jurisdictions.find((entry) => entry.code === pending.code)?.name ?? pending.code)
            : ""
        } from now on${place === undefined ? "" : `, instead of ${place.name}`}.`}
        cancel="Cancel"
        action="I understand"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => {
          if (pending?.kind === "jurisdiction") {
            void act(() => ipc.audioSetJurisdiction(pending.code, true, AUDIO_TEXT_VERSION));
          }
        }}
      />
      <Confirm
        open={pending?.kind === "off"}
        title="Turn audio off?"
        text="Aftersight stops listening now. What it already kept stays until it expires or you delete it."
        cancel="Keep audio on"
        action="Turn off"
        onCancel={() => {
          setPending(null);
        }}
        onConfirm={() => void act(ipc.audioDisable)}
      />
    </div>
  );
}
