import { defineConfig, devices } from "@playwright/test";

// Browser tests of the UI in browser-mock mode (VITE_MOCK=1): a production
// build of the mock app served by `vite preview`, so timings reflect the
// optimised bundle. Set PLAYWRIGHT_CHANNEL=chrome to use an installed Chrome
// instead of Playwright's Chromium (`bunx playwright install chromium`).
const port = 4174;

export default defineConfig({
  testDir: "e2e",
  forbidOnly: Boolean(process.env["CI"]),
  retries: process.env["CI"] ? 1 : 0,
  reporter: process.env["CI"] ? [["list"], ["html", { open: "never" }]] : [["list"]],
  timeout: 60_000,
  use: {
    ...devices["Desktop Chrome"],
    baseURL: `http://localhost:${port}`,
    viewport: { width: 1280, height: 820 },
    locale: "en-US",
    timezoneId: "America/Los_Angeles",
    ...(process.env["PLAYWRIGHT_CHANNEL"] === undefined ? {} : { channel: process.env["PLAYWRIGHT_CHANNEL"] }),
    trace: "retain-on-failure",
  },
  projects: [
    { name: "ui", testMatch: "*.spec.ts", testIgnore: "timeline.spec.ts" },
    // Frame-rate checks run alone, after everything else, so parallel
    // browsers do not take the CPU they are measuring.
    { name: "perf", testMatch: "timeline.spec.ts", dependencies: ["ui"], fullyParallel: false, workers: 1 },
  ],
  webServer: {
    command: `VITE_MOCK=1 bunx vite build --outDir dist-mock --emptyOutDir && bunx vite preview --outDir dist-mock --port ${port} --strictPort`,
    url: `http://localhost:${port}`,
    reuseExistingServer: !process.env["CI"],
    timeout: 120_000,
  },
});
