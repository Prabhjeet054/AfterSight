// Phase 1 audio screens the a11y scan and the screenshots visit.

import { expect, open } from "./fixtures";
import type { Screen } from "./screens";

export const PHASE1_SCREENS: readonly Screen[] = [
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
    name: "meetings",
    height: 900,
    show: async (page) => {
      await open(page, "?view=meetings");
      await expect(page.getByRole("button", { name: /Launch sync/ })).toBeVisible();
      await expect(page.getByText("In progress", { exact: true })).toBeVisible();
    },
  },
  {
    name: "meeting",
    height: 1600,
    show: async (page) => {
      await open(page, "?view=meetings&meetingId=1");
      await expect(page.getByRole("list", { name: "Transcript" })).toBeVisible();
      await expect(page.getByLabel("Meeting audio")).toBeVisible();
    },
  },
  {
    name: "meeting-hostile",
    height: 1100,
    show: async (page) => {
      await open(page, "?view=meetings&meetingId=2");
      await expect(page.getByRole("heading", { level: 1 })).toContainText("onerror");
    },
  },
  {
    name: "forget-meeting",
    height: 1100,
    show: async (page) => {
      await open(page, "?view=meetings&meetingId=1");
      await page.getByRole("button", { name: "Forget this meeting" }).click();
      await expect(page.getByRole("button", { name: "Delete this meeting" })).toBeVisible();
    },
  },
  {
    name: "timeline-audio",
    show: async (page) => {
      await open(page);
      await expect(page.getByRole("button", { name: /Launch sync/ })).toBeVisible();
    },
  },
  {
    name: "settings-audio",
    height: 1600,
    show: async (page) => {
      await open(page, "?view=settings&audio=US-CA");
      await expect(page.getByText("Consent history")).toBeVisible();
      await expect(page.getByText(/Audio is on\./)).toBeVisible();
    },
  },
];
