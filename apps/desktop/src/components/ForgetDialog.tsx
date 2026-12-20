// Confirmation before deleting recent history. Opened from the header or the
// tray's "Forget last 15 min".

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import { useState } from "react";

import { ipc } from "../lib/ipc";
import { describe, useApp } from "../store";
import { Button, Notice } from "./ui";

export function ForgetDialog() {
  const minutes = useApp((state) => state.forgetMinutes);
  const askForget = useApp((state) => state.askForget);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  const close = (open: boolean) => {
    if (!open) {
      askForget(null);
      setResult(null);
      setFailed(false);
    }
  };

  const forget = async () => {
    if (minutes === null) {
      return;
    }
    setBusy(true);
    try {
      const { frames_removed } = await ipc.forgetLast(minutes);
      setFailed(false);
      setResult(
        frames_removed === 1 ? "1 frame was deleted." : `${frames_removed} frames were deleted.`,
      );
    } catch (error: unknown) {
      setFailed(true);
      setResult(describe(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <AlertDialog.Root open={minutes !== null} onOpenChange={close}>
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <AlertDialog.Content className="fixed z-50 left-1/2 top-1/2 w-[26rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
          <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">
            Forget the last {minutes ?? 15} minutes?
          </AlertDialog.Title>
          <AlertDialog.Description className="text-sm text-fg-soft">
            Every frame, screenshot, and piece of text captured in that time is deleted from this
            Mac. This cannot be undone.
          </AlertDialog.Description>
          {result !== null && <Notice tone={failed ? "error" : "ok"}>{result}</Notice>}
          <div className="flex justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button>{result === null ? "Cancel" : "Close"}</Button>
            </AlertDialog.Cancel>
            {result === null && (
              <Button variant="danger" disabled={busy} onClick={() => void forget()}>
                {busy ? "Deleting…" : "Forget"}
              </Button>
            )}
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}
