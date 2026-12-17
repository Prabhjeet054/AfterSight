import assert from "node:assert/strict";
import test from "node:test";

import { readPhase0Search } from "./search.ts";

test("a Phase 0 client reads a hybrid search page", () => {
  const body = {
    untrusted: true,
    hits: [
      {
        frame_id: 7,
        ts: 1_700_000_000_000,
        app: "Notes",
        window_title: null,
        snippet: "alpha plan",
        rank: 0.5,
        source: "frame",
        matched_by: ["keyword"],
      },
    ],
    next: null,
    mode: "hybrid",
    degraded: "semantic_unavailable",
  };
  const page = readPhase0Search(body);
  assert.equal(page.untrusted, true);
  assert.equal(page.hits[0]?.frame_id, 7);
  assert.equal(page.hits[0]?.app, "Notes");
  assert.equal(page.hits[0]?.window_title, null);
  assert.equal(page.hits[0]?.snippet, "alpha plan");
  assert.equal(page.hits[0]?.rank, 0.5);
  assert.equal(page.next, null);
  assert.equal("transcripts" in body, false);
});
