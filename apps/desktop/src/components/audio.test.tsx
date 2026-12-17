import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, test } from "vitest";

import { setBackend, type Backend } from "../lib/ipc";
import { MockDaemon } from "../mock/backend";
import { useApp } from "../store";
import { AudioSettings, AudioSetup, MeetingBanner } from "./Audio";

let mock: MockDaemon;
let previous: Backend;

beforeEach(() => {
  mock = new MockDaemon({ onboarding: true });
  previous = setBackend(mock.backend());
  useApp.setState(useApp.getInitialState(), true);
});

afterEach(() => {
  cleanup();
  setBackend(previous);
});

const PROMPTING = ["audio_consent", "audio_request_permission", "audio_install_models", "audio_preview", "audio_enable"];
const prompted = () => mock.calls.filter((call) => PROMPTING.includes(call.command));

test("a fresh install: audio off, no microphone asked, no models", async () => {
  const status = mock.audioStatus();
  expect([status.enabled, status.models, status.recording_possible]).toEqual([false, "missing", false]);
  render(<AudioSetup onDone={() => undefined} onSkip={() => undefined} />);
  await screen.findByRole("option", { name: "California (US-CA)" });
  const understand = screen.getByRole("button", { name: "I understand" });
  expect(understand).toHaveProperty("disabled", true);
  fireEvent.click(understand);
  expect(prompted()).toEqual([]);
  fireEvent.change(screen.getByLabelText("Where are you?"), { target: { value: "US-CA" } });
  expect(understand).toHaveProperty("disabled", false);
});

test("the daemon refuses every step before I understand", async () => {
  const backend = mock.backend();
  const refusal = (call: Promise<unknown>) => call.then(() => null, (error: unknown) => error);
  for (const [command, args] of [
    ["audio_request_permission", { kind: "microphone" }],
    ["audio_install_models", {}],
    ["audio_preview", {}],
    ["audio_enable", {}],
  ] as const) {
    expect(await refusal(backend.invoke(command, args))).toMatchObject({ code: "needs_confirmation" });
  }
  expect(mock.audioStatus().enabled).toBe(false);
  expect(
    await refusal(
      backend.invoke("audio_consent", { jurisdiction: "US-CA", mode: "always", understood: true, textVersion: 1, confirmAlways: false }),
    ),
  ).toMatchObject({ code: "needs_confirmation" });
});

test("the flow ends with audio on and the tray model live", async () => {
  let done = false;
  render(
    <AudioSetup
      onDone={() => {
        done = true;
      }}
    />,
  );
  await screen.findByRole("option", { name: "California (US-CA)" });
  fireEvent.change(screen.getByLabelText("Where are you?"), { target: { value: "US-CA" } });
  fireEvent.click(screen.getByRole("button", { name: "I understand" }));
  fireEvent.click(await screen.findByRole("button", { name: "Continue" }));
  fireEvent.click(await screen.findByRole("heading", { name: "Why system audio" }).then(() => screen.getByRole("button", { name: "Continue" })));
  fireEvent.click(await screen.findByRole("button", { name: "Record a 10-second test" }));
  expect(await screen.findByText(/\[redacted\]/)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Turn audio on" }));
  await waitFor(() => {
    expect(done).toBe(true);
  }, { timeout: 8_000 });
  expect(prompted().map((call) => call.command)).toEqual([
    "audio_consent",
    "audio_request_permission",
    "audio_request_permission",
    "audio_install_models",
    "audio_preview",
    "audio_enable",
  ]);
  expect(prompted().map((call) => (call.args as { kind?: string } | undefined)?.kind ?? call.command)).toEqual([
    "audio_consent",
    "microphone",
    "system_audio",
    "audio_install_models",
    "audio_preview",
    "audio_enable",
  ]);
  expect(mock.audioStatus()).toMatchObject({ enabled: true, jurisdiction: "US-CA", recording_possible: true });
  const status = (await mock.backend().invoke("get_status")) as { audio: string };
  expect(status.audio).toBe("live");
});

test("switching to Always asks first, and cancelling sends nothing", async () => {
  mock.enableAudioForPreview("US-CA", false);
  render(<AudioSettings />);
  const always = await screen.findByRole("radio", { name: /^Always/ });
  fireEvent.click(always);
  const dialog = await screen.findByRole("alertdialog");
  expect(dialog.textContent).toContain("Record all the time?");
  fireEvent.click(screen.getByRole("button", { name: "Keep the current mode" }));
  expect(mock.calls.filter((call) => call.command === "audio_set_mode")).toEqual([]);
  expect(screen.getByRole("radio", { name: /^Meetings only/ })).toHaveProperty("checked", true);
  fireEvent.click(screen.getByRole("radio", { name: /^Always/ }));
  fireEvent.click(screen.getByRole("button", { name: "Use Always mode" }));
  await waitFor(() => {
    expect(mock.calls.filter((call) => call.command === "audio_set_mode").map((call) => call.args)).toEqual([
      { mode: "always", confirmAlways: true },
    ]);
  });
});

test("the banner shows for an all-party meeting and Recording OK consents", async () => {
  mock.enableAudioForPreview("US-CA", true);
  render(<MeetingBanner />);
  const ok = await screen.findByRole("button", { name: "Recording OK" });
  expect(screen.getByTestId("meeting-banner").textContent).toContain("Only your microphone");
  await act(async () => {
    fireEvent.click(ok);
    await Promise.resolve();
  });
  await screen.findByText(/You chose Recording OK/);
  expect(mock.audioAudit).toEqual(["meeting.recording_ok"]);
});
