// Ask: local chat over captured history. The answer streams, citations open the
// frame or the meeting moment, and deleting a session removes it from this Mac.

import * as AlertDialog from "@radix-ui/react-alert-dialog";
import { useCallback, useEffect, useRef, useState } from "react";

import { formatTime } from "../lib/format";
import {
  ipc,
  onEvent,
  type ChatCitation,
  type ChatMessage,
  type ChatSessionDetail,
  type ChatSessionSummary,
  type ChatStreamUpdate,
} from "../lib/ipc";
import { describe, useApp } from "../store";
import { AnswerText } from "./AnswerText";
import { Button, Notice } from "./ui";

interface LiveAnswer {
  readonly text: string;
  readonly citations: readonly ChatCitation[];
}

const EMPTY: LiveAnswer = { text: "", citations: [] };

export function AskScreen() {
  const pending = useApp((state) => state.askQuestion);
  const openFrame = useApp((state) => state.openFrame);
  const openMeetingAt = useApp((state) => state.openMeetingAt);
  const [sessions, setSessions] = useState<readonly ChatSessionSummary[]>([]);
  const [openId, setOpenId] = useState<number | null>(null);
  const [model, setModel] = useState<string | null>(null);
  const [saved, setSaved] = useState<readonly ChatMessage[]>([]);
  const [draft, setDraft] = useState("");
  const [live, setLive] = useState<LiveAnswer | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [confirmAll, setConfirmAll] = useState(false);
  const [confirmOne, setConfirmOne] = useState(false);
  const sending = useRef(false);
  const openIdRef = useRef<number | null>(null);
  useEffect(() => {
    openIdRef.current = openId;
  }, [openId]);

  const refresh = useCallback(() => {
    ipc
      .listChatSessions()
      .then((page) => {
        setSessions(page.sessions);
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  const show = (detail: ChatSessionDetail) => {
    setOpenId(detail.session.id);
    setModel(detail.session.model);
    setSaved(detail.messages);
    setLive(null);
  };

  const send = useCallback(
    (question: string, sessionId: number | null) => {
      const trimmed = question.trim();
      if (trimmed === "" || sending.current) {
        return;
      }
      sending.current = true;
      setError(null);
      setDraft("");
      setLive(EMPTY);
      const offset = -new Date().getTimezoneOffset();
      const stop = onEvent("chat-stream", (payload) => {
        const update = payload as ChatStreamUpdate;
        setLive((current) => {
          const base = current ?? EMPTY;
          if (update.event === "token") {
            return { ...base, text: base.text + update.text };
          }
          const citation: ChatCitation = {
            id: update.id,
            kind: update.kind,
            source_id: update.source_id,
            ...(update.ts === undefined || update.ts === null ? {} : { ts: update.ts }),
          };
          return { ...base, citations: [...base.citations, citation] };
        });
      });
      ipc
        .askChat({
          ...(sessionId === null ? {} : { session_id: sessionId }),
          question: trimmed,
          utc_offset_minutes: offset,
        })
        .then((answer) => {
          setModel(answer.model);
          setLive(null);
          setOpenId(answer.session_id);
          return ipc.openChatSession(answer.session_id);
        })
        .then((detail) => {
          show(detail);
          refresh();
        })
        .catch((failure: unknown) => {
          setLive(null);
          setError(describe(failure));
        })
        .finally(() => {
          sending.current = false;
          void stop.then((unsubscribe) => {
            unsubscribe();
          });
        });
    },
    [refresh],
  );

  useEffect(() => {
    if (pending === null || pending.trim() === "") {
      return;
    }
    useApp.setState({ askQuestion: null });
    send(pending, openIdRef.current);
  }, [pending, send]);

  const openCitation = (citation: ChatCitation) => {
    if (citation.kind === "frame") {
      openFrame(citation.source_id);
      return;
    }
    const at = citation.ts;
    if (at === undefined) {
      return;
    }
    const day = 24 * 3_600_000;
    ipc
      .listMeetings(at - day, at + day)
      .then((page) => {
        const meeting = page.meetings.find(
          (item) => item.started_at <= at && (item.ended_at === null || item.ended_at >= at),
        );
        if (meeting !== undefined) {
          openMeetingAt(meeting.id, at);
        }
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  };

  const hasAnswer = saved.some((message) => message.role === "assistant");

  return (
    <div className="flex h-full min-h-0">
      <aside className="flex w-64 shrink-0 flex-col gap-2 border-r border-line p-3">
        <h1 className="text-[26px] leading-tight text-fg">Ask</h1>
        <Button
          onClick={() => {
            setOpenId(null);
            setModel(null);
            setSaved([]);
            setLive(null);
          }}
        >
          New question
        </Button>
        <ul aria-label="Chat sessions" className="flex min-h-0 flex-1 flex-col gap-1 overflow-y-auto">
          {sessions.map((session) => (
            <li key={session.id}>
              <button
                type="button"
                aria-current={session.id === openId ? "true" : undefined}
                onClick={() => {
                  ipc
                    .openChatSession(session.id)
                    .then(show)
                    .catch((failure: unknown) => {
                      setError(describe(failure));
                    });
                }}
                className={`w-full rounded-md px-2 py-1.5 text-left text-sm focus-visible:outline-2 focus-visible:outline-accent ${
                  session.id === openId ? "bg-raised text-fg" : "text-fg-soft hover:bg-raised"
                }`}
              >
                <span className="block truncate">{session.title ?? "New chat"}</span>
                <span className="text-xs text-muted">{formatTime(session.created_at)}</span>
              </button>
            </li>
          ))}
        </ul>
        {openId !== null && (
          <Button
            variant="ghost"
            onClick={() => {
              setConfirmOne(true);
            }}
          >
            Delete session
          </Button>
        )}
        <Button
          variant="danger"
          onClick={() => {
            setConfirmAll(true);
          }}
        >
          Delete all chat history
        </Button>
      </aside>
      <section className="flex min-w-0 flex-1 flex-col gap-3 p-5" aria-label="Conversation">
        {error !== null && <Notice tone="error">{error}</Notice>}
        <div className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto">
          {saved.map((message) => (
            <article key={message.id} className="flex flex-col gap-2">
              {message.role === "user" ? (
                <p className="text-sm font-medium text-fg">{message.text ?? ""}</p>
              ) : message.withheld ? (
                <p className="text-sm text-muted">This answer used history this view cannot show.</p>
              ) : (
                <AnswerText text={message.text ?? ""} />
              )}
              {message.grounded === false && (
                <span className="w-fit rounded-full bg-warn-tint px-2 py-0.5 text-xs font-medium text-warn-fg">
                  not grounded
                </span>
              )}
              <Citations citations={message.citations} onCite={openCitation} />
            </article>
          ))}
          {live !== null && (
            <article className="flex flex-col gap-2">
              <AnswerText text={live.text === "" ? "…" : live.text} />
              <Citations citations={live.citations} onCite={openCitation} />
            </article>
          )}
        </div>
        {hasAnswer && live === null && model !== null && (
          <p className="text-xs text-muted">{`Answered by ${model} on this Mac, nothing left your device`}</p>
        )}
        <form
          className="flex items-end gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            send(draft, openId);
          }}
        >
          <label className="flex min-w-0 flex-1 flex-col gap-1 text-xs text-muted">
            Question
            <textarea
              value={draft}
              rows={2}
              onChange={(event) => {
                setDraft(event.target.value);
              }}
              className="rounded-md border border-line-strong bg-surface px-2 py-1.5 text-sm text-fg"
            />
          </label>
          {live === null ? (
            <Button type="submit" variant="primary">
              Ask
            </Button>
          ) : (
            <Button
              variant="danger"
              onClick={() => {
                void ipc.cancelAsk();
              }}
            >
              Stop
            </Button>
          )}
        </form>
      </section>
      <Confirm
        open={confirmOne}
        title="Delete this chat?"
        body="The questions and answers in this session are deleted from this Mac."
        action="Delete session"
        onOpenChange={setConfirmOne}
        onConfirm={() => {
          if (openId === null) {
            return;
          }
          ipc
            .deleteChatSession(openId)
            .then(() => {
              setConfirmOne(false);
              setOpenId(null);
              setModel(null);
              setSaved([]);
              setLive(null);
              refresh();
            })
            .catch((failure: unknown) => {
              setError(describe(failure));
            });
        }}
      />
      <Confirm
        open={confirmAll}
        title="Delete all chat history?"
        body="Every question and answer is deleted from this Mac. Captured frames and transcripts stay."
        action="Delete all chat history"
        onOpenChange={setConfirmAll}
        onConfirm={() => {
          ipc
            .deleteChatHistory()
            .then(() => {
              setConfirmAll(false);
              setSessions([]);
              setSaved([]);
              setOpenId(null);
              setModel(null);
              setLive(null);
            })
            .catch((failure: unknown) => {
              setError(describe(failure));
            });
        }}
      />
    </div>
  );
}

function Confirm({
  open,
  title,
  body,
  action,
  onOpenChange,
  onConfirm,
}: {
  readonly open: boolean;
  readonly title: string;
  readonly body: string;
  readonly action: string;
  readonly onOpenChange: (open: boolean) => void;
  readonly onConfirm: () => void;
}) {
  return (
    <AlertDialog.Root open={open} onOpenChange={onOpenChange}>
      <AlertDialog.Portal>
        <AlertDialog.Overlay className="fixed inset-0 z-40 bg-scrim" />
        <AlertDialog.Content className="fixed left-1/2 top-1/2 z-50 w-[26rem] -translate-x-1/2 -translate-y-1/2 space-y-3 rounded-lg border border-line-strong bg-surface p-6 shadow-overlay">
          <AlertDialog.Title className="text-[20px] font-bold leading-tight text-fg">{title}</AlertDialog.Title>
          <AlertDialog.Description className="text-sm text-fg-soft">{body}</AlertDialog.Description>
          <div className="flex justify-end gap-2">
            <AlertDialog.Cancel asChild>
              <Button>Cancel</Button>
            </AlertDialog.Cancel>
            <Button variant="danger" onClick={onConfirm}>
              {action}
            </Button>
          </div>
        </AlertDialog.Content>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}

function Citations({
  citations,
  onCite,
}: {
  readonly citations: readonly ChatCitation[];
  readonly onCite: (citation: ChatCitation) => void;
}) {
  if (citations.length === 0) {
    return null;
  }
  return (
    <ul aria-label="Citations" className="flex flex-wrap gap-1">
      {citations.map((citation) => (
        <li key={`${citation.kind}-${citation.id}`}>
          <button
            type="button"
            onClick={() => {
              onCite(citation);
            }}
            className="rounded-full border border-line px-2 py-0.5 text-xs text-fg-soft hover:bg-raised focus-visible:outline-2 focus-visible:outline-accent"
          >
            {citation.kind === "transcript" ? `Transcript ${citation.id}` : `Frame ${citation.id}`}
          </button>
        </li>
      ))}
    </ul>
  );
}
