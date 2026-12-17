import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

const invoke = vi.hoisted(() => vi.fn((_command: string, _args?: unknown): Promise<unknown> => Promise.resolve(null)));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => undefined) }));

const { ExclusionsStep, TestStep } = await import("./Onboarding");
const { useApp } = await import("../store");

const INJECTED = '<img src=x onerror="alert(1)"><script>alert(2)</script> key [REDACTED:APIKEY]';

beforeEach(() => {
  invoke.mockReset();
  useApp.setState({
    settings: {
      capture_enabled: false,
      excluded_bundle_ids: ["com.1password.1password", "com.apple.systempreferences"],
      default_excluded_bundle_ids: ["com.1password.1password", "com.apple.systempreferences"],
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

afterEach(cleanup);

test("the test capture shows the stored image and its scrubbed text as plain text", async () => {
  invoke.mockImplementation((command: string) => {
    if (command === "run_test_capture") {
      return Promise.resolve({ outcome: "stored", frame_id: 42, reason: null });
    }
    if (command === "get_frame") {
      return Promise.resolve({
        untrusted: true,
        frame: {
          id: 42,
          ts: 1,
          monitor_id: 1,
          app: "TextEdit",
          bundle_id: "com.apple.TextEdit",
          window_title: "Untitled",
          url: null,
          text: INJECTED,
          text_source: "ax",
          redaction_count: 1,
        },
      });
    }
    return Promise.reject(new Error(`unexpected ${command}`));
  });
  const done = vi.fn(() => undefined);
  const { container } = render(<TestStep onDone={done} />);
  fireEvent.click(screen.getByText("Capture once"));
  await screen.findByText("Stored text (1 redacted)");

  const image = screen.getByAltText("The test capture of TextEdit");
  expect(image.getAttribute("src")).toBe("aftersight-frame://localhost/42");
  expect(screen.getByText(INJECTED).tagName).toBe("PRE");
  expect(container.querySelectorAll("script")).toHaveLength(0);
  expect(container.querySelectorAll("img")).toHaveLength(1);

  fireEvent.click(screen.getByText("This looks right"));
  expect(done).toHaveBeenCalledTimes(1);
});

test("a skipped test capture explains why and offers a retry", async () => {
  invoke.mockResolvedValue({ outcome: "skipped", frame_id: null, reason: "excluded" });
  render(<TestStep onDone={() => undefined} />);
  fireEvent.click(screen.getByText("Capture once"));
  await screen.findByText(/on your exclusion list/);
  expect(screen.queryByText("This looks right")).toBeNull();
});

test("removing a default exclusion asks before the daemon accepts it", async () => {
  const calls: unknown[] = [];
  invoke.mockImplementation((command: string, args?: unknown) => {
    calls.push([command, args]);
    if (command === "list_apps") {
      return Promise.resolve({ untrusted: true, apps: [] });
    }
    const confirm = (args as { confirmWeaken?: boolean } | undefined)?.confirmWeaken;
    if (command === "set_excluded_apps" && confirm !== true) {
      // Tauri rejects with the command's serialized error object, not an Error.
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors
      return Promise.reject({ code: "needs_confirmation", message: "confirm" });
    }
    return Promise.resolve({
      capture_enabled: false,
      excluded_bundle_ids: ["com.apple.systempreferences"],
      default_excluded_bundle_ids: [],
      pause_shortcut: "Alt+Super+P",
    });
  });
  const done = vi.fn(() => undefined);
  render(<ExclusionsStep onDone={done} />);
  fireEvent.click(screen.getByLabelText("com.1password.1password"));
  fireEvent.click(screen.getByText("Save and continue"));
  await screen.findByText("Record these apps?");
  expect(done).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText("Record them"));
  await waitFor(() => {
    expect(done).toHaveBeenCalledTimes(1);
  });
  expect(calls).toContainEqual([
    "set_excluded_apps",
    { bundleIds: ["com.apple.systempreferences"], confirmWeaken: true },
  ]);
});
