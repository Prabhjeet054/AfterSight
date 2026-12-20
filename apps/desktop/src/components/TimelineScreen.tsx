// A day at a glance: a scrubber with one colored band per app run, a preview
// of the selected frame, and a virtualized filmstrip of thumbnails. Built for
// 10,000+ frames a day: the scrubber draws bands (not frames) on a canvas, the
// filmstrip renders only what is visible, and thumbnails load only once
// scrolling stops.

import { useVirtualizer } from "@tanstack/react-virtual";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from "react";

import { formatTime } from "../lib/format";
import { frameImageUrl, ipc, type DayFrame, type MeetingSummary } from "../lib/ipc";
import {
  assignColors,
  buildBands,
  dayBounds,
  dayFraction,
  MINUTE,
  nearestIndex,
  shiftDay,
  topApps,
  type Band,
} from "../lib/timeline";
import { useToday } from "../lib/useDebounced";
import { useApp } from "../store";
import { ChevronIcon } from "./icons";
import { Button, Kbd, Notice, inputClass } from "./ui";

const EMPTY: readonly DayFrame[] = [];

/** The time as a film timecode, 24-hour HH:MM:SS, for the strip's edge. */
function timecode(ms: number): string {
  const date = new Date(ms);
  return [date.getHours(), date.getMinutes(), date.getSeconds()].map((part) => String(part).padStart(2, "0")).join(":");
}
const THUMB_WIDTH = 176;

