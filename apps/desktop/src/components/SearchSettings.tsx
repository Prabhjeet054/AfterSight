// Settings > Search: meaning search, the embed model, the vector cap, and a rebuild.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import { useCallback, useEffect, useState } from "react";

import { CommandError, ipc, type SearchSettingsView } from "../lib/ipc";
import { formatCount } from "../lib/status";
import { describe } from "../store";
import { Button, Notice } from "./ui";

export function SearchSettings() {
  const [view, setView] = useState<SearchSettingsView | null>(null);
  const [enabled, setEnabled] = useState(true);
  const [embed, setEmbed] = useState("default");
  const [cap, setCap] = useState("2000000");
  const [error, setError] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<null | "weaken" | "rebuild">(null);
  const [note, setNote] = useState<string | null>(null);

  const apply = useCallback((next: SearchSettingsView) => {
    setView(next);
    setEnabled(next.semantic_enabled);
    setEmbed(next.embed_model);
    setCap(String(next.max_vectors));
  }, []);

  const load = useCallback(() => {
    ipc
      .searchSettings()
      .then(apply)
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  }, [apply]);

  useEffect(() => {
    load();
  }, [load]);

  const save = (confirmWeaken: boolean) => {
    const max = Number(cap);
    if (!Number.isSafeInteger(max)) {
      setError("The vector cap is a whole number.");
      return;
    }
    setError(null);
    ipc
      .updateSearchSettings({
        semantic_enabled: enabled,
        embed_model: embed.trim(),
        max_vectors: max,
        confirm_weaken: confirmWeaken,
      })
      .then((next) => {
        apply(next);
        setConfirm(null);
        setNote("Saved.");
      })
      .catch((failure: unknown) => {
        if (failure instanceof CommandError && failure.code === "needs_confirmation") {
          setConfirm("weaken");
          return;
        }
        setError(describe(failure));
      });
  };

  const index = view?.index ?? null;
  const ratio = index !== null && index.total > 0 ? Math.min(1, index.indexed / index.total) : 0;
  const progress =
    index === null ? "Index progress is unavailable." : `${formatCount(index.indexed)} of ${formatCount(index.total)} chunks indexed`;

  return (
    <div className="flex flex-col gap-3">
      {error !== null && <Notice tone="error">{error}</Notice>}
      {note !== null && <p role="status" className="text-sm text-muted">{note}</p>}
      <label className="flex items-center gap-2 text-sm text-fg">
        <input
          type="checkbox"
          checked={enabled}
          onChange={(event) => {
            setEnabled(event.target.checked);
          }}
        />
        Search by meaning
      </label>
      <label className="flex flex-col gap-1 text-xs text-muted">
        Embed model
        <input
          value={embed}
          onChange={(event) => {
            setEmbed(event.target.value);
          }}
          className="rounded-md border border-line-strong bg-surface px-2 py-1.5 text-sm text-fg"
        />
      </label>
      <label className="flex flex-col gap-1 text-xs text-muted">
        Vector cap
        <input
          inputMode="numeric"
          value={cap}
          onChange={(event) => {
            setCap(event.target.value);
          }}
          className="rounded-md border border-line-strong bg-surface px-2 py-1.5 text-sm text-fg"
        />
      </label>
      <div>
        <p className="text-sm text-fg">{progress}</p>
        {index !== null && (
          <div
            role="progressbar"
            aria-label="Index progress"
            aria-valuemin={0}
            aria-valuemax={index.total}
            aria-valuenow={index.indexed}
            aria-valuetext={progress}
            className="mt-2 h-2 w-full overflow-hidden rounded-full bg-raised"
          >
            <div className="h-full rounded-full bg-accent" style={{ width: `${(ratio * 100).toFixed(1)}%` }} />
          </div>
        )}
        {index !== null && (
          <p className="mt-1 text-xs text-muted">{`Cap ${formatCount(index.max_vectors)} vectors`}</p>
        )}
      </div>
      <div className="flex gap-2">
        <Button
          variant="primary"
          onClick={() => {
            save(false);
          }}
        >
          Save search settings
        </Button>
        <Button
          onClick={() => {
            setConfirm("rebuild");
          }}
        >
          Rebuild index
        </Button>
      </div>
      <AlertDialog.Root
        open={confirm !== null}
        onOpenChange={(open) => {
          if (!open) {
            setConfirm(null);
          }
        }}
      >
        <AlertDialog.Portal>
          <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
          <AlertDialog.Content className="fixed left-1/2 top-1/2 z-50 w-[28rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
            <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">
              {confirm === "rebuild" ? "Rebuild the semantic index?" : "Keep more derived data?"}
            </AlertDialog.Title>
            <AlertDialog.Description className="text-sm text-fg-soft">
              {confirm === "rebuild"
                ? "The current vectors are dropped and built again on this Mac. Keyword search keeps working while that runs."
                : "Turning meaning search on, or raising the vector cap, keeps more derived data from what you have captured."}
            </AlertDialog.Description>
            <div className="flex justify-end gap-2">
              <AlertDialog.Cancel asChild>
                <Button>Cancel</Button>
              </AlertDialog.Cancel>
              <Button
                variant="primary"
                onClick={() => {
                  if (confirm === "rebuild") {
                    ipc
                      .rebuildIndex()
                      .then((done) => {
                        setConfirm(null);
                        setNote(
                          done.rebuilding
                            ? `Rebuilding. ${formatCount(done.chunks_removed)} chunks were cleared.`
                            : "The index was cleared.",
                        );
                        load();
                      })
                      .catch((failure: unknown) => {
                        setConfirm(null);
                        setError(describe(failure));
                      });
                    return;
                  }
                  save(true);
                }}
              >
                {confirm === "rebuild" ? "Rebuild index" : "Confirm"}
              </Button>
            </div>
          </AlertDialog.Content>
        </AlertDialog.Portal>
      </AlertDialog.Root>
    </div>
  );
}
