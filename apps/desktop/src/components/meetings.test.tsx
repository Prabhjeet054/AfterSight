import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, test } from "vitest";

import { setBackend, type Backend } from "../lib/ipc";
import { highlightedTurn } from "./Meetings";
import { MeetingsScreen } from "./Meetings";
import { MockDaemon } from "../mock/backend";
import { useApp } from "../store";

let mock: MockDaemon;
let previous: Backend;

beforeEach(() => {
  mock = new MockDaemon();
  previous = setBackend(mock.backend());
  useApp.setState(useApp.getInitialState(), true);
  useApp.setState({ screen: "main", view: "meetings" });
});

afterEach(() => {
  cleanup();
  setBackend(previous);
});

test("the list groups meetings and keeps hostile titles as text", async () => {
  render(<MeetingsScreen />);
  expect(await screen.findByRole("button", { name: /Live standup/ })).toBeTruthy();
  expect(screen.getByText("In progress")).toBeTruthy();
  const hostile = screen.getByRole("button", { name: /<img src=x onerror=alert\(1\)>/ });
  expect(hostile.querySelector("img, script")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: /Launch sync/ }));
  expect(await screen.findByRole("list", { name: "Transcript" })).toBeTruthy();
  expect(screen.getByText(/\[redacted\]/)).toBeTruthy();
  expect(screen.getByLabelText("Meeting audio")).toBeTruthy();
});

test("a speaker name must be 1 to 64 characters with no controls", async () => {
  render(<MeetingsScreen />);
  fireEvent.click(await screen.findByRole("button", { name: /Launch sync/ }));
  const renames = await screen.findAllByRole("button", { name: "Rename" });
  const first = renames[0];
  if (first === undefined) {
    throw new Error("no rename button");
  }
  fireEvent.click(first);
  const name = screen.getByRole("textbox", { name: "Name for You" });
  const save = screen.getByRole("button", { name: "Save name" });
  const sent = () => mock.calls.filter((call) => call.command === "rename_speaker");

  fireEvent.change(name, { target: { value: "   " } });
  fireEvent.click(save);
  expect(screen.getByText("Use 1 to 64 characters.")).toBeTruthy();
  expect(sent()).toEqual([]);

  fireEvent.change(name, { target: { value: "a".repeat(65) } });
  fireEvent.click(save);
  expect(screen.getByText("Use 1 to 64 characters.")).toBeTruthy();

  fireEvent.change(name, { target: { value: "Sam\u0001" } });
  fireEvent.click(save);
  expect(screen.getByText("The name cannot contain control characters.")).toBeTruthy();
  expect(sent()).toEqual([]);

  fireEvent.change(name, { target: { value: "  Sam  " } });
  fireEvent.click(save);
  await screen.findByText("Sam");
  expect(sent().map((call) => call.args)).toEqual([{ id: 1, label: "Sam" }]);
});

test("playback highlight follows the chunk's own clock", () => {
  const turns = [
    { id: 1, start_ts: 1_000, end_ts: 4_000, text: "a", speaker_id: 1, speaker_label: "You", chunk: 7 },
    { id: 2, start_ts: 4_000, end_ts: 8_000, text: "b", speaker_id: 2, speaker_label: "Sam", chunk: 7 },
  ];
  expect(highlightedTurn(turns, 7, 0.5)).toBe(1);
  expect(highlightedTurn(turns, 7, 3.2)).toBe(2);
  expect(highlightedTurn(turns, 9, 0)).toBeNull();
});
