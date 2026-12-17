// Chat, search modes, and model install in the browser-mock app.
// While a question streams, the page may only use ipc and custom protocols.

import type { Page, Request } from "@playwright/test";

import { calls, expect, open, test } from "./fixtures";

function allowed(url: string): boolean {
  return (
    url.startsWith("ipc:") ||
    url.startsWith("tauri:") ||
    url.startsWith("asset:") ||
    url.startsWith("blob:") ||
    url.startsWith("data:") ||
    url.startsWith("aftersight-frame:") ||
    url.startsWith("aftersight-audio:")
  );
}

/** Requests made after the page has loaded. The document itself is http on localhost. */
function watchRequests(page: Page): string[] {
  const seen: string[] = [];
  const onRequest = (request: Request) => {
    seen.push(request.url());
  };
  page.on("request", onRequest);
  return seen;
}

test("ask streams, stop cancels it, a citation opens the frame, and the session can be deleted", async ({ page }) => {
  await open(page, "?view=ask");
  const seen = watchRequests(page);
  const question = page.getByLabel("Question");
  await question.fill("where is the plan");
  await page.getByRole("button", { name: "Ask", exact: true }).click();
  await expect(page.getByRole("button", { name: "Stop" })).toBeVisible();
  await expect(page.getByText("The notes")).toBeVisible();
  await page.getByRole("button", { name: "Stop" }).click();
  await expect(page.getByText("the answer was stopped")).toBeVisible();
  await expect(page.getByText("Answered by")).toHaveCount(0);

  await question.fill("where is the plan again");
  await page.getByRole("button", { name: "Ask", exact: true }).click();
  await expect(page.getByText("Answered by llama3.2 on this Mac, nothing left your device")).toBeVisible();
  await expect(page.getByText("the doc")).toBeVisible();
  await expect(page.getByText("shot")).toBeVisible();
  expect(await page.locator("a, img").count()).toBe(0);
  await expect(page.getByText("<script>alert(1)</script>")).toBeVisible();

  await page.getByRole("button", { name: "Frame F1" }).click();
  await expect(page.getByRole("heading", { name: "Frame" })).toBeVisible();
  await page.getByRole("button", { name: "Close" }).click();

  await page.getByRole("button", { name: "Delete session" }).click();
  await expect(page.getByRole("heading", { name: "Delete this chat?" })).toBeVisible();
  await page.getByRole("alertdialog").getByRole("button", { name: "Delete session" }).click();
  await expect(page.getByRole("button", { name: /where is the plan again/ })).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Delete this chat?" })).toHaveCount(0);

  expect(seen.filter((url) => !allowed(url))).toEqual([]);
  const asked = (await calls(page)).filter((call) => call.command === "ask_chat" || call.command === "cancel_ask");
  expect(asked.map((call) => call.command)).toEqual(["ask_chat", "cancel_ask", "ask_chat"]);
});

test("each search mode is sent, and Meaning reports when the index is stopped", async ({ page }) => {
  await open(page, "?view=search");
  const box = page.getByRole("combobox", { name: "Search what you have seen" });
  await box.fill("quarterly");
  await expect(page.getByText("Matched by").first()).toBeVisible();

  const modeOf = async () =>
    page.evaluate(() => {
      const mock = (window as unknown as { __aftersightMock: { calls: { command: string; args: { request?: { mode?: string } } }[] } })
        .__aftersightMock;
      const last = [...mock.calls].reverse().find((call) => call.command === "search");
      return last?.args.request?.mode ?? null;
    });

  expect(await modeOf()).toBe("keyword");
  await page.getByRole("radio", { name: "Smart (hybrid)" }).check();
  await expect.poll(modeOf).toBe("hybrid");
  await page.getByRole("radio", { name: "Meaning (semantic)" }).check();
  await expect.poll(modeOf).toBe("semantic");
  await expect(page.getByText("Semantic search is unavailable")).toHaveCount(0);

  await page.evaluate(() => {
    const mock = (window as unknown as { __aftersightMock: { index: { running: boolean } | null } }).__aftersightMock;
    if (mock.index !== null) {
      mock.index = { ...mock.index, running: false };
    }
  });
  await page.getByRole("radio", { name: "Keyword" }).check();
  await page.getByRole("radio", { name: "Meaning (semantic)" }).check();
  await expect(page.getByText("Semantic search is unavailable. These results are keyword matches.")).toBeVisible();
});

test("install shows progress, and a tampered model reports the signature failure", async ({ page }) => {
  await open(page, "?view=settings");
  const whisper = page.getByRole("listitem").filter({ hasText: "whisper-small" });
  await whisper.getByRole("button", { name: "Install" }).click();
  await expect(page.getByRole("progressbar", { name: "Model install" })).toBeVisible();
  await expect(whisper.getByText("Installed and verified")).toBeVisible();

  const bad = page.getByRole("listitem").filter({ hasText: "bad-model" });
  await bad.getByRole("button", { name: "Install" }).click();
  await expect(page.getByText("The model file does not match its signature (AS-MODEL-003).")).toBeVisible();
  await expect(bad.getByText("Not installed")).toBeVisible();
});
