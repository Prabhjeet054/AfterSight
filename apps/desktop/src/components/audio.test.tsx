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

test("cloud transcription is offered only after Recording OK, warns once, and names the provider", async () => {
  mock.cloudStt = { provider: { id: 3, kind: "stt_deepgram", name: "Deepgram" }, acknowledged: false, meetings: [] };
  mock.enableAudioForPreview("US-CA", true);
  render(<MeetingBanner />);
  const offer = await screen.findByRole("button", { name: "Transcribe this meeting in the cloud with Deepgram" });
  expect(offer).toHaveProperty("disabled", true);
  expect(screen.getByTestId("cloud-stt-state").textContent).toContain("Recording OK");
  // The local message until then.
  expect(screen.getByTestId("meeting-banner").textContent).toContain("local note-taker");
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Recording OK" }));
    await Promise.resolve();
  });
  await screen.findByText(/You chose Recording OK/);
  // The banner reloads its status on its next poll; ask now.
  cleanup();
  render(<MeetingBanner />);
  const ready = await screen.findByRole("button", { name: "Transcribe this meeting in the cloud with Deepgram" });
  await waitFor(() => {
    expect(ready).toHaveProperty("disabled", false);
  });
  fireEvent.click(ready);
  const dialog = await screen.findByRole("alertdialog");
  expect(dialog.textContent).toContain("secrets spoken aloud");
  expect(dialog.textContent).toContain("sends this call's audio to Deepgram");
  // Cancelling sends nothing.
  fireEvent.click(screen.getByRole("button", { name: "Keep it on this device" }));
  expect(mock.calls.filter((call) => call.command === "meeting_cloud_stt")).toEqual([]);
  fireEvent.click(screen.getByRole("button", { name: "Transcribe this meeting in the cloud with Deepgram" }));
  await act(async () => {
    fireEvent.click(await screen.findByRole("button", { name: "Send to Deepgram" }));
    await Promise.resolve();
  });
  await screen.findByRole("button", { name: "Stop cloud transcription" });
  expect(screen.getByTestId("cloud-stt-state").textContent).toContain("being sent to Deepgram");
  expect(mock.calls.filter((call) => call.command === "meeting_cloud_stt").map((call) => call.args)).toEqual([
    { meeting: 1, enabled: true, warningAcknowledged: true },
  ]);
  // The message to copy now names the provider.
  let copied = "";
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: {
      writeText: (text: string) => {
        copied = text;
        return Promise.resolve();
      },
    },
  });
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Copy consent message" }));
    await Promise.resolve();
  });
  expect(copied).toContain("Deepgram");
  // Off again; the next time no warning is needed.
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Stop cloud transcription" }));
    await Promise.resolve();
  });
  const again = await screen.findByRole("button", { name: "Transcribe this meeting in the cloud with Deepgram" });
  await act(async () => {
    fireEvent.click(again);
    await Promise.resolve();
  });
  await screen.findByRole("button", { name: "Stop cloud transcription" });
  expect(screen.queryByRole("alertdialog")).toBeNull();
  expect(mock.audioAudit).toEqual(["meeting.recording_ok", "meeting.cloud_stt on", "meeting.cloud_stt off", "meeting.cloud_stt on"]);
});

test("without a speech-to-text provider the banner offers no cloud transcription", async () => {
  mock.enableAudioForPreview("US-NY", true);
  render(<MeetingBanner />);
  await screen.findByRole("button", { name: "Copy consent message" });
  expect(screen.queryByRole("button", { name: /in the cloud/ })).toBeNull();
  expect(screen.queryByTestId("cloud-stt-state")).toBeNull();
});