function dateValue(dayStart: number): string {
  const date = new Date(dayStart);
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${date.getFullYear()}-${month}-${day}`;
}

function describeFrame(frame: DayFrame): string {
  const title = frame.title === null || frame.title === "" ? "" : ` — ${frame.title}`;
  return `${formatTime(frame.ts)}, ${frame.app}${title}`;
}

export function TimelineScreen() {
  const today = useToday();
  const [dayStart, setDayStart] = useState(today);
  const dayEnd = useMemo(() => dayBounds(dayStart).to, [dayStart]);
  const ensureDay = useApp((state) => state.ensureDay);
  const dataVersion = useApp((state) => state.dataVersion);
  const openFrame = useApp((state) => state.openFrame);
  const entry = useApp((state) => state.days[dayStart]);
  const [selectedId, setSelectedId] = useState<number | null>(null);

  useEffect(() => {
    ensureDay(dayStart, dayEnd);
  }, [ensureDay, dayStart, dayEnd, dataVersion]);

  const frames = entry?.state === "ready" ? entry.index.frames : EMPTY;
  const bands = useMemo(() => buildBands(frames), [frames]);
  const ranked = useMemo(() => topApps(frames, Number.POSITIVE_INFINITY), [frames]);
  const apps = ranked.slice(0, 8);
  const colorOf = useMemo(() => assignColors(ranked.map((entry) => entry.app)), [ranked]);
  const positions = useMemo(() => new Map(frames.map((frame, index) => [frame.id, index])), [frames]);

  // The newest frame is selected until the user picks one.
  const index = (selectedId === null ? undefined : positions.get(selectedId)) ?? frames.length - 1;
  const selected = frames[index];

  const select = useCallback(
    (next: number) => {
      const frame = frames[Math.max(0, Math.min(frames.length - 1, next))];
      if (frame !== undefined) {
        setSelectedId(frame.id);
      }
    },
    [frames],
  );

  const changeDay = (next: number) => {
    setDayStart(next);
    setSelectedId(null);
  };

  return (
    <div className="flex h-full min-h-0 flex-col gap-4 px-6 pb-5 pt-5">
      <div className="flex flex-wrap items-center gap-1.5">
        <h1 className="mr-auto text-[26px] leading-none text-fg">
          {new Date(dayStart).toLocaleDateString(undefined, {
            weekday: "long",
            month: "long",
            day: "numeric",
          })}
        </h1>
        <Button
          variant="ghost"
          aria-label="Previous day"
          onClick={() => {
            changeDay(shiftDay(dayStart, -1));
          }}
          className="w-8 px-0"
        >
          <ChevronIcon direction="left" />
        </Button>
        <label className="sr-only" htmlFor="timeline-date">
          Day
        </label>
        <input
          id="timeline-date"
          type="date"
          className={inputClass}
          value={dateValue(dayStart)}
          max={dateValue(today)}
          onChange={(event) => {
            const value = event.target.valueAsDate;
            if (value !== null) {
              // valueAsDate is UTC midnight; read the calendar date back as local.
              changeDay(
                dayBounds(new Date(value.getUTCFullYear(), value.getUTCMonth(), value.getUTCDate()).getTime()).from,
              );
            }
          }}
        />
        <Button
          variant="ghost"
          aria-label="Next day"
          disabled={dayStart >= today}
          onClick={() => {
            changeDay(shiftDay(dayStart, 1));
          }}
          className="w-8 px-0"
        >
          <ChevronIcon direction="right" />
        </Button>
        <Button
          disabled={dayStart === today}
          onClick={() => {
            changeDay(today);
          }}
        >
          Today
        </Button>
      </div>

      {entry?.state === "error" && <Notice tone="error">{entry.error}</Notice>}
      {entry?.state === "ready" && entry.index.truncated && (
        <Notice tone="warn">
          This day has more than 20,000 frames. The timeline shows the newest 20,000; use Search for
          earlier ones.
        </Notice>
      )}

      <Scrubber
        frames={frames}
        bands={bands}
        colorOf={colorOf}
        dayStart={dayStart}
        dayEnd={dayEnd}
        index={index}
        loading={entry === undefined || entry.state === "loading"}
        onSelect={select}
        onOpen={() => {
          if (selected !== undefined) {
            openFrame(selected.id);
          }
        }}
      />
      <AudioDay dayStart={dayStart} dayEnd={dayEnd} />

      {apps.length > 0 && (
        <ul aria-label="Apps this day" className="flex flex-wrap gap-x-5 gap-y-1.5 text-xs text-fg-soft">
          {apps.map(({ app, frames: count }) => (
            <li key={app} className="flex items-center gap-1.5">
              <span aria-hidden="true" className="inline-block h-2.5 w-1.5 rounded-xs" style={{ background: colorOf(app) }} />
              {app} <span className="font-mono text-[11px] text-faint">{count.toLocaleString()}</span>
            </li>
          ))}
        </ul>
      )}

      {entry?.state === "ready" && frames.length === 0 && (
        <div className="film-strip flex h-40 shrink-0 items-center justify-center rounded-md">
          <p className="text-sm text-edge-dim">Nothing was captured on this day.</p>
        </div>
      )}

      {selected !== undefined && (
        <Preview
          frame={selected}
          color={colorOf(selected.app)}
          onOpen={() => {
            openFrame(selected.id);
          }}
        />
      )}

      {frames.length > 0 && (
        <Filmstrip
          frames={frames}
          colorOf={colorOf}
          index={index}
          onSelect={select}
          onOpen={(id) => {
            openFrame(id);
          }}
        />
      )}
    </div>
  );
}

function Preview({ frame, color, onOpen }: { readonly frame: DayFrame; readonly color: string; readonly onOpen: () => void }) {
  const [failed, setFailed] = useState<number | null>(null);
  return (
    <figure className="flex min-h-0 flex-1 flex-col gap-2.5">
      <button
        type="button"
        onClick={onOpen}
        aria-label={`Open frame: ${describeFrame(frame)}`}
        className="group flex min-h-0 flex-1 items-center justify-center overflow-hidden rounded-md bg-film p-3 transition-shadow duration-200 hover:shadow-[inset_0_0_0_1px_var(--as-edge-dim)] focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
      >
        {failed === frame.id ? (
          <span className="text-sm text-edge-dim">The image is not available.</span>
        ) : (
          <img
            key={frame.id}
            src={frameImageUrl(frame.id)}
            alt=""
            decoding="async"
            onError={() => {
              setFailed(frame.id);
            }}
            className="max-h-full max-w-full rounded-xs object-contain shadow-overlay"
          />
        )}
      </button>
      <figcaption className="flex items-center gap-2.5 text-sm">
        <span aria-hidden="true" className="inline-block h-3 w-1.5 rounded-xs" style={{ background: color }} />
        <span className="font-semibold text-fg">{frame.app}</span>
        <span className="font-mono text-[12px] text-accent">{formatTime(frame.ts)}</span>
        <span className="min-w-0 flex-1 truncate text-muted">{frame.title}</span>
        <span className="text-xs text-faint">
          <Kbd>Enter</Kbd> open
        </span>
      </figcaption>
    </figure>
  );
}

interface ScrubberProps {
  readonly frames: readonly DayFrame[];
  readonly bands: readonly Band[];
  readonly colorOf: (app: string) => string;
  readonly dayStart: number;
  readonly dayEnd: number;
  readonly index: number;
  readonly loading: boolean;
  readonly onSelect: (index: number) => void;
  readonly onOpen: () => void;
}

/** Meetings and speech under the screen bands. The list is the keyboard path. */
function AudioDay({ dayStart, dayEnd }: { readonly dayStart: number; readonly dayEnd: number }) {
  const openMeeting = useApp((state) => state.openMeeting);
  const [meetings, setMeetings] = useState<readonly MeetingSummary[]>([]);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [width, setWidth] = useState(0);

  useEffect(() => {
    let live = true;
    ipc
      .listMeetings(dayStart, dayEnd)
      .then((page) => {
        if (live) {
          setMeetings(page.meetings);
        }
      })
      .catch(() => {
        if (live) {
          setMeetings([]);
        }
      });
    return () => {
      live = false;
    };
  }, [dayStart, dayEnd]);

  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (canvas === null) {
      return;
    }
    const observer = new ResizeObserver(([entry]) => {
      setWidth(Math.floor(entry?.contentRect.width ?? 0));
    });
    observer.observe(canvas);
    return () => {
      observer.disconnect();
    };
  }, []);

  useEffect(() => {
    const canvas = canvasRef.current;
    const context = canvas?.getContext("2d");
    if (canvas === null || context === null || context === undefined || width === 0) {
      return;
    }
    const ratio = window.devicePixelRatio || 1;
    const height = 28;
    canvas.width = width * ratio;
    canvas.height = height * ratio;
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, width, height);
    context.fillStyle = cssColor("--as-raised");
    context.fillRect(0, 4, width, 20);
    const span = Math.max(1, dayEnd - dayStart);
    for (const meeting of meetings) {
      const end = meeting.ended_at ?? dayEnd;
      const x = ((meeting.started_at - dayStart) / span) * width;
      const w = Math.max(2, ((end - meeting.started_at) / span) * width);
      context.fillStyle = cssColor("--as-line-strong");
      context.fillRect(x, 6, w, 16);
      if (meeting.transcripts > 0) {
        context.fillStyle = cssColor("--as-ok");
        context.fillRect(x, 18, w, 4);
      }
    }
  }, [dayEnd, dayStart, meetings, width]);

  return (
    <section aria-label="Audio this day" className="flex flex-col gap-1">
      <p className="text-[11px] font-semibold text-muted">Audio</p>
      <canvas ref={canvasRef} aria-hidden="true" className="h-7 w-full" />
      {meetings.length === 0 ? (
        <p className="text-xs text-muted">No meetings this day.</p>
      ) : (
        <ul className="flex flex-wrap gap-2">
          {meetings.map((meeting) => (
            <li key={meeting.id}>
              <button
                type="button"
                onClick={() => {
                  openMeeting(meeting.id);
                }}
                className="rounded-md border border-line-strong bg-surface px-2 py-1 text-xs text-fg transition-colors duration-150 hover:border-fg-soft hover:bg-raised focus-visible:outline-2 focus-visible:outline-accent"
              >
                {meeting.title === null || meeting.title === "" ? "Meeting" : meeting.title}
                {meeting.ended_at === null ? " · in progress" : ""}
                {meeting.transcripts > 0 ? " · speech" : ""}
              </button>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

function cssColor(name: string): string {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || "#888";
}

/** The day as a slider: arrows step frames, Page keys jump 15 minutes. */
function Scrubber({ frames, bands, colorOf, dayStart, dayEnd, index, loading, onSelect, onOpen }: ScrubberProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [width, setWidth] = useState(0);
  const [scheme, setScheme] = useState(0);
  const dragging = useRef(false);
  const selected = frames[index];

  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (canvas === null) {
      return;
    }
    const observer = new ResizeObserver(([entry]) => {
      setWidth(Math.floor(entry?.contentRect.width ?? 0));
    });
    observer.observe(canvas);
    const media = window.matchMedia("(prefers-color-scheme: light)");
    const onScheme = () => {
      setScheme((count) => count + 1);
    };
    media.addEventListener("change", onScheme);
    return () => {
      observer.disconnect();
      media.removeEventListener("change", onScheme);
    };
  }, []);

  // Draw: track, hour ticks, one rectangle per band, and the cursor.
  useEffect(() => {
    const canvas = canvasRef.current;
    const context = canvas?.getContext("2d");
    if (canvas === null || context === null || context === undefined || width === 0) {
      return;
    }
    const ratio = window.devicePixelRatio || 1;
    const height = 44;
    canvas.width = width * ratio;
    canvas.height = height * ratio;
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, width, height);
    context.fillStyle = cssColor("--as-raised");
    context.fillRect(0, 8, width, 28);
    context.fillStyle = cssColor("--as-line-strong");
    for (let hour = 0; hour <= 24; hour += 1) {
      const x = Math.round((hour / 24) * (width - 1)) + 0.5;
      context.fillRect(x, hour % 6 === 0 ? 2 : 36, 1, hour % 6 === 0 ? 40 : 6);
    }
    const span = dayEnd - dayStart;
    for (const band of bands) {
      const x = ((band.start - dayStart) / span) * width;
      const w = Math.max(1.5, ((band.end - band.start) / span) * width);
      context.fillStyle = colorOf(band.app);
      context.fillRect(x, 10, w, 24);
    }
    if (selected !== undefined) {
      const x = dayFraction(selected.ts, dayStart, dayEnd) * width;
      // The playhead is the grease-pencil mark: amber, with a cap.
      const at = Math.round(x);
      context.fillStyle = cssColor("--as-accent");
      context.fillRect(at - 1, 0, 2, height);
      context.beginPath();
      context.moveTo(at - 5, 0);
      context.lineTo(at + 5, 0);
      context.lineTo(at, 6);
      context.closePath();
      context.fill();
    }
  }, [bands, colorOf, dayStart, dayEnd, selected, width, scheme]);

  const pick = (event: PointerEvent<HTMLCanvasElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    const fraction = Math.min(1, Math.max(0, (event.clientX - rect.left) / Math.max(1, rect.width)));
    const found = nearestIndex(frames, dayStart + fraction * (dayEnd - dayStart));
    if (found >= 0) {
      onSelect(found);
    }
  };

  const jump = (delta: number) => {
    if (selected !== undefined) {
      const found = nearestIndex(frames, selected.ts + delta);
      // Always move at least one frame in the asked direction.
      onSelect(found === index ? index + Math.sign(delta) : found);
    }
  };

  const onKey = (event: KeyboardEvent<HTMLCanvasElement>) => {
    const keys: Record<string, () => void> = {
      ArrowLeft: () => {
        if (event.shiftKey) {
          jump(-MINUTE);
        } else {
          onSelect(index - 1);
        }
      },
      ArrowRight: () => {
        if (event.shiftKey) {
          jump(MINUTE);
        } else {
          onSelect(index + 1);
        }
      },
      PageUp: () => {
        jump(-15 * MINUTE);
      },
      PageDown: () => {
        jump(15 * MINUTE);
      },
      Home: () => {
        onSelect(0);
      },
      End: () => {
        onSelect(frames.length - 1);
      },
      Enter: onOpen,
    };
    const action = keys[event.key];
    if (action !== undefined) {
      event.preventDefault();
      action();
    }
  };

  return (
    <div className="flex flex-col gap-1">
      <canvas
        ref={canvasRef}
        role="slider"
        tabIndex={0}
        aria-label="Time of day"
        aria-valuemin={0}
        aria-valuemax={Math.max(0, frames.length - 1)}
        aria-valuenow={Math.max(0, index)}
        aria-valuetext={
          loading ? "Loading" : selected === undefined ? "No frames" : describeFrame(selected)
        }
        aria-busy={loading}
        aria-keyshortcuts="ArrowLeft ArrowRight Shift+ArrowLeft Shift+ArrowRight PageUp PageDown Home End Enter"
        onKeyDown={onKey}
        onPointerDown={(event) => {
          dragging.current = true;
          event.currentTarget.setPointerCapture(event.pointerId);
          pick(event);
        }}
        onPointerMove={(event) => {
          if (dragging.current) {
            pick(event);
          }
        }}
        onPointerUp={() => {
          dragging.current = false;
        }}
        className="h-11 w-full cursor-pointer rounded focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent"
      />
      <div aria-hidden="true" className="relative h-4 font-mono text-[10.5px] text-faint">
        {[0, 6, 12, 18].map((hour) => (
          <span key={hour} className="absolute" style={{ left: `${(hour / 24) * 100}%` }}>
            {new Date(dayStart + hour * 60 * MINUTE).toLocaleTimeString(undefined, { hour: "numeric" })}
          </span>
        ))}
      </div>
      <p className="text-xs text-faint">
        <Kbd>←</Kbd> <Kbd>→</Kbd> frame · <Kbd>⇧</Kbd>+arrows minute · <Kbd>PgUp</Kbd> <Kbd>PgDn</Kbd> 15
        minutes · <Kbd>Enter</Kbd> open
      </p>
    </div>
  );
}

interface FilmstripProps {
  readonly frames: readonly DayFrame[];
  readonly colorOf: (app: string) => string;
  readonly index: number;
  readonly onSelect: (index: number) => void;
  readonly onOpen: (id: number) => void;
}

/** Thumbnails in a horizontal virtual list. */
export function Filmstrip({ frames, colorOf, index, onSelect, onOpen }: FilmstripProps) {
  const parentRef = useRef<HTMLDivElement>(null);
  const loaded = useRef(new Set<number>());
  // TanStack Virtual is not React-Compiler safe; this app does not use the
  // compiler, and the component re-renders on every scroll as intended.
  // eslint-disable-next-line react-hooks/incompatible-library
  const virtualizer = useVirtualizer({
    count: frames.length,
    horizontal: true,
    getScrollElement: () => parentRef.current,
    estimateSize: () => THUMB_WIDTH,
    overscan: 3,
  });

  useEffect(() => {
    if (index >= 0) {
      virtualizer.scrollToIndex(index, { align: "center" });
    }
  }, [index, virtualizer]);

  const scrolling = virtualizer.isScrolling;

  return (
    <div
      ref={parentRef}
      role="group"
      aria-label="Filmstrip"
      className="film-strip h-[168px] shrink-0 overflow-x-auto overflow-y-hidden rounded-md"
    >
      <div className="relative h-full" style={{ width: virtualizer.getTotalSize() }}>
        {virtualizer.getVirtualItems().map((item) => {
          const frame = frames[item.index];
          if (frame === undefined) {
            return null;
          }
          // Skip image loads while the strip flies past; keep ones already shown.
          const showImage = !scrolling || loaded.current.has(frame.id);
          if (showImage) {
            loaded.current.add(frame.id);
          }
          const active = item.index === index;
          return (
            <button
              key={frame.id}
              type="button"
              tabIndex={-1}
              aria-current={active ? "true" : undefined}
              aria-label={describeFrame(frame)}
              onClick={() => {
                onSelect(item.index);
              }}
              onDoubleClick={() => {
                onOpen(frame.id);
              }}
              className="group absolute top-0 flex h-full flex-col gap-1.5 px-2 pb-4 pt-[17px] text-left focus-visible:outline-none"
              style={{ width: item.size, transform: `translateX(${item.start}px)` }}
            >
              <span aria-hidden="true" className={`edge-print flex justify-between ${active ? "text-edge" : ""}`}>
                <span data-edge={String(item.index + 1).padStart(4, "0")} />
                <span data-edge={timecode(frame.ts)} />
              </span>
              <span
                className={`block h-[92px] w-full overflow-hidden rounded-xs transition-[outline-color,opacity] duration-150 ${
                  active
                    ? "outline-2 outline-offset-2 outline-accent"
                    : "opacity-80 outline-1 outline-offset-0 outline-transparent group-hover:opacity-100 group-hover:outline-edge-dim"
                }`}
                style={{ background: colorOf(frame.app) }}
              >
                {showImage && (
                  <img
                    src={frameImageUrl(frame.id)}
                    alt=""
                    loading="lazy"
                    decoding="async"
                    className="h-full w-full bg-film-frame object-cover"
                  />
                )}
              </span>
              <span className={`truncate text-[11px] ${active ? "font-semibold text-edge" : "text-edge-dim"}`}>
                {frame.app}
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
