// Day index maths for the timeline: app bands, nearest frame, day bounds.
// Pure and allocation-light so 10,000+ frames a day stay fast.

import type { DayFrame } from "./ipc";

const MINUTE = 60_000;
const DAY = 24 * 60 * MINUTE;

/** A run of frames from one app with no gap longer than `gapMs`. */
export interface Band {
  readonly app: string;
  readonly start: number;
  readonly end: number;
  readonly first: number;
  readonly count: number;
}

/** Consecutive frames of one app, merged into bands. `frames` is oldest first. */
export function buildBands(frames: readonly DayFrame[], gapMs = 5 * MINUTE): readonly Band[] {
  const bands: Band[] = [];
  let open: { app: string; start: number; end: number; first: number; count: number } | null = null;
  for (let i = 0; i < frames.length; i += 1) {
    const frame = frames[i];
    if (frame === undefined) {
      continue;
    }
    if (open !== null && open.app === frame.app && frame.ts - open.end <= gapMs) {
      open.end = frame.ts;
      open.count += 1;
      continue;
    }
    if (open !== null) {
      bands.push(open);
    }
    open = { app: frame.app, start: frame.ts, end: frame.ts, first: i, count: 1 };
  }
  if (open !== null) {
    bands.push(open);
  }
  return bands;
}

/** Index of the frame closest to `ts`, or -1 for an empty list. Binary search. */
export function nearestIndex(frames: readonly DayFrame[], ts: number): number {
  if (frames.length === 0) {
    return -1;
  }
  let lo = 0;
  let hi = frames.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if ((frames[mid]?.ts ?? 0) < ts) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  const after = frames[lo]?.ts ?? 0;
  const before = frames[lo - 1]?.ts;
  return before !== undefined && ts - before <= after - ts ? lo - 1 : lo;
}

/** Local midnight at the start of the day holding `ms`, and the next one. */
export function dayBounds(ms: number): { readonly from: number; readonly to: number } {
  const start = new Date(ms);
  start.setHours(0, 0, 0, 0);
  const end = new Date(start);
  end.setDate(end.getDate() + 1);
  return { from: start.getTime(), to: end.getTime() - 1 };
}

/** Moves a day start by `days`, across daylight-saving changes. */
export function shiftDay(dayStart: number, days: number): number {
  const date = new Date(dayStart);
  date.setDate(date.getDate() + days);
  return dayBounds(date.getTime()).from;
}

/** The whole minute holding `ts`: what "Forget this minute" deletes. */
export function minuteRange(ts: number): { readonly from: number; readonly to: number } {
  const from = Math.floor(ts / MINUTE) * MINUTE;
  return { from, to: from + MINUTE - 1 };
}

/** Fraction of the day `ts` falls at, clamped to 0..1. */
export function dayFraction(ts: number, dayStart: number, dayEnd: number): number {
  const span = Math.max(1, dayEnd - dayStart);
  return Math.min(1, Math.max(0, (ts - dayStart) / span));
}

// Ten dye-print hues, spaced for contrast on the light and the dark ground.
// None is amber: amber is the playhead and the selection.
const PALETTE = [
  "#5d8fdb",
  "#d4604f",
  "#4fa77d",
  "#9b78d6",
  "#c4a22a",
  "#3fa1a8",
  "#d46f9e",
  "#8193ad",
  "#8fae4a",
  "#b47a52",
] as const;

/** A stable color for an app name. */
export function appColor(app: string): string {
  let hash = 2166136261;
  for (let i = 0; i < app.length; i += 1) {
    hash = Math.imul(hash ^ app.charCodeAt(i), 16777619);
  }
  return PALETTE[(hash >>> 0) % PALETTE.length] ?? PALETTE[0];
}

/**
 * Distinct colors for a day's apps. The busiest apps each get their own
 * palette color, keeping their hashed color when it is free; apps beyond the
 * palette fall back to the hashed color.
 */
export function assignColors(appsByCount: readonly string[]): (app: string) => string {
  const taken = new Set<string>();
  const assigned = new Map<string, string>();
  for (const app of appsByCount.slice(0, PALETTE.length)) {
    const start = PALETTE.indexOf(appColor(app) as (typeof PALETTE)[number]);
    for (let step = 0; step < PALETTE.length; step += 1) {
      const color = PALETTE[(start + step) % PALETTE.length] ?? PALETTE[0];
      if (!taken.has(color)) {
        taken.add(color);
        assigned.set(app, color);
        break;
      }
    }
  }
  return (app) => assigned.get(app) ?? appColor(app);
}

/** Apps by frames in the day, most first. */
export function topApps(frames: readonly DayFrame[], limit = 8): readonly { app: string; frames: number }[] {
  const counts = new Map<string, number>();
  for (const frame of frames) {
    counts.set(frame.app, (counts.get(frame.app) ?? 0) + 1);
  }
  return [...counts.entries()]
    .map(([app, count]) => ({ app, frames: count }))
    .sort((a, b) => b.frames - a.frames || a.app.localeCompare(b.app))
    .slice(0, limit);
}

export { DAY, MINUTE };
