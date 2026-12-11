// Search-term highlighting. Captured text is untrusted, so this returns plain
// segments that components render as text nodes (`<mark>` around matches);
// no HTML string is ever built.

/** Words of a full-text query worth highlighting, lower-cased and distinct. */
export function queryTerms(query: string): readonly string[] {
  const words = query
    .toLowerCase()
    // FTS syntax: quotes, grouping, prefix stars, column filters, NEAR(…).
    .replace(/["()*^:{}]/g, " ")
    .split(/\s+/u)
    .filter((word) => word.length > 0 && !["and", "or", "not", "near"].includes(word));
  return [...new Set(words)].slice(0, 16);
}

export interface Segment {
  readonly text: string;
  readonly hit: boolean;
}

function escape(term: string): string {
  return term.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/**
 * Splits `text` into runs that match one of `terms` (case-insensitive) and
 * runs that do not. Longer terms win where two overlap.
 */
export function highlight(text: string, terms: readonly string[]): readonly Segment[] {
  if (terms.length === 0 || text.length === 0) {
    return [{ text, hit: false }];
  }
  const sorted = [...terms].sort((a, b) => b.length - a.length).map(escape);
  const pattern = new RegExp(`(${sorted.join("|")})`, "giu");
  const segments: Segment[] = [];
  let last = 0;
  for (const match of text.matchAll(pattern)) {
    const start = match.index;
    if (start > last) {
      segments.push({ text: text.slice(last, start), hit: false });
    }
    segments.push({ text: match[0], hit: true });
    last = start + match[0].length;
  }
  if (last < text.length) {
    segments.push({ text: text.slice(last), hit: false });
  }
  return segments;
}
