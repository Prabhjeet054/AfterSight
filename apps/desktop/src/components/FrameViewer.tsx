// One frame: the full image, its scrubbed text, and where it came from.
// Everything here is captured screen content and therefore untrusted: it is
// rendered as React text nodes only, never as HTML, and URLs are not links.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import * as Dialog from "@radix-ui/react-dialog";
import * as Tooltip from "@radix-ui/react-tooltip";
import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type RefObject } from "react";

import { formatTime } from "../lib/format";
import { frameImageUrl, ipc, type DayFrame, type Frame, type TextBox } from "../lib/ipc";
import { describeRedaction, splitRedactions } from "../lib/redaction";
import { dayBounds, minuteRange } from "../lib/timeline";
import { describe, useApp } from "../store";
import { ChevronIcon, CloseIcon } from "./icons";
import { Button, Kbd, Notice } from "./ui";

const EMPTY: readonly DayFrame[] = [];

/**
 * Development builds only (ADR 0028): outlines the stored text boxes over the
 * image, red where the box was painted over. Production builds drop it
 * through `import.meta.env.DEV`, and the command refuses in a release build.
 */
export function BoxOverlay({ id }: { readonly id: number }) {
  const [shown, setShown] = useState(false);
  const [boxes, setBoxes] = useState<readonly TextBox[] | null>(null);
  useEffect(() => {
    if (!shown) {
      return;
    }
    let live = true;
    ipc
      .frameBoxes(id)
      .then((response) => {
        if (live) {
          setBoxes(response.boxes);
        }
      })
      .catch(() => {
        if (live) {
          setBoxes([]);
        }
      });
    return () => {
      live = false;
    };
  }, [id, shown]);
  return (
    <>
      <button
        type="button"
        onClick={() => {
          setShown((value) => !value);
        }}
        className="absolute right-1 top-1 rounded bg-surface/80 px-1.5 py-0.5 text-[10px] text-muted"
      >
        {shown ? "Hide boxes" : "Show boxes"}
      </button>
      {shown && boxes !== null && (
        <div aria-hidden="true" data-testid="box-overlay" className="pointer-events-none absolute inset-0">
          {boxes.map((box, index) => (
            <div
              key={index}
              className={box.redacted ? "absolute border-2 border-red-500" : "absolute border border-sky-400/70"}
              style={{
                left: `${box.x * 100}%`,
                top: `${box.y * 100}%`,
                width: `${box.w * 100}%`,
                height: `${box.h * 100}%`,
              }}
            />
          ))}
        </div>
      )}
    </>
  );
}

