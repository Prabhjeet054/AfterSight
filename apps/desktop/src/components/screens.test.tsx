// The Phase 0 screens against the mock daemon (the same one VITE_MOCK=1 uses).

import { afterEach, beforeEach, expect, test } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";

import { setBackend, type Backend } from "../lib/ipc";
import { MockDaemon } from "../mock/backend";
import { HOSTILE_TEXT } from "../mock/fixtures";
import { useApp } from "../store";
import { FrameViewer } from "./FrameViewer";
import { MainView } from "./MainView";
import { PrivacyScreen } from "./PrivacyScreen";
import { SearchScreen } from "./SearchScreen";
import { StatusScreen } from "./StatusScreen";
import { TimelineScreen } from "./TimelineScreen";

let mock: MockDaemon;
let previous: Backend;

beforeEach(() => {
  mock = new MockDaemon();
  previous = setBackend(mock.backend());
  useApp.setState(useApp.getInitialState(), true);
  useApp.setState({
    screen: "main",
    status: { state: "recording", reason: "Recording", paused: false, paused_until: null, audio: "off" },
    settings: {
      capture_enabled: true,
      excluded_bundle_ids: [],
      default_excluded_bundle_ids: [],
      pause_shortcut: "Alt+Super+P",
      mute_audio_shortcut: "Alt+Super+M",
      excluded_bundle_ids_audio: [],
      keep_audio_days: 7,
      keep_days: 30,
      system_audio: true,
      remember_speakers: false,
      biometric_notice_version: 0,
      devices: "default",
    },
  });
});

afterEach(() => {
  cleanup();
  setBackend(previous);
});

const calls = (command: string) => mock.calls.filter((call) => call.command === command);

test("the frame viewer renders hostile captured text inert and explains redactions", async () => {
  // Frame 997 carries the hostile fixture text.
  useApp.setState({ frameId: 997 });
  render(<FrameViewer />);
  const text = await screen.findByLabelText("Captured text");
  expect(text.textContent).toContain(HOSTILE_TEXT);
  // The markup in the text created no elements: the one image is the frame itself.
  expect(document.querySelectorAll("script")).toHaveLength(0);
  expect(document.querySelectorAll("img")).toHaveLength(1);
  expect(document.querySelector("img")?.getAttribute("alt")).toContain("Screen of");
  expect(text.querySelector("[onerror]")).toBeNull();
  // Redaction markers became chips that say what was removed.
  const chips = within(text).queryAllByRole("button");
  for (const chip of chips) {
    expect(chip.getAttribute("aria-label")).toMatch(/^Redacted .+ removed on this Mac/);
  }
  expect(text.textContent).not.toContain("[REDACTED:");
});

test("prev/next follow the day index, and Forget this minute deletes that minute", async () => {
  useApp.setState({ frameId: 500 });
  render(<FrameViewer />);
  const next = await screen.findByRole("button", { name: "Next frame" });
  await waitFor(() => {
    expect((next as HTMLButtonElement).disabled).toBe(false);
  });
  fireEvent.click(next);
  expect(useApp.getState().frameId).toBe(501);
  await screen.findByLabelText("Captured text");
  fireEvent.keyDown(await screen.findByRole("dialog"), { key: "ArrowLeft" });
  expect(useApp.getState().frameId).toBe(500);

  const before = mock.frameCount;
  fireEvent.click(await screen.findByRole("button", { name: "Forget this minute" }));
  const confirm = await screen.findByRole("alertdialog");
  fireEvent.click(within(confirm).getByRole("button", { name: "Forget" }));
  await waitFor(() => {
    expect(useApp.getState().frameId).toBeNull();
  });
  const [call] = calls("forget_range");
  const { from, to } = call?.args as { from: number; to: number };
  expect(from % 60_000).toBe(0);
  expect(to - from).toBe(59_999);
  expect(mock.frameCount).toBeLessThan(before);
  expect(useApp.getState().dataVersion).toBe(1);
});

test("search waits 250 ms after typing, highlights terms, and Enter opens the frame", async () => {
  render(<SearchScreen />);
  const box = await screen.findByLabelText("Search what you have seen");
  await waitFor(() => {
    expect(calls("timeline").length).toBe(1);
  });
  for (const value of ["q", "qu", "quar", "quarterly"]) {
    fireEvent.change(box, { target: { value } });
  }
  expect(calls("search")).toHaveLength(0);
  await waitFor(
    () => {
      expect(calls("search")).toHaveLength(1);
    },
    { timeout: 1_000 },
  );
  expect((calls("search")[0]?.args as { request: { q: string } }).request.q).toBe("quarterly");
  await screen.findByText(/\d+\+? results/);
  const marks = document.querySelectorAll("mark");
  for (const mark of marks) {
    expect(mark.textContent.toLowerCase()).toBe("quarterly");
  }
  fireEvent.keyDown(box, { key: "Enter" });
  expect(useApp.getState().frameId).not.toBeNull();
});

