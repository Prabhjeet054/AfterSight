import { beforeEach, expect, test, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn((_command: string, _args?: unknown): Promise<unknown> => Promise.resolve(null)));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: () => Promise.resolve(() => undefined) }));

const { CommandError, frameImageUrl, ipc } = await import("./ipc");

beforeEach(() => {
  invoke.mockReset();
});

test("commands are called by name with camelCase arguments", async () => {
  invoke.mockResolvedValue({ capture_enabled: true });
  await ipc.setExcludedApps(["com.example.A"], true);
  expect(invoke).toHaveBeenCalledWith("set_excluded_apps", {
    bundleIds: ["com.example.A"],
    confirmWeaken: true,
  });
  await ipc.search({ q: "invoice", limit: 20 });
  expect(invoke).toHaveBeenLastCalledWith("search", { request: { q: "invoice", limit: 20 } });
  await ipc.openLink("privacy_policy");
  expect(invoke).toHaveBeenLastCalledWith("open_link", { link: "privacy_policy" });
});

test("command errors keep their code; anything else becomes a protocol error", async () => {
  invoke.mockRejectedValue({ code: "needs_confirmation", message: "confirm" });
  const caught = await ipc.settings().catch((error: unknown) => error);
  expect(caught).toBeInstanceOf(CommandError);
  expect((caught as InstanceType<typeof CommandError>).code).toBe("needs_confirmation");

  invoke.mockRejectedValue("a raw string");
  const raw = await ipc.settings().catch((error: unknown) => error);
  expect((raw as InstanceType<typeof CommandError>).code).toBe("protocol");
  expect((raw as Error).message).not.toContain("raw string");
});

test("frame image URLs only take positive safe integers", () => {
  expect(frameImageUrl(42)).toBe("aftersight-frame://localhost/42");
  for (const bad of [0, -1, 1.5, Number.NaN, 2 ** 53]) {
    expect(() => frameImageUrl(bad)).toThrow();
  }
});
