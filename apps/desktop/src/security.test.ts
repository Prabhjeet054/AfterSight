import { resolve } from "node:path";
import { globSync, readFileSync } from "node:fs";
// Static checks: the frontend loads nothing remote and renders no HTML strings.

import { expect, test } from "vitest";

// Vitest runs from the package root, apps/desktop.
const root = `${resolve(process.cwd())}/`;

// src/mock is browser-mock fixture code. It never ships: main.tsx imports it
// only behind a build-time VITE_MOCK check (tested below), and
// scripts/check-release.sh fails if its marker reaches dist/.
function sources(): { path: string; text: string }[] {
  const files = [];
  for (const path of globSync("src/**/*.{ts,tsx,css}", { cwd: root })) {
    if (!path.includes(".test.") && !path.startsWith("src/mock/")) {
      files.push({ path, text: readFileSync(`${root}${path}`, "utf8") });
    }
  }
  files.push({ path: "index.html", text: readFileSync(`${root}index.html`, "utf8") });
  return files;
}

test("no remote URL appears in the shipped frontend", () => {
  for (const { path, text } of sources()) {
    expect({ path, remote: /\bhttps?:\/\/(?!localhost\b|ipc\.localhost\b)/.exec(text)?.[0] ?? null }).toEqual({
      path,
      remote: null,
    });
  }
});

test("no HTML string sinks, eval, or direct network APIs", () => {
  const banned = /dangerouslySetInnerHTML|innerHTML|outerHTML|insertAdjacentHTML|\beval\(|new Function\(|\bfetch\(|XMLHttpRequest|WebSocket|window\.open\(/;
  for (const { path, text } of sources()) {
    expect({ path, hit: banned.exec(text)?.[0] ?? null }).toEqual({ path, hit: null });
  }
});

test("the frontend never uses web storage, so nothing can be persisted in the webview", () => {
  const storage = /\b(localStorage|sessionStorage|indexedDB|document\.cookie|caches\.open)\b/;
  for (const { path, text } of sources()) {
    expect({ path, hit: storage.exec(text)?.[0] ?? null }).toEqual({ path, hit: null });
  }
});

test("only main.tsx loads the mock backend, and only behind the build-time VITE_MOCK check", () => {
  const importers: string[] = [];
  for (const { path, text } of sources()) {
    if (/from\s+["'][./]*mock\/|import\(\s*["'][./]*mock\//.test(text)) {
      importers.push(path);
    }
  }
  expect(importers).toEqual(["src/main.tsx"]);
  const main = readFileSync(`${root}src/main.tsx`, "utf8");
  const guarded = /if \(import\.meta\.env\.VITE_MOCK === "1"\) \{\s*const \{ installMock \} = await import\("\.\/mock\/backend"\);/;
  expect(guarded.test(main)).toBe(true);
  expect(main.match(/mock\//g)?.length).toBe(1);
});

test("react/no-danger and the HTML-sink rule are errors and fire on a component", async () => {
  const { ESLint } = await import("eslint");
  const eslint = new ESLint({ cwd: root });
  const config = (await eslint.calculateConfigForFile(`${root}src/components/FrameViewer.tsx`)) as {
    rules: Record<string, unknown[]>;
  };
  const rule = JSON.stringify(config.rules["no-restricted-syntax"]);
  expect(config.rules["no-restricted-syntax"]?.[0]).toBe(2);
  expect(rule).toContain("dangerouslySetInnerHTML");
  const [result] = await eslint.lintText(
    'export function X({ t }: { readonly t: string }) {\n  return <div dangerouslySetInnerHTML={{ __html: t }} />;\n}\n',
    { filePath: `${root}src/components/FrameViewer.tsx` },
  );
  const fired = new Set(result?.messages.map((message) => message.ruleId));
  expect(fired.has("no-restricted-syntax")).toBe(true);
  expect(fired.has("react/no-danger")).toBe(true);
  for (const rule of ["react/no-danger", "react/no-danger-with-children", "react/jsx-no-script-url"]) {
    expect({ rule, level: config.rules[rule]?.[0] }).toEqual({ rule, level: 2 });
  }
}, 30_000);
