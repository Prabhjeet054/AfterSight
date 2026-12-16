// The frame viewer's development-only box overlay (ADR 0028).

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";

import { ipc } from "../lib/ipc";
import { BoxOverlay } from "./FrameViewer";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

test("boxes load only when asked and are placed by their normalized coordinates", async () => {
  const frameBoxes = vi.spyOn(ipc, "frameBoxes").mockResolvedValue({
    untrusted: true,
    frame_id: 7,
    boxes: [
      { x: 0.1, y: 0.2, w: 0.3, h: 0.05, text: "Invoices", redacted: false },
      { x: 0.25, y: 0.5, w: 0.5, h: 0.25, text: "[REDACTED:STRIPEKEY]", redacted: true },
    ],
  });
  render(<BoxOverlay id={7} />);
  expect(frameBoxes).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Show boxes" }));
  const overlay = await screen.findByTestId("box-overlay");
  expect(frameBoxes).toHaveBeenCalledWith(7);
  const drawn = Array.from(overlay.children) as HTMLElement[];
  await waitFor(() => {
    expect(drawn.length).toBe(2);
  });
  expect(drawn[1]?.style.left).toBe("25%");
  expect(drawn[1]?.style.height).toBe("25%");
  expect(drawn[1]?.className).toContain("border-red-500");
  expect(overlay.textContent).toBe("");
});
