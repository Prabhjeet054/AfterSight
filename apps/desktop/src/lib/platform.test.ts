import { describe, expect, it } from "vitest";

import { permissionCopy } from "../components/Onboarding";
import { reasonTexts } from "./status";

describe("platform wording", () => {
  it("names Windows settings on Windows and macOS settings elsewhere", () => {
    const windows = reasonTexts(true);
    const mac = reasonTexts(false);
    expect(windows.permission_revoked).toContain("Settings > Privacy & security");
    expect(windows.permission_revoked).not.toContain("System Settings");
    expect(mac.permission_revoked).toContain("System Settings");
    expect(windows.key_unavailable).toContain("TPM");
    expect(mac.key_unavailable).toContain("Keychain");
  });

  it("does not tell Windows users to grant permissions Windows never asks for", () => {
    const copy = permissionCopy(true);
    expect(copy.screen_recording.why).toContain("does not ask");
    expect(copy.accessibility.why).toContain("asks nothing");
    for (const kind of ["screen_recording", "accessibility"] as const) {
      expect(copy[kind].why + copy[kind].how).not.toContain("System Settings");
    }
    expect(permissionCopy(false).screen_recording.how).toContain("System Settings");
  });
});

describe("Linux wording", () => {
  it("names the Linux switches and never a settings page Linux lacks", () => {
    const linux = reasonTexts(false, true);
    expect(linux.no_ax).toContain("gsettings set org.gnome.desktop.interface toolkit-accessibility true");
    expect(linux.permission_revoked).toContain("Share the screen again");
    expect(linux.permission_revoked).not.toContain("System Settings");
    expect(linux.key_unavailable).toContain("Secret Service");
    const copy = permissionCopy(false, true);
    expect(copy.screen_recording.link).toBeNull();
    expect(copy.accessibility.link).toBeNull();
    expect(copy.accessibility.how).toContain("gsettings");
  });
});
