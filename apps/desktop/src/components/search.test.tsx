// Search: the 250 ms debounce, the app and date filters, and what reaches the backend.

import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import { setBackend, type Backend, type SearchRequest } from "../lib/ipc";
import { MockDaemon } from "../mock/backend";
import { useApp } from "../store";
import { SEARCH_DEBOUNCE_MS, SearchScreen } from "./SearchScreen";

let mock: MockDaemon;
let previous: Backend;

beforeEach(() => {
  vi.useFakeTimers();
  mock = new MockDaemon({ now: new Date(2026, 11, 10, 20, 0).getTime() });
  previous = setBackend(mock.backend());
  useApp.setState(useApp.getInitialState(), true);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  setBackend(previous);
});

const requests = (command: "search" | "timeline") =>
  mock.calls
    .filter((call) => call.command === command)
    .map((call) => (call.args as { request: SearchRequest }).request);

/** Lets timers and the promises they start run. */
async function advance(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

/** Result rows (not the app filter's <option>s). */
function results() {
  return within(screen.getByRole("listbox", { name: "Results" })).queryAllByRole("option");
}

function box() {
  return screen.getByLabelText<HTMLInputElement>("Search what you have seen");
}

test("typing searches once, 250 ms after the last keystroke", async () => {
  render(<SearchScreen />);
  await advance(SEARCH_DEBOUNCE_MS);
  expect(requests("timeline")).toHaveLength(1);

  for (const value of ["q", "qu", "qua", "quar", "quarterly"]) {
    fireEvent.change(box(), { target: { value } });
    await advance(100);
  }
  expect(requests("search")).toHaveLength(0);
  await advance(SEARCH_DEBOUNCE_MS - 101);
  expect(requests("search")).toHaveLength(0);
  await advance(1);
  expect(requests("search").map((request) => request.q)).toEqual(["quarterly"]);
  // Leading and trailing spaces do not start another search.
  fireEvent.change(box(), { target: { value: "  quarterly  " } });
  await advance(SEARCH_DEBOUNCE_MS * 2);
  expect(requests("search")).toHaveLength(1);
});

test("app and date filters reach the request; an empty query lists recent frames", async () => {
  render(<SearchScreen />);
  await advance(SEARCH_DEBOUNCE_MS);
  await advance(0);
  const app = screen.getByLabelText<HTMLSelectElement>("App");
  expect([...app.options].map((option) => option.value)).toContain("com.apple.Safari");

  fireEvent.change(app, { target: { value: "com.apple.Safari" } });
  fireEvent.change(screen.getByLabelText("From"), { target: { value: "2026-12-09" } });
  fireEvent.change(screen.getByLabelText("To"), { target: { value: "2026-12-10" } });
  await advance(SEARCH_DEBOUNCE_MS);
  const last = requests("timeline").at(-1);
  expect(last).toMatchObject({ q: "", app: "com.apple.Safari" });
  expect(last?.from).toBe(new Date(2026, 11, 9).getTime());
  expect(last?.to).toBe(new Date(2026, 11, 11).getTime() - 1);

  fireEvent.change(box(), { target: { value: "plan" } });
  await advance(SEARCH_DEBOUNCE_MS);
  expect(requests("search").at(-1)).toMatchObject({ q: "plan", app: "com.apple.Safari" });
  // Every result is from the chosen app.
  await advance(0);
  const options = results();
  expect(options.length).toBeGreaterThan(0);
  for (const option of options) {
    expect(option.textContent).toMatch(/^Safari ·/);
  }
});

test("a reversed date range or an oversized query is refused without a request", async () => {
  render(<SearchScreen />);
  await advance(SEARCH_DEBOUNCE_MS);
  const before = mock.calls.length;
  fireEvent.change(screen.getByLabelText("From"), { target: { value: "2026-12-10" } });
  fireEvent.change(screen.getByLabelText("To"), { target: { value: "2026-12-01" } });
  await advance(SEARCH_DEBOUNCE_MS);
  expect(screen.getByText("The start date is after the end date.")).toBeTruthy();
  fireEvent.change(screen.getByLabelText("To"), { target: { value: "" } });
  fireEvent.change(box(), { target: { value: "é".repeat(300) } });
  await advance(SEARCH_DEBOUNCE_MS);
  expect(screen.getByText("The search is too long.")).toBeTruthy();
  expect(mock.calls.slice(before).filter((call) => call.command === "search" || call.command === "timeline")).toHaveLength(0);
});

test("arrow keys move the selection and Enter opens that frame", async () => {
  render(<SearchScreen />);
  fireEvent.change(box(), { target: { value: "quarterly" } });
  await advance(SEARCH_DEBOUNCE_MS);
  await advance(0);
  expect(results()[0]?.getAttribute("aria-selected")).toBe("true");
  fireEvent.keyDown(box(), { key: "ArrowDown" });
  expect(results()[1]?.getAttribute("aria-selected")).toBe("true");
  expect(box().getAttribute("aria-activedescendant")).toBe(results()[1]?.id);
  fireEvent.keyDown(box(), { key: "Enter" });
  expect(`hit-${String(useApp.getState().frameId)}`).toBe(results()[1]?.id);
});
