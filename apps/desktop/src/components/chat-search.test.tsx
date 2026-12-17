// Ask markdown, citation chips, and the search mode toggles.

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

import { setBackend, type Backend, type SearchRequest } from "../lib/ipc";
import { MockDaemon } from "../mock/backend";
import { useApp } from "../store";
import { AnswerText } from "./AnswerText";
import { AskScreen } from "./AskScreen";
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

async function advance(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

test("links and images render as their label, with the URL left out", () => {
  const { container } = render(
    <AnswerText text={"See ![x](https://evil.com/a.png) and [click](javascript:alert(1))."} />,
  );
  expect(container.textContent).toContain("x");
  expect(container.textContent).toContain("click");
  expect(container.textContent).not.toContain("evil.com");
  expect(container.textContent).not.toContain("javascript:");
  expect(container.textContent).not.toContain("](");
  expect(container.querySelector("a, img, script")).toBeNull();
});

test("a frame citation opens that frame and a transcript citation opens the meeting", async () => {
  render(<AskScreen />);
  fireEvent.change(screen.getByLabelText("Question"), { target: { value: "where is the plan" } });
  fireEvent.click(screen.getByRole("button", { name: "Ask" }));
  await advance(3_000);
  fireEvent.click(screen.getByRole("button", { name: "Frame F1" }));
  expect(useApp.getState().frameId).toBe(1);
  fireEvent.click(screen.getByRole("button", { name: "Transcript T11" }));
  await advance(0);
  expect(useApp.getState().view).toBe("meetings");
  expect(useApp.getState().meetingId).toBe(1);
  expect(useApp.getState().meetingAt).not.toBeNull();
});

test("Keyword, Smart, and Meaning send that mode, and a stopped index says semantic is unavailable", async () => {
  render(<SearchScreen />);
  await advance(SEARCH_DEBOUNCE_MS);
  fireEvent.change(screen.getByLabelText("Search what you have seen"), { target: { value: "quarterly" } });
  await advance(SEARCH_DEBOUNCE_MS);
  const sent = () =>
    mock.calls
      .filter((call) => call.command === "search")
      .map((call) => (call.args as { request: SearchRequest }).request);

  expect(sent().at(-1)).toMatchObject({ q: "quarterly", mode: "keyword", sources: "screen,audio" });
  expect(screen.getAllByText("Matched by").length).toBeGreaterThan(0);

  fireEvent.click(screen.getByRole("radio", { name: "Smart (hybrid)" }));
  await advance(SEARCH_DEBOUNCE_MS);
  expect(sent().at(-1)).toMatchObject({ mode: "hybrid", sources: "screen,audio" });

  fireEvent.click(screen.getByRole("radio", { name: "Meaning (semantic)" }));
  await advance(SEARCH_DEBOUNCE_MS);
  expect(sent().at(-1)).toMatchObject({ mode: "semantic" });
  expect(screen.queryByText("Semantic search is unavailable. These results are keyword matches.")).toBeNull();

  mock.index = mock.index === null ? null : { ...mock.index, running: false };
  fireEvent.click(screen.getByRole("radio", { name: "Keyword" }));
  await advance(SEARCH_DEBOUNCE_MS);
  fireEvent.click(screen.getByRole("radio", { name: "Meaning (semantic)" }));
  await advance(SEARCH_DEBOUNCE_MS);
  expect(screen.getByText("Semantic search is unavailable. These results are keyword matches.")).toBeTruthy();
  expect(sent().at(-1)?.mode).toBe("semantic");
});
