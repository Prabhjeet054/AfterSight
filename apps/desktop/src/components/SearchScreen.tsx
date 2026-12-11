// Full-text search with app and date filters. Typing searches after 250 ms of
// quiet; ↑/↓ move through results and Enter opens the frame. Snippets are
// untrusted captured text: matches are wrapped in <mark> as text nodes.

import { useVirtualizer } from "@tanstack/react-virtual";
import { useEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";

import { formatTime } from "../lib/format";
import { highlight, queryTerms } from "../lib/highlight";
import { describeRedaction, splitRedactions } from "../lib/redaction";
import { ipc, type AppCount, type SearchHit, type SearchRequest } from "../lib/ipc";
import { dayBounds } from "../lib/timeline";
import { useDebounced } from "../lib/useDebounced";
import { describe, useApp } from "../store";
import { Kbd, Notice, inputClass } from "./ui";

export const SEARCH_DEBOUNCE_MS = 250;
const MAX_QUERY_BYTES = 512;
const ROW_HEIGHT = 84;

/** Text with the query's terms marked and redaction markers as small chips. */
export function Highlighted({ text, terms }: { readonly text: string; readonly terms: readonly string[] }) {
  const parts = useMemo(
    () =>
      splitRedactions(text).map((part) =>
        "kind" in part ? { kind: part.kind } : { segments: highlight(part.text, terms) },
      ),
    [text, terms],
  );
  return (
    <>
      {parts.map((part, index) => {
        if ("kind" in part) {
          const { label, detail } = describeRedaction(part.kind);
          return (
            <span
              key={index}
              title={detail}
              className="mx-0.5 rounded border border-warn/50 bg-warn-tint px-1 text-[11px] text-warn-fg"
            >
              {`redacted: ${label}`}
            </span>
          );
        }
        return part.segments.map((segment, at) =>
          segment.hit ? (
            <mark key={`${index}-${at}`}>{segment.text}</mark>
          ) : (
            <span key={`${index}-${at}`}>{segment.text}</span>
          ),
        );
      })}
    </>
  );
}

interface Results {
  readonly key: string;
  readonly hits: readonly SearchHit[];
  readonly next: string | null;
  readonly error: string | null;
}

const NO_RESULTS: Results = { key: "", hits: [], next: null, error: null };

interface Filters {
  readonly q: string;
  readonly app: string;
  readonly from: string;
  readonly to: string;
}

function toRequest(filters: Filters): SearchRequest | string {
  const request: { q: string; app?: string; from?: number; to?: number; limit: number } = {
    q: filters.q,
    limit: 50,
  };
  if (filters.app !== "") {
    request.app = filters.app;
  }
  if (filters.from !== "") {
    request.from = dayBounds(new Date(`${filters.from}T00:00`).getTime()).from;
  }
  if (filters.to !== "") {
    request.to = dayBounds(new Date(`${filters.to}T00:00`).getTime()).to;
  }
  if (request.from !== undefined && request.to !== undefined && request.from > request.to) {
    return "The start date is after the end date.";
  }
  if (new TextEncoder().encode(filters.q).length > MAX_QUERY_BYTES) {
    return "The search is too long.";
  }
  return request;
}

export function SearchScreen() {
  const query = useApp((state) => state.query);
  const setQuery = useApp((state) => state.setQuery);
  const openFrame = useApp((state) => state.openFrame);
  const dataVersion = useApp((state) => state.dataVersion);
  const [app, setApp] = useState("");
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [apps, setApps] = useState<readonly AppCount[]>([]);
  const [active, setActive] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const paging = useRef<string | null>(null);

  const key = JSON.stringify([query.trim(), app, from, to]);
  const settled = useDebounced(key, SEARCH_DEBOUNCE_MS);
  const filters = useMemo<Filters>(() => {
    const [q = "", a = "", f = "", t = ""] = JSON.parse(settled) as string[];
    return { q, app: a, from: f, to: t };
  }, [settled]);
  const request = useMemo(() => toRequest(filters), [filters]);
  const terms = useMemo(() => queryTerms(filters.q), [filters.q]);

  // Results remember which search they answer, so "loading" is derived and a
  // late answer to an older search is dropped.
  const resultKey = `${settled}#${dataVersion}`;
  const [results, setResults] = useState<Results>(NO_RESULTS);
  const loading = typeof request !== "string" && results.key !== resultKey;
  const { hits, next, error } = results;

  useEffect(() => {
    ipc
      .apps()
      .then((list) => {
        setApps(list.apps);
      })
      .catch(() => {
        // The filter still works without the list; it just shows "All apps".
      });
  }, []);

  useEffect(() => {
    if (typeof request === "string") {
      return;
    }
    let live = true;
    // An empty query lists recent frames, still filtered by app and date.
    const run = request.q === "" ? ipc.timeline(request) : ipc.search(request);
    run
      .then((page) => {
        if (live) {
          setResults({ key: resultKey, hits: page.hits, next: page.next, error: null });
          setActive(0);
          listRef.current?.scrollTo({ top: 0 });
        }
      })
      .catch((failure: unknown) => {
        if (live) {
          setResults({ key: resultKey, hits: [], next: null, error: describe(failure) });
        }
      });
    return () => {
      live = false;
    };
  }, [request, resultKey]);

  // TanStack Virtual is not React-Compiler safe; see TimelineScreen.
  // eslint-disable-next-line react-hooks/incompatible-library
  const virtualizer = useVirtualizer({
    count: hits.length,
    getScrollElement: () => listRef.current,
    estimateSize: () => ROW_HEIGHT,
    overscan: 6,
  });
  const items = virtualizer.getVirtualItems();
  const lastVisible = items.at(-1)?.index ?? 0;

  // Load the next page as the end of the list comes into view.
  useEffect(() => {
    const cursor = results.next;
    if (
      typeof request === "string" ||
      cursor === null ||
      loading ||
      lastVisible < results.hits.length - 5 ||
      paging.current === cursor
    ) {
      return;
    }
    paging.current = cursor;
    const owner = results.key;
    const page = { ...request, cursor };
    const run = request.q === "" ? ipc.timeline(page) : ipc.search(page);
    run
      .then((more) => {
        setResults((current) =>
          current.key === owner && current.next === cursor
            ? { ...current, hits: [...current.hits, ...more.hits], next: more.next }
            : current,
        );
      })
      .catch((failure: unknown) => {
        setResults((current) =>
          current.key === owner ? { ...current, next: null, error: describe(failure) } : current,
        );
      });
  }, [lastVisible, results, loading, request]);

  const move = (to: number) => {
    const clamped = Math.max(0, Math.min(hits.length - 1, to));
    setActive(clamped);
    virtualizer.scrollToIndex(clamped);
  };

  const onKey = (event: KeyboardEvent) => {
    if (hits.length === 0) {
      return;
    }
    const pageRows = Math.max(1, Math.floor((listRef.current?.clientHeight ?? 400) / ROW_HEIGHT));
    const keys: Record<string, () => void> = {
      ArrowDown: () => {
        move(active + 1);
      },
      ArrowUp: () => {
        move(active - 1);
      },
      PageDown: () => {
        move(active + pageRows);
      },
      PageUp: () => {
        move(active - pageRows);
      },
      Enter: () => {
        const hit = hits[active];
        if (hit !== undefined) {
          openFrame(hit.frame_id);
        }
      },
    };
    const action = keys[event.key];
    if (action !== undefined) {
      event.preventDefault();
      action();
    }
  };

  const activeHit = hits[active];

  return (
    <div className="flex h-full min-h-0 flex-col gap-3 p-5">
      <h1 className="sr-only">Search</h1>
      <div role="search" className="flex flex-wrap items-end gap-2">
        <div className="flex min-w-64 flex-1 flex-col gap-1">
          <label htmlFor="search-input" className="text-xs text-muted">
            Search what you have seen
          </label>
          <input
            id="search-input"
            ref={inputRef}
            type="search"
            role="combobox"
            aria-expanded={hits.length > 0}
            aria-controls="search-results"
            aria-activedescendant={activeHit === undefined ? undefined : `hit-${activeHit.frame_id}`}
            aria-autocomplete="list"
            autoFocus
            value={query}
            placeholder="Words, names, error messages…"
            autoComplete="off"
            spellCheck={false}
            onChange={(event) => {
              setQuery(event.target.value);
            }}
            onKeyDown={onKey}
            className={`${inputClass} w-full`}
          />
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="search-app" className="text-xs text-muted">
            App
          </label>
          <select
            id="search-app"
            value={app}
            onChange={(event) => {
              setApp(event.target.value);
            }}
            className={inputClass}
          >
            <option value="">All apps</option>
            {apps.map((entry) => (
              <option key={entry.bundle_id} value={entry.bundle_id}>
                {entry.name}
              </option>
            ))}
          </select>
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="search-from" className="text-xs text-muted">
            From
          </label>
          <input
            id="search-from"
            type="date"
            value={from}
            onChange={(event) => {
              setFrom(event.target.value);
            }}
            className={inputClass}
          />
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="search-to" className="text-xs text-muted">
            To
          </label>
          <input
            id="search-to"
            type="date"
            value={to}
            onChange={(event) => {
              setTo(event.target.value);
            }}
            className={inputClass}
          />
        </div>
      </div>
      {typeof request === "string" && <Notice tone="warn">{request}</Notice>}
      {error !== null && <Notice tone="error">{error}</Notice>}
      <p role="status" aria-live="polite" className="text-xs text-muted">
        {loading
          ? "Searching…"
          : filters.q === ""
            ? `${hits.length.toLocaleString()} recent frames${next === null ? "" : "+"}`
            : `${hits.length.toLocaleString()}${next === null ? "" : "+"} results`}
        <span className="ml-3 text-faint">
          <Kbd>↑</Kbd> <Kbd>↓</Kbd> move · <Kbd>Enter</Kbd> open
        </span>
      </p>
      <div
        id="search-results"
        ref={listRef}
        role="listbox"
        aria-label="Results"
        tabIndex={-1}
        onKeyDown={onKey}
        className="min-h-0 flex-1 overflow-y-auto rounded-lg border border-line"
      >
        <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
          {items.map((item) => {
            const hit = hits[item.index];
            if (hit === undefined) {
              return null;
            }
            const selected = item.index === active;
            return (
              <div
                key={hit.frame_id}
                id={`hit-${hit.frame_id}`}
                role="option"
                aria-selected={selected}
                onClick={() => {
                  setActive(item.index);
                  openFrame(hit.frame_id);
                }}
                onMouseMove={() => {
                  if (!selected) {
                    setActive(item.index);
                  }
                }}
                className={`absolute left-0 top-0 flex w-full cursor-pointer flex-col gap-1 border-b border-line px-3 py-2 ${selected ? "bg-raised" : ""}`}
                style={{ height: item.size, transform: `translateY(${item.start}px)` }}
              >
                <p className="truncate text-xs text-muted">
                  <span className="font-medium text-fg-soft">{hit.app}</span> · {formatTime(hit.ts)}
                  {hit.window_title !== null && (
                    <>
                      {" · "}
                      <Highlighted text={hit.window_title} terms={terms} />
                    </>
                  )}
                </p>
                <p className="line-clamp-2 text-sm text-fg">
                  <Highlighted text={hit.snippet} terms={terms} />
                </p>
              </div>
            );
          })}
        </div>
        {!loading && hits.length === 0 && error === null && typeof request !== "string" && (
          <p className="p-4 text-sm text-muted">
            {filters.q === "" ? "Nothing captured yet for these filters." : "Nothing found."}
          </p>
        )}
      </div>
    </div>
  );
}
