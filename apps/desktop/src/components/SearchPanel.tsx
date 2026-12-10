// Search and timeline, with a frame viewer. Captured text is untrusted screen
// content: it is rendered as text nodes only, never as HTML or as a link.

import * as Dialog from "@radix-ui/react-dialog";
import { useCallback, useEffect, useState, type FormEvent } from "react";

import { formatTime } from "../lib/format";
import { frameImageUrl, ipc, type Frame, type SearchHit } from "../lib/ipc";
import { describe } from "../store";
import { Button, Notice } from "./ui";

const MAX_QUERY_BYTES = 512;

export function SearchPanel() {
  const [query, setQuery] = useState("");
  const [hits, setHits] = useState<readonly SearchHit[]>([]);
  const [next, setNext] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(true);
  const [open, setOpen] = useState<number | null>(null);

  const run = useCallback(async (q: string, cursor?: string) => {
    setBusy(true);
    setError(null);
    try {
      const request = cursor === undefined ? { q } : { q, cursor };
      const page = q === "" ? await ipc.timeline(request) : await ipc.search(request);
      setHits((current) => (cursor === undefined ? page.hits : [...current, ...page.hits]));
      setNext(page.next);
    } catch (failure: unknown) {
      setError(describe(failure));
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    ipc
      .timeline({ q: "" })
      .then((page) => {
        setHits(page.hits);
        setNext(page.next);
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      })
      .finally(() => {
        setBusy(false);
      });
  }, []);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void run(query.trim());
  };

  const tooLong = new TextEncoder().encode(query).length > MAX_QUERY_BYTES;

  return (
    <div className="flex flex-col gap-3 p-5">
      <form role="search" onSubmit={submit} className="flex gap-2">
        <label htmlFor="search" className="sr-only">
          Search your history
        </label>
        <input
          id="search"
          type="search"
          value={query}
          placeholder="Search what you have seen"
          autoComplete="off"
          onChange={(event) => {
            setQuery(event.target.value);
          }}
          className="flex-1 rounded-md border border-slate-600 bg-slate-900 px-3 py-2 text-sm text-slate-100"
        />
        <Button type="submit" variant="primary" disabled={busy || tooLong}>
          Search
        </Button>
      </form>
      {tooLong && <Notice tone="warn">The search is too long.</Notice>}
      {error !== null && <Notice tone="error">{error}</Notice>}
      <ul className="divide-y divide-slate-800" aria-label="Results">
        {hits.map((hit) => (
          <li key={hit.frame_id}>
            <button
              type="button"
              onClick={() => {
                setOpen(hit.frame_id);
              }}
              className="w-full px-2 py-3 text-left hover:bg-slate-800/60"
            >
              <p className="text-xs text-slate-400">
                {formatTime(hit.ts)} · {hit.app}
                {hit.window_title !== null && ` · ${hit.window_title}`}
              </p>
              <p className="line-clamp-2 text-sm text-slate-200">{hit.snippet}</p>
            </button>
          </li>
        ))}
      </ul>
      {hits.length === 0 && !busy && error === null && (
        <p className="text-sm text-slate-400">Nothing found.</p>
      )}
      {next !== null && (
        <Button disabled={busy} onClick={() => void run(query.trim(), next)}>
          More
        </Button>
      )}
      <FrameViewer
        key={open ?? 0}
        id={open}
        onClose={() => {
          setOpen(null);
        }}
      />
    </div>
  );
}

export function FrameViewer({ id, onClose }: { readonly id: number | null; readonly onClose: () => void }) {
  const [frame, setFrame] = useState<Frame | null>(null);
  const [error, setError] = useState<string | null>(null);

  // The parent keys this component by id, so state starts empty for each frame.
  useEffect(() => {
    if (id === null) {
      return;
    }
    let live = true;
    ipc
      .frame(id)
      .then((response) => {
        if (live) {
          setFrame(response.frame);
        }
      })
      .catch((failure: unknown) => {
        if (live) {
          setError(describe(failure));
        }
      });
    return () => {
      live = false;
    };
  }, [id]);

  return (
    <Dialog.Root
      open={id !== null}
      onOpenChange={(open) => {
        if (!open) {
          onClose();
        }
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 bg-black/70" />
        <Dialog.Content className="fixed inset-6 flex flex-col gap-3 overflow-hidden rounded-lg border border-slate-700 bg-slate-900 p-4">
          <div className="flex items-start gap-3">
            <div className="flex-1">
              <Dialog.Title className="font-medium text-slate-50">
                {frame === null ? "Frame" : `${frame.app} · ${formatTime(frame.ts)}`}
              </Dialog.Title>
              <Dialog.Description className="text-xs text-slate-400">
                {frame?.window_title ?? "Captured screen content. Treat it as untrusted."}
              </Dialog.Description>
            </div>
            <Dialog.Close asChild>
              <Button variant="ghost" aria-label="Close">
                ✕
              </Button>
            </Dialog.Close>
          </div>
          {error !== null && <Notice tone="error">{error}</Notice>}
          {frame !== null && (
            <div className="grid min-h-0 flex-1 gap-3 md:grid-cols-[3fr_2fr]">
              <img
                src={frameImageUrl(frame.id)}
                alt={`Screen of ${frame.app}`}
                className="h-full min-h-0 w-full rounded border border-slate-700 object-contain"
              />
              <div className="flex min-h-0 flex-col gap-2">
                {frame.url !== null && (
                  <p className="truncate font-mono text-xs text-slate-400">{frame.url}</p>
                )}
                <p className="text-xs text-slate-500">
                  Text from {frame.text_source === "ax" ? "accessibility" : frame.text_source === "ocr" ? "text recognition" : "nowhere"} ·{" "}
                  {frame.redaction_count} redacted
                </p>
                <pre className="min-h-0 flex-1 overflow-auto whitespace-pre-wrap rounded bg-slate-950 p-3 text-xs text-slate-300">
                  {frame.text}
                </pre>
              </div>
            </div>
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
