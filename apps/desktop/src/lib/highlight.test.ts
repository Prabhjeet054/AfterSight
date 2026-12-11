import { expect, test } from "vitest";

import { highlight, queryTerms } from "./highlight";

test("query terms drop FTS syntax and operators", () => {
  expect(queryTerms('"quarterly plan" AND invoice* NOT (draft) col:x')).toEqual([
    "quarterly",
    "plan",
    "invoice",
    "draft",
    "col",
    "x",
  ]);
  expect(queryTerms("   ")).toEqual([]);
  expect(queryTerms("a ".repeat(40)).length).toBe(1);
});

test("highlighting is case-insensitive, keeps every character, and prefers longer terms", () => {
  const text = "Invoice 2291: the INVOICES are due.";
  const segments = highlight(text, ["invoice", "invoices"]);
  expect(segments.map((segment) => segment.text).join("")).toBe(text);
  expect(segments.filter((segment) => segment.hit).map((segment) => segment.text)).toEqual(["Invoice", "INVOICES"]);
});

test("regex characters in terms are literal and markup stays text", () => {
  const text = '<img src=x onerror="a(1)"> costs $5.00 (approx)';
  const segments = highlight(text, ["$5.00", "(approx)", "<img"]);
  expect(segments.map((segment) => segment.text).join("")).toBe(text);
  expect(segments.filter((segment) => segment.hit).map((segment) => segment.text)).toEqual(["<img", "$5.00", "(approx)"]);
  expect(highlight("abc", [])).toEqual([{ text: "abc", hit: false }]);
});
