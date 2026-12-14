// Every screen and dialog the a11y scan and the screenshots visit.

import type { Page } from "@playwright/test";

import { expect, open, previousDay } from "./fixtures";

export interface Screen {
  readonly name: string;
  readonly height?: number;
  readonly show: (page: Page) => Promise<void>;
}

export const SCREENS: readonly Screen[] = [
  {
    name: "onboarding",
    show: async (page) => {
      await open(page, "?onboarding");
      await expect(page.getByRole("heading", { level: 1 }).first()).toBeVisible();
    },
  },
  {
    name: "audio-setup",
    height: 1300,
    show: async (page) => {
      await open(page, "?view=settings");
      await page.getByRole("button", { name: "Turn on audio…" }).click();
      await page.getByLabel("Where are you?").selectOption("US-CA");
      await expect(page.getByTestId("audio-rule")).toBeVisible();
    },
  },
  {
    name: "meeting-banner",
    show: async (page) => {
      await open(page, "?view=status&audio=US-CA&meeting");
      await expect(page.getByTestId("meeting-banner")).toBeVisible();
    },
  },
  {
    name: "settings-audio",
    height: 1500,
    show: async (page) => {
      await open(page, "?view=settings&audio=US-CA");
      await expect(page.getByText(/Audio is on\./)).toBeVisible();
    },
  },
  {
    name: "timeline",
    show: async (page) => {
      await open(page);
      await previousDay(page);
      await page.waitForTimeout(400);
    },
  },
  {
    name: "search",
    show: async (page) => {
      await open(page, "?view=search&q=owner");
      await expect(page.getByRole("listbox", { name: "Results" }).getByRole("option").first()).toBeVisible();
    },
  },
  {
    name: "frame-viewer",
    show: async (page) => {
      await open(page, "?frame=2991");
      await expect(page.getByRole("dialog").getByLabel("Captured text")).toBeVisible();
      await expect(page.getByRole("button", { name: "Next frame" })).toBeEnabled();
    },
  },
  {
    name: "frame-viewer-hostile",
    show: async (page) => {
      await open(page, "?frame=997");
      await expect(page.getByRole("dialog").getByLabel("Captured text")).toContainText("onerror");
    },
  },
  {
    name: "privacy",
    height: 2400,
    show: async (page) => {
      await open(page, "?view=privacy");
      await expect(page.getByRole("table", { name: "API tokens" })).toBeVisible();
      await expect(page.getByText(/GB used/)).toBeVisible();
    },
  },
  {
    name: "delete-all-dialog",
    show: async (page) => {
      await open(page, "?view=privacy");
      await page.getByRole("button", { name: "Delete all data…" }).click();
      await page.getByRole("alertdialog").getByRole("button", { name: "Continue…" }).click();
      await expect(page.getByLabel("Confirmation phrase")).toBeVisible();
    },
  },
  {
    name: "status",
    height: 1400,
    show: async (page) => {
      await open(page, "?view=status");
      await expect(page.locator("dt", { hasText: "Frames today" }).locator("+ dd")).toHaveText(/\d/);
      await expect(page.getByText(/GB used/)).toBeVisible();
    },
  },
  {
    name: "settings",
    show: async (page) => {
      await open(page, "?view=settings");
      await expect(page.getByText(/Installed\. Starts at login/)).toBeVisible();
    },
  },
  {
    name: "command-palette",
    show: async (page) => {
      await open(page, "?palette");
      await page.getByRole("combobox", { name: "Search or run a command" }).fill("plan");
      await expect(page.getByRole("listbox", { name: "Commands and results" }).locator("mark").first()).toBeVisible();
    },
  },
  {
    name: "shortcuts",
    show: async (page) => {
      await open(page);
      await page.keyboard.press("?");
      await expect(page.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeVisible();
    },
  },
];

/** A fixed clock: 6:30 pm on 10 December 2026 in the configured time zone. */
export const FIXED_NOW = new Date("2026-12-10T18:30:00-08:00");
