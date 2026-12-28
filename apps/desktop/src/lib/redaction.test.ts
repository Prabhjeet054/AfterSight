import { resolve } from "node:path";
import { readFileSync } from "node:fs";
import { expect, test } from "vitest";

import { describeRedaction, splitRedactions } from "./redaction";

test("redaction markers split out of text, everything else is kept", () => {
  expect(splitRedactions("key [REDACTED:APIKEY] and [REDACTED:EMAIL]")).toEqual([
    { text: "key " },
    { kind: "APIKEY" },
    { text: " and " },
    { kind: "EMAIL" },
  ]);
  expect(splitRedactions("")).toEqual([{ text: "" }]);
  // Not markers: lower case, too long, unclosed.
  for (const text of ["[REDACTED:apikey]", `[REDACTED:${"A".repeat(30)}]`, "[REDACTED:EMAIL"]) {
    expect(splitRedactions(text)).toEqual([{ text }]);
  }
});

test("every kind the scrubber emits has an explanation; unknown kinds still get one", () => {
  for (const kind of ["PASSWORD", "APIKEY", "JWT", "PRIVATEKEY", "CREDITCARD", "IBAN", "EMAIL", "PHONE", "SSN", "OTPCODE", "OTP", "HIGHENTROPY", "AWSKEY", "GCPKEY", "GITHUBTOKEN", "SLACKTOKEN", "STRIPEKEY", "OPENAIKEY", "ANTHROPICKEY", "BEARER", "CONNECTIONSTRING", "SEEDPHRASE", "NUMBER"]) {
    const { label, detail } = describeRedaction(kind);
    expect(label).not.toBe(kind.toLowerCase());
    expect(detail).toContain("removed on this Mac");
  }
  expect(describeRedaction("NEWKIND").label).toBe("newkind");
});

test("the explained kinds match the scrubber's labels", () => {
  const labels = readFileSync(resolve("../../crates/aftersight-scrub/src/label.rs"), "utf8");
  const emitted = [...labels.matchAll(/=> "([A-Z]+)"/g)].map((match) => match[1] ?? "");
  expect(emitted.length).toBeGreaterThan(10);
  for (const kind of emitted) {
    expect({ kind, known: describeRedaction(kind).label !== kind.toLowerCase() }).toEqual({ kind, known: true });
  }
});

test("outbound-only kinds say they were removed from what was sent, not from storage", () => {
  for (const kind of ["ADDRESS", "NATIONALID", "IP", "INTERNALHOST", "USERPATH", "BLOCKED"]) {
    const { detail } = describeRedaction(kind);
    expect(detail).toContain("sent to the cloud provider");
    expect(detail).not.toContain("before anything was saved");
  }
});