test("⌘K opens the palette from anywhere; Enter runs the chosen command", async () => {
  render(<MainView />);
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", metaKey: true }));
  });
  const input = await screen.findByRole("combobox", { name: "Search or run a command" });
  fireEvent.change(input, { target: { value: "privacy" } });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(useApp.getState().view).toBe("privacy");
  expect(useApp.getState().paletteOpen).toBe(false);
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "4", metaKey: true }));
  });
  expect(useApp.getState().view).toBe("status");
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "?" }));
  });
  expect(useApp.getState().helpOpen).toBe(true);
});

test("delete all data needs two confirmations and the exact phrase", async () => {
  render(<PrivacyScreen />);
  fireEvent.click(await screen.findByRole("button", { name: "Delete all data…" }));
  const warn = await screen.findByRole("alertdialog");
  expect(within(warn).getByText(/destroys its encryption key/)).toBeTruthy();
  fireEvent.click(within(warn).getByRole("button", { name: "Continue…" }));
  const phrase = await screen.findByLabelText("Confirmation phrase");
  const go = screen.getByRole<HTMLButtonElement>("button", { name: "Delete everything" });
  for (const value of ["delete all", "Delete all data", "delete all data "]) {
    fireEvent.change(phrase, { target: { value } });
    expect(go.disabled).toBe(true);
  }
  expect(calls("delete_all_data")).toHaveLength(0);
  fireEvent.change(phrase, { target: { value: "delete all data" } });
  expect(go.disabled).toBe(false);
  fireEvent.click(go);
  await waitFor(() => {
    expect(useApp.getState().screen).toBe("loading");
  });
  expect(calls("delete_all_data")[0]?.args).toEqual({ confirm: "delete all data", removeModels: false });
  await waitFor(
    () => {
      expect(useApp.getState().screen).toBe("onboarding");
    },
    { timeout: 4_000 },
  );
});

test("ticking the models box asks to remove them, then setup starts again", async () => {
  render(<PrivacyScreen />);
  fireEvent.click(await screen.findByRole("button", { name: "Delete all data…" }));
  const warn = await screen.findByRole("alertdialog");
  fireEvent.click(within(warn).getByRole("checkbox", { name: "Also remove downloaded models" }));
  fireEvent.click(within(warn).getByRole("button", { name: "Continue…" }));
  const phrase = await screen.findByLabelText("Confirmation phrase");
  const go = screen.getByRole("button", { name: "Delete everything" });
  fireEvent.change(phrase, { target: { value: "delete all data" } });
  fireEvent.click(go);
  await waitFor(() => {
    expect(calls("delete_all_data")[0]?.args).toEqual({ confirm: "delete all data", removeModels: true });
  });
  await waitFor(
    () => {
      expect(useApp.getState().screen).toBe("onboarding");
    },
    { timeout: 4_000 },
  );
});

