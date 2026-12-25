// What the recorder is doing: health and why, counters since the service
// started, frames today, skips by reason, and disk usage.

import { useEffect, useState } from "react";

import { formatTime } from "../lib/format";
import { ipc, type Health, type IndexProgress, type Storage } from "../lib/ipc";
import { IS_WINDOWS } from "../lib/platform";
import {
  BACKEND_TEXT,
  formatCount,
  PLATFORM_NOTICE_TEXT,
  REASON_TEXT,
  SKIP_REASONS,
  STATE_TEXT,
} from "../lib/status";
import { dayBounds } from "../lib/timeline";
import { useToday } from "../lib/useDebounced";
import { describe, useApp } from "../store";
import { StorageUsage } from "./PrivacyScreen";
import { Button, Notice, Section } from "./ui";

const HEALTH_EVERY_MS = 5_000;

export function StatusScreen() {
  const [health, setHealth] = useState<Health | null>(null);
  const [storage, setStorage] = useState<Storage | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [tick, setTick] = useState(0);
  const [bannerClosed, setBannerClosed] = useState(false);
  const ensureDay = useApp((state) => state.ensureDay);
  const dataVersion = useApp((state) => state.dataVersion);
  const todayStart = useToday();
  const today = dayBounds(todayStart);
  const day = useApp((state) => state.days[today.from]);

  useEffect(() => {
    ensureDay(today.from, today.to);
  }, [ensureDay, today.from, today.to, dataVersion]);

  useEffect(() => {
    const timer = setInterval(() => {
      setTick((count) => count + 1);
    }, HEALTH_EVERY_MS);
    return () => {
      clearInterval(timer);
    };
  }, []);

  useEffect(() => {
    let live = true;
    Promise.all([ipc.health(), tick % 6 === 0 ? ipc.storage() : Promise.resolve(null)])
      .then(([nextHealth, nextStorage]) => {
        if (live) {
          setHealth(nextHealth);
          if (nextStorage !== null) {
            setStorage(nextStorage);
          }
          setError(null);
        }
      })
      .catch((failure: unknown) => {
        if (live) {
          setError(describe(failure));
        }
      });
    return () => {
      live = false;
    };
  }, [tick, dataVersion]);

  const framesToday =
    day?.state === "ready"
      ? `${formatCount(day.index.frames.length)}${day.index.truncated ? "+" : ""}`
      : day?.state === "error"
        ? "Unavailable"
        : "…";

  return (
    <div className="mx-auto flex max-w-3xl flex-col gap-7 px-8 pb-10 pt-7">
      <div className="flex items-center gap-3">
        <h1 className="mr-auto text-[26px] leading-tight text-fg">Status</h1>
        <Button
          variant="ghost"
          onClick={() => {
            setTick((count) => count + (6 - (count % 6)));
          }}
        >
          Refresh
        </Button>
      </div>
      {error !== null && <Notice tone="error">{error}</Notice>}
      {health?.platform?.new_backend === true &&
        health.platform.notices.includes("x11_no_isolation") &&
        !bannerClosed && (
          <Notice tone="warn">
            <p>{PLATFORM_NOTICE_TEXT.x11_no_isolation}</p>
            <Button
              variant="ghost"
              onClick={() => {
                setBannerClosed(true);
              }}
            >
              Got it
            </Button>
          </Notice>
        )}
      {health !== null && (
        <>
          <Section id="health" title="Health">
            <div className="flex items-center gap-3">
              <span
                className={`rounded-full px-3 py-1 text-sm font-medium ${
                  health.state === "faulted"
                    ? "bg-danger text-on-danger"
                    : health.state === "degraded"
                      ? "bg-warn-tint text-warn-fg"
                      : "bg-raised text-fg"
                }`}
              >
                {STATE_TEXT[health.state]}
              </span>
              {health.pause.paused && (
                <span className="text-sm text-muted">
                  {health.pause.until === null ? "Paused until you resume" : `Paused until ${formatTime(health.pause.until)}`}
                </span>
              )}
            </div>
            {health.reasons.length > 0 && (
              <ul aria-label="Reasons" className="flex flex-col gap-2">
                {health.reasons.map((reason) => (
                  <li key={reason}>
                    <Notice tone={health.state === "faulted" ? "error" : "warn"}>{REASON_TEXT[reason]}</Notice>
                  </li>
                ))}
              </ul>
            )}
            {health.recovery !== null && <p className="text-sm text-fg-soft">{health.recovery}</p>}
            {health.reasons.includes("permission_revoked") && health.platform?.capture_backend === "portal" && (
              <ShareAgain />
            )}
            <dl className="grid grid-cols-[auto_1fr] gap-x-6 gap-y-1 text-sm">
              <dt className="text-muted">Last frame saved</dt>
              <dd className="text-fg">
                {health.last_frame_persisted_at === null ? "Never" : formatTime(health.last_frame_persisted_at)}
              </dd>
              <dt className="text-muted">{IS_WINDOWS ? "Screen capture" : "Screen Recording"}</dt>
              <dd className="text-fg">{health.permissions.screen_recording ? "Allowed" : "Not allowed"}</dd>
              <dt className="text-muted">{IS_WINDOWS ? "UI Automation" : "Accessibility"}</dt>
              <dd className="text-fg">{health.permissions.accessibility ? "Allowed" : "Not allowed"}</dd>
              <dt className="text-muted">Database</dt>
              <dd className="text-fg">{health.db_ok ? "OK" : "Error"}</dd>
              {health.platform !== undefined && health.platform !== null && (
                <>
                  <dt className="text-muted">Capture backend</dt>
                  <dd className="text-fg">
                    {health.platform.capture_backend === null
                      ? "None"
                      : (BACKEND_TEXT[health.platform.capture_backend] ?? health.platform.capture_backend)}
                  </dd>
                </>
              )}
            </dl>
            {health.platform !== undefined && health.platform !== null && health.platform.notices.length > 0 && (
              <ul aria-label="Platform notices" className="flex flex-col gap-2">
                {health.platform.notices.map((notice) => (
                  <li key={notice}>
                    <Notice tone="info">{PLATFORM_NOTICE_TEXT[notice] ?? notice}</Notice>
                  </li>
                ))}
              </ul>
            )}
          </Section>
          <Section
            id="metrics"
            title="Activity"
            description="Frames today count what is stored now. The other numbers count since the background service last started."
          >
            <dl className="grid grid-cols-2 gap-3 sm:grid-cols-3">
              <Stat label="Frames today" value={framesToday} />
              <Stat label="Frames captured" value={formatCount(health.metrics.frames_captured)} />
              <Stat label="Unchanged, not stored" value={formatCount(health.metrics.frames_skipped_same)} />
              <Stat
                label="Dropped (system busy)"
                value={formatCount(health.metrics.frames_dropped_backpressure)}
                warn={health.metrics.frames_dropped_backpressure > 0}
              />
              <Stat
                label="Database write errors"
                value={formatCount(health.metrics.db_write_errors)}
                warn={health.metrics.db_write_errors > 0}
              />
              <Stat label="Text recognition runs" value={formatCount(health.metrics.ocr_runs)} />
              <Stat label="Items redacted" value={formatCount(health.metrics.scrub_hits)} />
            </dl>
          </Section>
          <Section id="skips" title="Skipped, by reason" description="Moments when a frame was deliberately not captured.">
            <table className="w-full text-sm">
              <caption className="sr-only">Skipped frames by reason</caption>
              <tbody className="divide-y divide-line">
                {SKIP_REASONS.map((reason, index) => {
                  const count = health.metrics.gate_skips[index] ?? 0;
                  return (
                    <tr key={reason.key} className={count === 0 ? "text-faint" : "text-fg"}>
                      <th scope="row" className="py-1.5 text-left font-normal">
                        {reason.label}
                      </th>
                      <td className="py-1.5 text-right tabular-nums">{formatCount(count)}</td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </Section>
        </>
      )}
      {health !== null && <IndexSection index={health.index} />}
      {health !== null && <MachineSection health={health} />}
      <Section id="disk" title="Disk usage">
        {storage === null ? <p className="text-sm text-muted">Measuring…</p> : <StorageUsage storage={storage} />}
      </Section>
    </div>
  );
}

export function IndexSection({ index }: { readonly index: IndexProgress | null }) {
  if (index === null) {
    return null;
  }
  const ratio = index.total > 0 ? Math.min(1, index.indexed / index.total) : 1;
  const text = `${formatCount(index.indexed)} of ${formatCount(index.total)} chunks indexed`;
  return (
    <Section
      id="index"
      title="Semantic index"
      description="Search by meaning uses vectors of your captured text. They are made on this Mac, newest first, when the battery and temperature allow."
    >
      <div className="flex flex-col gap-2">
        <div className="flex justify-between text-sm">
          <span className="text-fg">{text}</span>
          <span className="text-muted">
            {index.running ? (index.pending + index.sources_waiting > 0 ? "Indexing" : "Up to date") : "Not running"}
          </span>
        </div>
        <div
          role="progressbar"
          aria-label="Semantic index"
          aria-valuemin={0}
          aria-valuemax={index.total}
          aria-valuenow={index.indexed}
          aria-valuetext={text}
          className="h-2 w-full overflow-hidden rounded-full bg-raised"
        >
          <div className="h-full rounded-full bg-accent" style={{ width: `${(ratio * 100).toFixed(1)}%` }} />
        </div>
      </div>
      {!index.running && (
        <p className="text-sm text-muted">
          Semantic search is off or its model is not installed. Keyword search works as usual.
        </p>
      )}
      {index.capped > 0 && (
        <Notice tone="warn">
          {`The index keeps at most ${formatCount(index.max_vectors)} vectors. The ${formatCount(index.capped)} oldest chunks lost theirs; their text is still found by keyword search.`}
        </Notice>
      )}
      {index.next_model !== null && (
        <p className="text-sm text-muted">
          {`Moving to a new model: ${formatCount(index.next_indexed)} of ${formatCount(index.total)} chunks done. Search uses the current vectors until then.`}
        </p>
      )}
      {index.refused > 0 && (
        <p className="text-xs text-muted">
          {`${formatCount(index.refused)} chunks were not indexed because they still looked like a secret.`}
        </p>
      )}
    </Section>
  );
}

const SHED = [
  "Holding nothing back",
  "Holding back background models",
  "Holding back speech-to-text outside meetings",
  "Holding back speech-to-text and diarization",
];

function formatLag(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) {
    return "Nothing waiting";
  }
  if (ms < 1_000) {
    return `${ms} ms`;
  }
  const seconds = Math.round(ms / 1_000);
  if (seconds < 60) {
    return `${seconds} s`;
  }
  return `${Math.round(seconds / 60)} min`;
}

function MachineSection({ health }: { readonly health: Health }) {
  const audio = health.audio;
  const governor = health.governor;
  const llm = health.llm;
  const index = health.index;
  return (
    <Section
      id="machine"
      title="Audio, index, and models"
      description="What is waiting, and how much of this Mac the models are using."
    >
      {audio !== undefined && (
        <>
          <ul aria-label="Audio devices" className="flex flex-col gap-1 text-sm">
            {audio.devices.map((device) => (
              <li key={device.kind} className="text-fg">
                {`${device.kind === "mic" ? "Microphone" : "System audio"} · ${device.state}${device.reason === null ? "" : ` · ${device.reason}`}`}
              </li>
            ))}
          </ul>
          <p className="text-sm text-fg-soft">
            {`Transcript backlog ${formatCount(audio.transcribe_backlog)} · oldest ${formatLag(audio.transcribe_lag_ms)}`}
          </p>
        </>
      )}
      {index !== null && (
        <p className="text-sm text-fg-soft">
          {`Index lag ${formatLag(index.lag_ms)}${index.lagging === true ? " · behind" : ""}${index.paused === true ? " · paused" : ""}`}
        </p>
      )}
      {governor !== undefined && (
        <p className="text-sm text-fg">
          {`${SHED[governor.shed_level] ?? "Governor"} · ${governor.power} power · ${governor.thermal} · embeddings ${governor.embed ? "allowed" : "held"}`}
        </p>
      )}
      {governor !== undefined && (
        <p className="text-sm text-fg-soft">
          {`Model memory: ${governor.cores_in_use} of ${governor.max_ml_cores} ML cores in use`}
        </p>
      )}
      {llm !== undefined && (
        <p className="text-sm text-fg-soft">
          {`Chat model ${llm.model ?? "none"} · ${llm.state}${llm.reason === null ? "" : ` · ${llm.reason}`}`}
        </p>
      )}
    </Section>
  );
}

/** After the portal was refused or stopped: the user's action that runs it
 * again (its dialog). Capture then waits for an explicit resume. */
function ShareAgain() {
  const [state, setState] = useState<"idle" | "asked" | "error">("idle");
  return (
    <div className="flex items-center gap-3">
      <Button
        onClick={() => {
          ipc
            .requestPermission("screen_recording")
            .then(() => {
              setState("asked");
            })
            .catch(() => {
              setState("error");
            });
        }}
      >
        Share the screen again
      </Button>
      {state === "asked" && (
        <span className="text-sm text-muted">Approve the desktop&apos;s dialog, then resume.</span>
      )}
      {state === "error" && <span className="text-sm text-danger">The recorder did not answer.</span>}
    </div>
  );
}

function Stat({ label, value, warn = false }: { readonly label: string; readonly value: string; readonly warn?: boolean }) {
  return (
    <div className="rounded-md border border-line p-3">
      <dt className="text-xs text-muted">{label}</dt>
      <dd className={`mt-1 text-xl font-semibold tabular-nums ${warn ? "text-warn" : "text-fg"}`}>{value}</dd>
    </div>
  );
}