export function FrameViewer() {
  const id = useApp((state) => state.frameId);
  const openFrame = useApp((state) => state.openFrame);
  // The viewer opens from the scrubber, the filmstrip, search, or the palette,
  // never from a Radix Trigger, so Radix has nowhere to return focus. Remember
  // what had focus when it opened and go back there when it closes.
  const returnFocusRef = useRef<HTMLElement | null>(null);
  return (
    <Dialog.Root
      open={id !== null}
      onOpenChange={(open) => {
        if (!open) {
          openFrame(null);
        }
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        {id !== null && <FrameBody key={id} id={id} returnFocusRef={returnFocusRef} />}
      </Dialog.Portal>
    </Dialog.Root>
  );
}

function FrameBody({
  id,
  returnFocusRef,
}: {
  readonly id: number;
  readonly returnFocusRef: RefObject<HTMLElement | null>;
}) {
  const openFrame = useApp((state) => state.openFrame);
  const ensureDay = useApp((state) => state.ensureDay);
  const historyChanged = useApp((state) => state.historyChanged);
  const [frame, setFrame] = useState<Frame | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [imageFailed, setImageFailed] = useState(false);
  const [copied, setCopied] = useState<string | null>(null);
  const [forgetOpen, setForgetOpen] = useState(false);
  const [forgetError, setForgetError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let live = true;
    ipc
      .frame(id)
      .then((response) => {
        if (live) {
          setFrame(response.frame);
          const day = dayBounds(response.frame.ts);
          ensureDay(day.from, day.to);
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
  }, [id, ensureDay]);

  // Prev/next are chronological, from the day index of this frame's day.
  const dayStart = frame === null ? null : dayBounds(frame.ts).from;
  const day = useApp((state) => (dayStart === null ? undefined : state.days[dayStart]));
  const frames = day?.state === "ready" ? day.index.frames : EMPTY;
  const position = useMemo(() => frames.findIndex((entry) => entry.id === id), [frames, id]);
  const prev = position > 0 ? frames[position - 1] : undefined;
  const next = position >= 0 ? frames[position + 1] : undefined;

  const parts = useMemo(() => splitRedactions(frame?.text ?? ""), [frame]);

  const copy = async () => {
    if (frame === null) {
      return;
    }
    try {
      await navigator.clipboard.writeText(frame.text);
      setCopied("Text copied.");
    } catch {
      setCopied("The text could not be copied. Select it and press ⌘C.");
    }
  };

  const forget = async () => {
    if (frame === null) {
      return;
    }
    setBusy(true);
    setForgetError(null);
    try {
      const range = minuteRange(frame.ts);
      await ipc.forgetRange(range.from, range.to);
      setForgetOpen(false);
      historyChanged();
      openFrame(null);
    } catch (failure: unknown) {
      setForgetError(describe(failure));
    } finally {
      setBusy(false);
    }
  };

  const onKey = (event: KeyboardEvent) => {
    const target = event.target as HTMLElement;
    if (target.closest("input, textarea, [data-selectable]") !== null || event.metaKey || event.ctrlKey) {
      return;
    }
    if (event.key === "ArrowLeft" && prev !== undefined) {
      event.preventDefault();
      openFrame(prev.id);
    } else if (event.key === "ArrowRight" && next !== undefined) {
      event.preventDefault();
      openFrame(next.id);
    }
  };

  const minute = frame === null ? null : minuteRange(frame.ts);

  return (
    <Dialog.Content
      onOpenAutoFocus={() => {
        // Content remounts for every frame; only the first open records.
        const active = document.activeElement;
        if (returnFocusRef.current === null && active instanceof HTMLElement && active !== document.body) {
          returnFocusRef.current = active;
        }
      }}
      onCloseAutoFocus={(event) => {
        event.preventDefault();
        if (useApp.getState().frameId !== null) {
          return;
        }
        const target = returnFocusRef.current;
        returnFocusRef.current = null;
        if (target?.isConnected === true) {
          target.focus();
        }
      }}
      onKeyDown={onKey}
      aria-describedby="frame-meta"
      className="fixed z-50 inset-4 flex flex-col gap-3 overflow-hidden rounded-lg border border-line-strong bg-surface p-4 shadow-overlay focus:outline-none"
    >
      <header className="flex flex-wrap items-start gap-3">
        <div className="min-w-0 flex-1">
          <Dialog.Title className="truncate font-medium text-fg">
            {frame === null ? "Frame" : `${frame.app} · ${formatTime(frame.ts)}`}
          </Dialog.Title>
          <p id="frame-meta" className="truncate text-xs text-muted">
            Captured screen content. It is shown as plain text and is never run or followed.
          </p>
        </div>
        <div className="flex items-center gap-1">
          <Button
            variant="ghost"
            disabled={prev === undefined}
            onClick={() => {
              if (prev !== undefined) {
                openFrame(prev.id);
              }
            }}
            title="Previous frame (←)"
          >
            <ChevronIcon direction="left" />
            Previous frame
          </Button>
          <Button
            variant="ghost"
            disabled={next === undefined}
            onClick={() => {
              if (next !== undefined) {
                openFrame(next.id);
              }
            }}
            title="Next frame (→)"
          >
            Next frame
            <ChevronIcon direction="right" />
          </Button>
          <Button disabled={frame === null} onClick={() => void copy()}>
            Copy text
          </Button>
          <Button
            variant="danger"
            disabled={frame === null}
            onClick={() => {
              setForgetError(null);
              setForgetOpen(true);
            }}
          >
            Forget this minute
          </Button>
          <Dialog.Close asChild>
            <Button variant="ghost" aria-label="Close" className="w-8 px-0">
              <CloseIcon />
            </Button>
          </Dialog.Close>
        </div>
      </header>
      <p role="status" aria-live="polite" className="sr-only">
        {copied}
      </p>
      {copied !== null && <p className="text-xs text-muted">{copied}</p>}
      {error !== null && <Notice tone="error">{error}</Notice>}
      {frame !== null && (
        <div className="grid min-h-0 flex-1 gap-4 lg:grid-cols-[minmax(0,3fr)_minmax(18rem,2fr)]">
          <div className="flex min-h-0 items-center justify-center rounded border border-line bg-canvas">
            {imageFailed ? (
              <p className="p-6 text-sm text-muted">The image is not available.</p>
            ) : (
              <div className="relative max-h-full max-w-full">
                <img
                  src={frameImageUrl(frame.id)}
                  alt={`Screen of ${frame.app} at ${formatTime(frame.ts)}`}
                  onError={() => {
                    setImageFailed(true);
                  }}
                  className="block max-h-full max-w-full object-contain"
                />
                {import.meta.env.DEV && <BoxOverlay id={frame.id} />}
              </div>
            )}
          </div>
          <aside aria-label="Frame details" className="flex min-h-0 flex-col gap-3">
            <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 text-xs">
              <dt className="text-muted">App</dt>
              <dd className="truncate text-fg" title={frame.bundle_id}>
                {frame.app} <span className="text-faint">({frame.bundle_id})</span>
              </dd>
              <dt className="text-muted">Window</dt>
              <dd className="truncate text-fg">{frame.window_title ?? "—"}</dd>
              <dt className="text-muted">URL</dt>
              <dd className="truncate font-mono text-fg" data-selectable>
                {frame.url ?? "—"}
              </dd>
              <dt className="text-muted">Time</dt>
              <dd className="text-fg">{new Date(frame.ts).toLocaleString()}</dd>
              <dt className="text-muted">Text</dt>
              <dd className="text-fg">
                {frame.text_source === "ax"
                  ? "From accessibility"
                  : frame.text_source === "ocr"
                    ? "From text recognition"
                    : "None"}
                {" · "}
                {frame.redaction_count === 1 ? "1 item redacted" : `${frame.redaction_count} items redacted`}
              </dd>
            </dl>
            <div
              data-selectable
              tabIndex={0}
              aria-label="Captured text"
              className="min-h-0 flex-1 overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-canvas p-3 font-mono text-xs leading-relaxed text-fg-soft"
            >
              {frame.text === "" ? (
                <span className="text-faint">No text was captured.</span>
              ) : (
                <Tooltip.Provider delayDuration={150}>
                  {parts.map((part, index) =>
                    "kind" in part ? (
                      <RedactionChip key={index} kind={part.kind} />
                    ) : (
                      <span key={index}>{part.text}</span>
                    ),
                  )}
                </Tooltip.Provider>
              )}
            </div>
            <p className="text-xs text-faint">
              <Kbd>←</Kbd> <Kbd>→</Kbd> previous and next frame · <Kbd>Esc</Kbd> close
            </p>
          </aside>
        </div>
      )}
      <AlertDialog.Root open={forgetOpen} onOpenChange={setForgetOpen}>
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-[60] bg-scrim" />
          <AlertDialog.Content className="fixed z-[60] left-1/2 top-1/2 w-[26rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
            <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">Forget this minute?</AlertDialog.Title>
            <AlertDialog.Description className="text-sm text-fg-soft">
              Every frame captured from{" "}
              {minute === null ? "" : new Date(minute.from).toLocaleTimeString()} to{" "}
              {minute === null ? "" : new Date(minute.to).toLocaleTimeString()} is deleted from this Mac,
              including this one. This cannot be undone.
            </AlertDialog.Description>
            {forgetError !== null && <Notice tone="error">{forgetError}</Notice>}
            <div className="flex justify-end gap-2">
              <AlertDialog.Cancel asChild>
                <Button>Cancel</Button>
              </AlertDialog.Cancel>
              <Button variant="danger" disabled={busy} onClick={() => void forget()}>
                {busy ? "Deleting…" : "Forget"}
              </Button>
            </div>
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </Dialog.Content>
  );
}

/** A "[REDACTED:KIND]" marker as a chip; hover or focus explains it. */
export function RedactionChip({ kind }: { readonly kind: string }) {
  const { label, detail } = describeRedaction(kind);
  return (
    <Tooltip.Root>
      <Tooltip.Trigger asChild>
        <button
          type="button"
          aria-label={`Redacted ${label}. ${detail}`}
          className="mx-0.5 inline-flex items-center rounded border border-warn/50 bg-warn-tint px-1 font-sans text-[11px] font-medium text-warn-fg align-baseline focus-visible:outline-2 focus-visible:outline-accent"
        >
          {`redacted: ${label}`}
        </button>
      </Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content
          side="top"
          sideOffset={4}
          className="z-[70] max-w-xs rounded-md border border-line-strong bg-raised px-3 py-2 text-xs text-fg shadow-overlay"
        >
          <p className="font-medium">{label}</p>
          <p className="mt-1 text-fg-soft">{detail}</p>
          <Tooltip.Arrow className="fill-raised" />
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  );
}
