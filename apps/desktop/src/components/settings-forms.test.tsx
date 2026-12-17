// Validation in the Privacy and Settings forms: nothing out of bounds is sent.

import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, test } from "vitest";

import { setBackend, type Backend } from "../lib/ipc";
import { MockDaemon } from "../mock/backend";
import { useApp } from "../store";
import { PrivacyScreen } from "./PrivacyScreen";
import { SettingsPanel } from "./SettingsPanel";

let mock: MockDaemon;
let previous: Backend;

beforeEach(() => {
  mock = new MockDaemon();
  previous = setBackend(mock.backend());
  useApp.setState(useApp.getInitialState(), true);
});

afterEach(() => {
  cleanup();
  setBackend(previous);
});

const updates = () =>
  mock.calls.filter((call) => call.command === "update_privacy").map((call) => call.args);

test("retention days and the storage cap are bounded before anything is sent", async () => {
  render(<PrivacyScreen />);
  const days = await screen.findByLabelText<HTMLInputElement>("Keep history for (days)");
  const cap = screen.getByLabelText<HTMLInputElement>("Storage cap (GB)");
  const form = days.closest("form");
  if (form === null) {
    throw new Error("no form");
  }
  const save = within(form).getByRole<HTMLButtonElement>("button", { name: "Save" });
  expect(save.disabled).toBe(true);

  for (const bad of ["0", "3651", "1.5", "", "-3"]) {
    fireEvent.change(days, { target: { value: bad } });
    expect({ bad, invalid: days.getAttribute("aria-invalid"), disabled: save.disabled }).toEqual({
      bad,
      invalid: "true",
      disabled: true,
    });
  }
  expect(screen.getByText("Days are 1 to 3650; the cap is 1 to 100000 GB.")).toBeTruthy();
  fireEvent.change(days, { target: { value: "90" } });
  for (const bad of ["0", "100001", "2.5"]) {
    fireEvent.change(cap, { target: { value: bad } });
    expect(save.disabled).toBe(true);
  }
  fireEvent.submit(form);
  expect(updates()).toHaveLength(0);

  fireEvent.change(cap, { target: { value: "50" } });
  expect(save.disabled).toBe(false);
  fireEvent.click(save);
  // Longer retention keeps more, so the daemon asks first; confirm it.
  fireEvent.click(within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Make the change" }));
  await waitFor(() => {
    expect(updates().at(-1)).toEqual({ update: { keep_days: 90, max_storage_gb: 50 }, confirmWeaken: true });
  });
});

test("window-title patterns: empty and duplicate patterns cannot be added", async () => {
  render(<PrivacyScreen />);
  const draft = await screen.findByLabelText<HTMLInputElement>("New window title pattern");
  const add = screen.getByRole<HTMLButtonElement>("button", { name: "Add pattern" });
  expect(draft.maxLength).toBe(256);
  for (const value of ["", "   ", "*Private Browsing*", "  *Private Browsing*  "]) {
    fireEvent.change(draft, { target: { value } });
    expect({ value, disabled: add.disabled }).toEqual({ value, disabled: true });
  }
  fireEvent.change(draft, { target: { value: "  Bank — *  " } });
  fireEvent.click(add);
  await waitFor(() => {
    expect(updates().at(-1)).toEqual({
      update: { excluded_window_title_patterns: ["*Private Browsing*", "Bank — *"] },
      confirmWeaken: false,
    });
  });
  await waitFor(() => {
    expect(draft.value).toBe("");
  });
});

test("an app picker offers only well-formed bundle ids that are not listed yet", async () => {
  render(<PrivacyScreen />);
  const section = await screen.findByRole("region", { name: "Apps never captured" });
  const filter = within(section).getByLabelText<HTMLInputElement>("Add an app: type a name or a bundle id");
  const offers = () =>
    within(screen.getByRole("list", { name: "Apps to add to Excluded apps" }))
      .queryAllByRole("button")
      .map((button) => button.textContent);
  for (const bad of ["bad id", "com.example/../x", "nodots", "com.agilebits.onepassword7"]) {
    fireEvent.change(filter, { target: { value: bad } });
    expect({ bad, offers: offers().filter((text) => text.includes(bad)) }).toEqual({ bad, offers: [] });
  }
  fireEvent.change(filter, { target: { value: "spot" } });
  await waitFor(() => {
    expect(offers()).toEqual(["+ Spotifyrunning"]);
  });
  fireEvent.change(filter, { target: { value: "com.example.Tool" } });
  expect(offers()).toEqual(["+ com.example.Tool"]);
  fireEvent.click(screen.getByRole("button", { name: "+ com.example.Tool" }));
  await waitFor(() => {
    expect(updates().at(-1)?.["update"]).toMatchObject({
      excluded_bundle_ids: expect.arrayContaining(["com.example.Tool"]) as unknown,
    });
  });
});

test("the pause shortcut accepts only modifier + letter, digit, or F-key", async () => {
  useApp.setState({
    settings: { capture_enabled: true, excluded_bundle_ids: [], default_excluded_bundle_ids: [], pause_shortcut: "Alt+Super+P", mute_audio_shortcut: "Alt+Super+M", excluded_bundle_ids_audio: [], keep_audio_days: 7, keep_days: 30, system_audio: true, remember_speakers: false, biometric_notice_version: 0, devices: "default" },
  });
  render(<SettingsPanel />);
  const button = screen.getByRole("button", { name: "⌥⌘P" });
  fireEvent.click(button);
  expect(button.textContent).toBe("Press keys…");
  // A plain letter and a lone modifier are ignored; recording continues.
  fireEvent.keyDown(button, { code: "KeyK", key: "k" });
  fireEvent.keyDown(button, { code: "MetaLeft", key: "Meta", metaKey: true });
  expect(button.textContent).toBe("Press keys…");
  expect(mock.calls.filter((call) => call.command === "set_pause_shortcut")).toHaveLength(0);
  fireEvent.keyDown(button, { code: "KeyK", key: "k", ctrlKey: true, shiftKey: true });
  await waitFor(() => {
    expect(mock.calls.find((call) => call.command === "set_pause_shortcut")?.args).toEqual({ shortcut: "Ctrl+Shift+K" });
  });
});

test("updates: checked only on request, notes are text, install needs confirmation", async () => {
  render(<SettingsPanel />);
  const region = screen.getByRole("region", { name: "Updates" });
  expect(mock.calls.some((call) => call.command === "check_for_update")).toBe(false);
  fireEvent.click(within(region).getByRole("button", { name: "Check for updates" }));
  await within(region).findByText("Version 0.1.1 is available");
  // The manifest's notes are untrusted: markup stays literal text.
  expect(within(region).getByText(/<b>Notes are shown as text\.<\/b>/)).toBeTruthy();
  expect(region.querySelector("b")).toBeNull();

  fireEvent.click(within(region).getByRole("button", { name: "Install 0.1.1…" }));
  const dialog = await screen.findByRole("alertdialog");
  fireEvent.click(within(dialog).getByRole("button", { name: "Not now" }));
  await waitFor(() => {
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });
  expect(mock.updatesInstalled).toEqual([]);

  fireEvent.click(within(region).getByRole("button", { name: "Install 0.1.1…" }));
  fireEvent.click(within(await screen.findByRole("alertdialog")).getByRole("button", { name: "Install and restart" }));
  await within(region).findByText("Installed. Aftersight is restarting.");
  expect(mock.updatesInstalled).toEqual(["0.1.1"]);
  expect(mock.calls.filter((call) => call.command === "install_update").map((call) => call.args)).toEqual([
    { version: "0.1.1" },
  ]);
});
