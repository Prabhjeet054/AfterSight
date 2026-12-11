import { expect, test } from "vitest";

import type { DayFrame } from "./ipc";
import { appColor, assignColors, buildBands, dayBounds, minuteRange, nearestIndex, shiftDay, topApps } from "./timeline";

function day(count: number, start = Date.UTC(2026, 11, 10, 8), spacing = 4_300): DayFrame[] {
  const apps = ["Safari", "Xcode", "Slack", "Mail"];
  return Array.from({ length: count }, (_, i) => ({
    id: i + 1,
    ts: start + i * spacing,
    app: apps[Math.floor(i / 97) % apps.length] ?? "Safari",
    title: null,
  }));
}

test("bands merge runs of one app and split on app changes and long gaps", () => {
  const frames: DayFrame[] = [
    { id: 1, ts: 0, app: "A", title: null },
    { id: 2, ts: 1_000, app: "A", title: null },
    { id: 3, ts: 2_000, app: "B", title: null },
    { id: 4, ts: 2_000 + 10 * 60_000, app: "B", title: null },
  ];
  expect(buildBands(frames).map((band) => [band.app, band.start, band.end, band.first, band.count])).toEqual([
    ["A", 0, 1_000, 0, 2],
    ["B", 2_000, 2_000, 2, 1],
    ["B", 602_000, 602_000, 3, 1],
  ]);
  expect(buildBands([])).toEqual([]);
});

test("nearest frame by binary search, ties go to the earlier frame", () => {
  const frames = day(5, 0, 100);
  expect(nearestIndex(frames, -50)).toBe(0);
  expect(nearestIndex(frames, 149)).toBe(1);
  expect(nearestIndex(frames, 150)).toBe(1);
  expect(nearestIndex(frames, 151)).toBe(2);
  expect(nearestIndex(frames, 10_000)).toBe(4);
  expect(nearestIndex([], 5)).toBe(-1);
});

test("10,000 frames a day: bands, lookups, and app counts stay well inside a frame budget", () => {
  const frames = day(10_000);
  const t0 = performance.now();
  const bands = buildBands(frames);
  for (let i = 0; i < 1_000; i += 1) {
    nearestIndex(frames, (frames[0]?.ts ?? 0) + i * 43_000);
  }
  const apps = topApps(frames);
  const elapsed = performance.now() - t0;
  expect(bands.length).toBe(Math.ceil(10_000 / 97));
  expect(bands.reduce((sum, band) => sum + band.count, 0)).toBe(10_000);
  expect(apps.reduce((sum, app) => sum + app.frames, 0)).toBe(10_000);
  expect(elapsed).toBeLessThan(50);
});

test("days follow local midnight; a minute is the whole minute", () => {
  const { from, to } = dayBounds(new Date(2026, 2, 8, 15, 30).getTime());
  expect(new Date(from).getHours()).toBe(0);
  expect(new Date(to + 1).getDate()).toBe(9);
  expect(new Date(shiftDay(from, 1)).getDate()).toBe(9);
  expect(new Date(shiftDay(from, -1)).getDate()).toBe(7);
  expect(minuteRange(125_500)).toEqual({ from: 120_000, to: 179_999 });
  expect(appColor("Safari")).toBe(appColor("Safari"));
  expect(appColor("Safari")).toMatch(/^#[0-9a-f]{6}$/);
});

test("a day's busiest apps get distinct colors", () => {
  const apps = ["Figma", "Mail", "Xcode", "Terminal", "Safari", "Notes", "Visual Studio Code", "Slack", "A", "B", "C"];
  const colorOf = assignColors(apps);
  expect(new Set(apps.slice(0, 10).map(colorOf)).size).toBe(10);
  expect(colorOf("C")).toBe(appColor("C"));
  expect(colorOf("unseen")).toBe(appColor("unseen"));
});
