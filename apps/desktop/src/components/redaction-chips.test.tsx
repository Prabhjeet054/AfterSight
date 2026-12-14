// "[REDACTED:KIND]" markers: chips in the frame viewer and in search snippets.

import * as Tooltip from "@radix-ui/react-tooltip";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, test } from "vitest";

import { RedactionChip } from "./FrameViewer";
import { Highlighted } from "./SearchScreen";

afterEach(cleanup);

test("a chip names the kind and explains it, to sight and to screen readers", async () => {
  render(
    <Tooltip.Provider delayDuration={0}>
      <RedactionChip kind="APIKEY" />
    </Tooltip.Provider>,
  );
  const chip = screen.getByRole("button", { name: /^Redacted API key\./ });
  expect(chip.textContent).toBe("redacted: API key");
  expect(chip.getAttribute("aria-label")).toContain("removed on this Mac before anything was saved");
  fireEvent.focus(chip);
  const tip = await screen.findByRole("tooltip");
  expect(tip.textContent).toContain("A key for a web service.");
});

test("unknown kinds still render as a chip, never as the raw marker", () => {
  render(
    <Tooltip.Provider>
      <RedactionChip kind="FUTUREKIND" />
    </Tooltip.Provider>,
  );
  expect(screen.getByRole("button").textContent).toBe("redacted: futurekind");
});

test("snippets mark search terms and turn markers into chips, all as text", () => {
  const { container } = render(
    <p>
      <Highlighted
        text={'Owner: [REDACTED:EMAIL] · Plan <b>bold</b> [REDACTED:OTPCODE] plan'}
        terms={["plan"]}
      />
    </p>,
  );
  expect([...container.querySelectorAll("mark")].map((mark) => mark.textContent)).toEqual(["Plan", "plan"]);
  const chips = [...container.querySelectorAll("span[title]")];
  expect(chips.map((chip) => chip.textContent)).toEqual(["redacted: Email address", "redacted: One-time code"]);
  expect(chips[0]?.getAttribute("title")).toContain("An email address.");
  expect(container.querySelector("b")).toBeNull();
  expect(container.textContent).toContain("<b>bold</b>");
  expect(container.textContent).not.toContain("[REDACTED:");
});
