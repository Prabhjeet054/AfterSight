// What the recorder is doing: health and why, counters since the service
// started, frames today, skips by reason, and disk usage.

import { useEffect, useState } from "react";

import { formatTime } from "../lib/format";
import { ipc, type Health, type Storage } from "../lib/ipc";
import { formatCount, REASON_TEXT, SKIP_REASONS, STATE_TEXT } from "../lib/status";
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
    <div className="mx-auto flex max-w-3xl flex-col gap-6 p-5">
      <div className="flex items-center gap-3">
        <h1 className="mr-auto text-lg font-semibold text-fg">Status</h1>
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
            <dl className="grid grid-cols-[auto_1fr] gap-x-6 gap-y-1 text-sm">
              <dt className="text-muted">Last frame saved</dt>
              <dd className="text-fg">
                {health.last_frame_persisted_at === null ? "Never" : formatTime(health.last_frame_persisted_at)}
              </dd>
              <dt className="text-muted">Screen Recording</dt>
              <dd className="text-fg">{health.permissions.screen_recording ? "Allowed" : "Not allowed"}</dd>
              <dt className="text-muted">Accessibility</dt>
              <dd className="text-fg">{health.permissions.accessibility ? "Allowed" : "Not allowed"}</dd>
              <dt className="text-muted">Database</dt>
              <dd className="text-fg">{health.db_ok ? "OK" : "Error"}</dd>
            </dl>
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
      <Section id="disk" title="Disk usage">
        {storage === null ? <p className="text-sm text-muted">Measuring…</p> : <StorageUsage storage={storage} />}
      </Section>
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
