// ⌘K: jump anywhere, run an action, or open a frame by searching.

import * as Dialog from "@radix-ui/react-dialog";
import { useEffect, useMemo, useState, type KeyboardEvent } from "react";

import { formatTime, shortcutLabel } from "../lib/format";
import { queryTerms } from "../lib/highlight";
import { ipc, type SearchHit } from "../lib/ipc";
import { useDebounced } from "../lib/useDebounced";
import { describe, useApp, VIEWS } from "../store";
import { SEARCH_DEBOUNCE_MS, Highlighted } from "./SearchScreen";
import { Kbd } from "./ui";

interface Item {
  readonly id: string;
  readonly label: string;
  readonly hint?: string;
  readonly hit?: SearchHit;
  readonly run: () => void;
}

export function CommandPalette() {
  const open = useApp((state) => state.paletteOpen);
  const setPalette = useApp((state) => state.setPalette);
  return (
    <Dialog.Root open={open} onOpenChange={setPalette}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        {open && <PaletteBody />}
      </Dialog.Portal>
    </Dialog.Root>
  );
}

function PaletteBody() {
  const setView = useApp((state) => state.setView);
  const setQuery = useApp((state) => state.setQuery);
  const setAsk = useApp((state) => state.setAsk);
  const openFrame = useApp((state) => state.openFrame);
  const askForget = useApp((state) => state.askForget);
  const setPalette = useApp((state) => state.setPalette);
  const setHelp = useApp((state) => state.setHelp);
  const setStatus = useApp((state) => state.setStatus);
  const setError = useApp((state) => state.setError);
  const paused = useApp((state) => state.status?.paused === true);
  const [text, setText] = useState("");
  const [active, setActive] = useState(0);
  const [found, setFound] = useState<{ readonly q: string; readonly hits: readonly SearchHit[] }>({
    q: "",
    hits: [],
  });
  const q = useDebounced(text.trim(), SEARCH_DEBOUNCE_MS);

  useEffect(() => {
    if (q.length < 2) {
      return;
    }
    let live = true;
    ipc
      .search({ q, limit: 8 })
      .then((page) => {
        if (live) {
          setFound({ q, hits: page.hits });
        }
      })
      .catch(() => {
        if (live) {
          setFound({ q, hits: [] });
        }
      });
    return () => {
      live = false;
    };
  }, [q]);

  const control = (action: () => Promise<unknown>) => () => {
    setPalette(false);
    action()
      .then(() => ipc.status())
      .then(setStatus)
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  };

  const items = useMemo<readonly Item[]>(() => {
    const actions: Item[] = [
      ...VIEWS.map((view) => ({
        id: `go-${view.id}`,
        label: `Go to ${view.label}`,
        hint: `⌘${view.key}`,
        run: () => {
          setView(view.id);
        },
      })),
      paused
        ? { id: "resume", label: "Resume recording", run: control(ipc.resume) }
        : { id: "pause-15", label: "Pause for 15 minutes", run: control(() => ipc.pause(15)) },
      ...(paused ? [] : [{ id: "pause-60", label: "Pause for 1 hour", run: control(() => ipc.pause(60)) }]),
      ...[5, 15, 60].map((minutes) => ({
        id: `forget-${minutes}`,
        label: `Forget the last ${minutes} minutes…`,
        run: () => {
          setPalette(false);
          askForget(minutes);
        },
      })),
      {
        id: "help",
        label: "Keyboard shortcuts",
        hint: "?",
        run: () => {
          setPalette(false);
          setHelp(true);
        },
      },
      {
        id: "ask",
        label: "Ask…",
        hint: "Chat",
        run: () => {
          setAsk("");
        },
      },
    ];
    const words = queryTerms(text);
    const matching = actions.filter((item) =>
      words.every((word) => item.label.toLowerCase().includes(word)),
    );
    const trimmed = text.trim();
    const searchAll: Item[] =
      trimmed === ""
        ? []
        : [
            {
              id: "search-all",
              label: `Search for “${trimmed}”`,
              hint: "Search",
              run: () => {
                setQuery(trimmed);
                setView("search");
              },
            },
            {
              id: "ask-typed",
              label: `Ask “${trimmed}”`,
              hint: "Chat",
              run: () => {
                setAsk(trimmed);
              },
            },
          ];
    const hits: Item[] =
      found.q === q && q.length >= 2
        ? found.hits.map((hit) => ({
            id: `hit-${hit.frame_id}`,
            label: hit.snippet,
            hit,
            run: () => {
              openFrame(hit.frame_id);
            },
          }))
        : [];
    return [...matching, ...searchAll, ...hits];
    // control() closes over stable store actions only.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [text, found, q, paused, setView, setQuery, setAsk, openFrame, askForget, setPalette, setHelp]);

  const current = Math.min(active, Math.max(0, items.length - 1));
  const terms = useMemo(() => queryTerms(q), [q]);

  const onKey = (event: KeyboardEvent) => {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      setActive((current + 1) % Math.max(1, items.length));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      setActive((current - 1 + items.length) % Math.max(1, items.length));
    } else if (event.key === "Enter") {
      event.preventDefault();
      items[current]?.run();
    }
  };

  const activeItem = items[current];

  return (
    <Dialog.Content
      aria-describedby={undefined}
      className="fixed z-50 left-1/2 top-[12vh] flex max-h-[70vh] w-[38rem] max-w-[calc(100vw-2rem)] -translate-x-1/2 flex-col overflow-hidden rounded-xl border border-line-strong bg-surface shadow-overlay"
    >
      <Dialog.Title className="sr-only">Command palette</Dialog.Title>
      <input
        role="combobox"
        aria-label="Search or run a command"
        aria-expanded
        aria-controls="palette-list"
        aria-activedescendant={activeItem === undefined ? undefined : `palette-${activeItem.id}`}
        aria-autocomplete="list"
        value={text}
        placeholder="Search your history or type a command…"
        autoComplete="off"
        spellCheck={false}
        onChange={(event) => {
          setText(event.target.value);
          setActive(0);
        }}
        onKeyDown={onKey}
        className="border-b border-line bg-transparent px-4 py-3 text-base text-fg placeholder:text-faint focus:outline-none"
      />
      <ul id="palette-list" role="listbox" aria-label="Commands and results" className="overflow-y-auto p-1">
        {items.map((item, index) => (
          <li
            key={item.id}
            id={`palette-${item.id}`}
            role="option"
            aria-selected={index === current}
            onMouseMove={() => {
              if (index !== current) {
                setActive(index);
              }
            }}
            onClick={item.run}
            className={`flex cursor-pointer items-center gap-3 rounded-md px-3 py-2 text-sm ${index === current ? "bg-raised text-fg" : "text-fg-soft"}`}
          >
            {item.hit === undefined ? (
              <>
                <span className="flex-1">{item.label}</span>
                {item.hint !== undefined && <span className="text-xs text-faint">{item.hint}</span>}
              </>
            ) : (
              <span className="flex min-w-0 flex-1 flex-col">
                <span className="truncate text-xs text-muted">
                  {item.hit.app} · {formatTime(item.hit.ts)}
                </span>
                <span className="truncate">
                  <Highlighted text={item.hit.snippet} terms={terms} />
                </span>
              </span>
            )}
          </li>
        ))}
        {items.length === 0 && <li className="px-3 py-2 text-sm text-muted">No matches.</li>}
      </ul>
      <p className="border-t border-line px-4 py-2 text-xs text-faint">
        <Kbd>↑</Kbd> <Kbd>↓</Kbd> move · <Kbd>Enter</Kbd> run · <Kbd>Esc</Kbd> close
      </p>
    </Dialog.Content>
  );
}

export const SHORTCUTS: readonly (readonly [string, string])[] = [
  ["⌘K", "Command palette: search and actions"],
  ["⌘1 … ⌘7", "Timeline, Search, Privacy, Status, Settings, Meetings, Ask"],
  ["/", "Search"],
  ["?", "This list"],
  ["← →", "Previous / next frame (timeline and frame viewer)"],
  ["⇧← ⇧→", "One minute back / forward on the timeline"],
  ["PgUp PgDn", "15 minutes back / forward on the timeline"],
  ["↑ ↓", "Move through search results"],
  ["Enter", "Open the selected frame"],
  ["Esc", "Close a dialog"],
];

export function HelpDialog() {
  const open = useApp((state) => state.helpOpen);
  const setHelp = useApp((state) => state.setHelp);
  const pause = useApp((state) => state.settings?.pause_shortcut ?? "");
  const rows: readonly (readonly [string, string])[] =
    pause === "" ? SHORTCUTS : [...SHORTCUTS, [shortcutLabel(pause), "Pause or resume recording from any app"]];
  return (
    <Dialog.Root open={open} onOpenChange={setHelp}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <Dialog.Content
          aria-describedby={undefined}
          className="fixed z-50 left-1/2 top-1/2 w-[30rem] max-w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay"
        >
          <Dialog.Title className="mb-3 text-[20px] font-bold leading-tight text-fg">Keyboard shortcuts</Dialog.Title>
          <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
            {rows.map(([keys, what]) => (
              <div key={keys} className="contents">
                <dt>
                  <Kbd>{keys}</Kbd>
                </dt>
                <dd className="text-fg-soft">{what}</dd>
              </div>
            ))}
          </dl>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
