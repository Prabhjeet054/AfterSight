// Phase 0 search page. Extra fields from a later daemon are ignored.
// This file is the pinned client the Phase 1 contract stays compatible with.

export interface Phase0Hit {
  frame_id: number;
  ts: number;
  app: string;
  window_title: string | null;
  snippet: string;
  rank: number;
}

export interface Phase0Page {
  untrusted: boolean;
  hits: Phase0Hit[];
  next: string | null;
}

/** Reads the Phase 0 fields. `mode`, `degraded`, and `transcripts` are not required. */
export function readPhase0Search(body: unknown): Phase0Page {
  if (typeof body !== "object" || body === null) {
    throw new TypeError("search page is not an object");
  }
  const page = body as Record<string, unknown>;
  if (page["untrusted"] !== true) {
    throw new TypeError("search page is not untrusted data");
  }
  if (!Array.isArray(page["hits"])) {
    throw new TypeError("search page has no hits");
  }
  const hits = page["hits"].map((hit) => {
    if (typeof hit !== "object" || hit === null) {
      throw new TypeError("search hit is not an object");
    }
    const row = hit as Record<string, unknown>;
    if (typeof row["frame_id"] !== "number" || typeof row["ts"] !== "number") {
      throw new TypeError("search hit is missing frame_id or ts");
    }
    if (typeof row["app"] !== "string" || typeof row["snippet"] !== "string") {
      throw new TypeError("search hit is missing app or snippet");
    }
    if (typeof row["rank"] !== "number") {
      throw new TypeError("search hit is missing rank");
    }
    const title = row["window_title"];
    if (title !== null && typeof title !== "string") {
      throw new TypeError("search hit window_title is not a string");
    }
    return {
      frame_id: row["frame_id"],
      ts: row["ts"],
      app: row["app"],
      window_title: title,
      snippet: row["snippet"],
      rank: row["rank"],
    };
  });
  const next = page["next"];
  if (next !== null && typeof next !== "string") {
    throw new TypeError("search page next is not a string");
  }
  return { untrusted: true, hits, next };
}