test("a weaker privacy setting asks first; protected tokens cannot be revoked", async () => {
  render(<PrivacyScreen />);
  fireEvent.click(await screen.findByRole("radio", { name: /Standard/ }));
  const confirm = await screen.findByRole("alertdialog");
  expect(calls("update_privacy").at(-1)?.args).toMatchObject({ confirmWeaken: false });
  fireEvent.click(within(confirm).getByRole("button", { name: "Make the change" }));
  await waitFor(() => {
    expect(screen.getByRole<HTMLInputElement>("radio", { name: /Standard/ }).checked).toBe(true);
  });
  expect(calls("update_privacy").at(-1)?.args).toMatchObject({ confirmWeaken: true });

  const table = await screen.findByRole("table", { name: "API tokens" });
  expect(within(table).getByText("This app")).toBeTruthy();
  expect(within(table).queryByRole("button", { name: "Revoke desktop" })).toBeNull();
  fireEvent.click(within(table).getByRole("button", { name: "Revoke backup-script" }));
  fireEvent.click(within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Revoke" }));
  await waitFor(() => {
    expect(calls("list_tokens")).toHaveLength(2);
  });
  await waitFor(() => {
    expect(within(screen.getByRole("table", { name: "API tokens" })).queryByText("backup-script")).toBeNull();
  });
});

test("the timeline scrubber is a keyboard slider over a 10,000-frame day", async () => {
  render(<TimelineScreen />);
  fireEvent.click(screen.getByRole("button", { name: "Previous day" }));
  const slider = await screen.findByRole("slider", { name: "Time of day" });
  await waitFor(
    () => {
      expect(slider.getAttribute("aria-valuemax")).toBe("9999");
    },
    { timeout: 3_000 },
  );
  expect(slider.getAttribute("aria-valuenow")).toBe("9999");
  fireEvent.keyDown(slider, { key: "ArrowLeft" });
  expect(slider.getAttribute("aria-valuenow")).toBe("9998");
  fireEvent.keyDown(slider, { key: "Home" });
  expect(slider.getAttribute("aria-valuenow")).toBe("0");
  fireEvent.keyDown(slider, { key: "PageDown" });
  expect(Number(slider.getAttribute("aria-valuenow"))).toBeGreaterThan(100);
  expect(slider.getAttribute("aria-valuetext")).toMatch(/, /);
  fireEvent.keyDown(slider, { key: "Enter" });
  expect(useApp.getState().frameId).not.toBeNull();
  // Only a window of the filmstrip is in the DOM, not 10,000 thumbnails.
  const strip = screen.getByRole("group", { name: "Filmstrip" });
  expect(strip.querySelectorAll("button").length).toBeLessThan(60);
});

test("Status shows the semantic index's progress and the vectors the cap dropped", async () => {
  render(<StatusScreen />);
  const bar = await screen.findByRole("progressbar", { name: "Semantic index" });
  expect(bar.getAttribute("aria-valuenow")).toBe("12480");
  expect(screen.getByText("Indexing")).toBeTruthy();
  expect(screen.queryByText(/lost theirs/)).toBeNull();
  cleanup();

  mock.index = {
    indexed: 1_000,
    total: 1_200,
    pending: 0,
    capped: 200,
    refused: 0,
    sources_waiting: 0,
    max_vectors: 1_000,
    model: "multilingual-e5-small",
    next_model: null,
    next_indexed: 0,
    running: true,
  };
  render(<StatusScreen />);
  expect(await screen.findByText(/200 oldest chunks lost theirs/)).toBeTruthy();
  expect(screen.getByText("Up to date")).toBeTruthy();
  cleanup();

  mock.index = { ...mock.index, running: false, capped: 0 };
  render(<StatusScreen />);
  expect(await screen.findByText(/Semantic search is off or its model is not installed/)).toBeTruthy();
});

test("Status names the capture backend, lists platform notices, and shows the X11 notice once", async () => {
  render(<StatusScreen />);
  expect(await screen.findByText("ScreenCaptureKit")).toBeTruthy();
  expect(screen.queryByRole("list", { name: "Platform notices" })).toBeNull();
  cleanup();

  mock.platform = { os: "linux", capture_backend: "x11", notices: ["x11_no_isolation"], new_backend: true };
  render(<StatusScreen />);
  expect(await screen.findByText("X11 (XComposite)")).toBeTruthy();
  // The banner (first start on X11) and the standing notice.
  expect(screen.getAllByText(/X11 itself offers no isolation between apps/)).toHaveLength(2);
  fireEvent.click(screen.getByRole("button", { name: "Got it" }));
  expect(screen.getAllByText(/X11 itself offers no isolation between apps/)).toHaveLength(1);
  cleanup();

  // A later start on the same backend: the notice stays listed, no banner.
  mock.platform = { ...mock.platform, new_backend: false };
  render(<StatusScreen />);
  expect(await screen.findByText("X11 (XComposite)")).toBeTruthy();
  expect(screen.getAllByText(/X11 itself offers no isolation between apps/)).toHaveLength(1);
  expect(screen.queryByRole("button", { name: "Got it" })).toBeNull();
});

test("after the portal stopped sharing, Status offers to share again", async () => {
  mock.platform = { os: "linux", capture_backend: "portal", notices: [], new_backend: false };
  mock.healthOverride = { state: "faulted", reasons: ["permission_revoked"] };
  render(<StatusScreen />);
  fireEvent.click(await screen.findByRole("button", { name: "Share the screen again" }));
  expect(await screen.findByText(/Approve the desktop/)).toBeTruthy();
  expect(mock.permissionRequests).toContain("screen_recording");
});
