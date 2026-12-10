// Static checks: the frontend loads nothing remote and renders no HTML strings.

import { expect, test } from "bun:test";
import { Glob } from "bun";

const root = new URL("..", import.meta.url).pathname;

async function sources(): Promise<{ path: string; text: string }[]> {
  const files = [];
  for await (const path of new Glob("src/**/*.{ts,tsx,css}").scan(root)) {
    if (!path.includes(".test.")) {
      files.push({ path, text: await Bun.file(`${root}${path}`).text() });
    }
  }
  files.push({ path: "index.html", text: await Bun.file(`${root}index.html`).text() });
  return files;
}

test("no remote URL appears in the shipped frontend", async () => {
  for (const { path, text } of await sources()) {
    expect({ path, remote: /\bhttps?:\/\/(?!localhost\b|ipc\.localhost\b)/.exec(text)?.[0] ?? null }).toEqual({
      path,
      remote: null,
    });
  }
});

test("no HTML string sinks, eval, or direct network APIs", async () => {
  const banned = /dangerouslySetInnerHTML|innerHTML|outerHTML|insertAdjacentHTML|\beval\(|new Function\(|\bfetch\(|XMLHttpRequest|WebSocket|window\.open\(/;
  for (const { path, text } of await sources()) {
    expect({ path, hit: banned.exec(text)?.[0] ?? null }).toEqual({ path, hit: null });
  }
});

test("the frontend never uses web storage, so nothing can be persisted in the webview", async () => {
  const storage = /\b(localStorage|sessionStorage|indexedDB|document\.cookie|caches\.open)\b/;
  for (const { path, text } of await sources()) {
    expect({ path, hit: storage.exec(text)?.[0] ?? null }).toEqual({ path, hit: null });
  }
});
