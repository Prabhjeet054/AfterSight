// Meetings: a date-grouped list and one meeting's transcript, audio, and frames.
//
// Transcript text is rendered as text. Audio plays through aftersight-audio://,
// which the Rust side decrypts. The window never fetches that URL itself.

import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from "react";

import { formatTime } from "../lib/format";
import {
  audioChunkUrl,
  frameImageUrl,
  ipc,
  type DayFrame,
  type MeetingSummary,
  type MeetingTurn,
  type MeetingView,
  type SpeakerCard,
} from "../lib/ipc";
import { describe, useApp } from "../store";
import { Button, Notice } from "./ui";

const DAY = 86_400_000;

function appLabel(bundle: string | null): string {
  if (bundle === null || bundle === "") {
    return "App";
  }
  const parts = bundle.split(".").filter((piece) => piece.length > 0);
  const last = parts.at(-1) ?? bundle;
  const part = last.length <= 3 ? (parts.at(-2) ?? last) : last;
  return part.charAt(0).toUpperCase() + part.slice(1);
}

function durationLabel(meeting: MeetingSummary): string {
  if (meeting.ended_at === null) {
    return "In progress";
  }
  const minutes = Math.max(1, Math.round((meeting.ended_at - meeting.started_at) / 60_000));
  if (minutes < 60) {
    return `${minutes} min`;
  }
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest === 0 ? `${hours} h` : `${hours} h ${rest} min`;
}

function dateKey(ms: number): string {
  const date = new Date(ms);
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${date.getFullYear()}-${month}-${day}`;
}

function speakerCount(turns: readonly MeetingTurn[]): number {
  return new Set(turns.map((turn) => turn.speaker_id).filter((id) => id !== null)).size;
}

function labelError(label: string): string | null {
  const trimmed = label.trim();
  const length = Array.from(trimmed).length;
  if (length < 1 || length > 64) {
    return "Use 1 to 64 characters.";
  }
  if (Array.from(trimmed).some((character) => character.charCodeAt(0) < 32 || character.charCodeAt(0) === 127)) {
    return "The name cannot contain control characters.";
  }
  return null;
}

function transcriptText(turns: readonly MeetingTurn[]): string {
  return turns
    .map((turn) => `${turn.speaker_label} ${formatTime(turn.start_ts)}\n${turn.text}`)
    .join("\n\n");
}

/** The turn whose time contains the playhead, for turns that share a chunk. */
export function highlightedTurn(
  turns: readonly MeetingTurn[],
  chunk: number,
  currentTime: number,
): number | null {
  const group = turns.filter((turn) => turn.chunk === chunk);
  const first = group[0];
  if (first === undefined) {
    return null;
  }
  const origin = Math.min(...group.map((turn) => turn.start_ts));
  const at = origin + currentTime * 1000;
  const hit = group.find((turn) => at >= turn.start_ts && at < turn.end_ts) ?? group.at(-1);
  return hit?.id ?? null;
}

export function MeetingsScreen() {
  const meetingId = useApp((state) => state.meetingId);
  const openMeeting = useApp((state) => state.openMeeting);
  const [meetings, setMeetings] = useState<readonly MeetingSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [app, setApp] = useState("");
  const [day, setDay] = useState("");

  const load = useCallback(() => {
    const to = Date.now() + DAY;
    ipc
      .listMeetings(to - 30 * DAY, to)
      .then((page) => {
        setMeetings(page.meetings);
        setError(null);
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  if (meetingId !== null) {
    return (
      <MeetingDetail
        id={meetingId}
        onBack={() => {
          openMeeting(null);
          load();
        }}
      />
    );
  }

  const apps = [...new Set((meetings ?? []).map((meeting) => meeting.app_bundle_id).filter((id) => id !== null))];
  const shown = (meetings ?? []).filter((meeting) => {
    if (app !== "" && meeting.app_bundle_id !== app) {
      return false;
    }
    return day === "" || dateKey(meeting.started_at) === day;
  });
  const groups = new Map<string, MeetingSummary[]>();
  for (const meeting of shown) {
    const key = new Date(meeting.started_at).toLocaleDateString(undefined, {
      weekday: "long",
      month: "long",
      day: "numeric",
    });
    groups.set(key, [...(groups.get(key) ?? []), meeting]);
  }

  return (
    <div className="flex h-full min-h-0 flex-col gap-5 overflow-y-auto px-6 pb-8 pt-5">
      <h1 className="text-[26px] leading-tight text-fg">Meetings</h1>
      <div className="flex flex-wrap gap-3">
        <label className="flex flex-col gap-1 text-sm">
          <span className="font-medium text-fg">App</span>
          <select
            aria-label="Filter by app"
            value={app}
            onChange={(event) => {
              setApp(event.target.value);
            }}
            className="rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg"
          >
            <option value="">All apps</option>
            {apps.map((id) => (
              <option key={id} value={id}>
                {appLabel(id)}
              </option>
            ))}
          </select>
        </label>
        <label className="flex flex-col gap-1 text-sm">
          <span className="font-medium text-fg">Date</span>
          <input
            type="date"
            aria-label="Filter by date"
            value={day}
            onChange={(event) => {
              setDay(event.target.value);
            }}
            className="rounded-md border border-line-strong bg-surface px-3 py-1.5 text-sm text-fg"
          />
        </label>
      </div>
      {error !== null && <Notice tone="error">{error}</Notice>}
      {meetings === null && error === null && <p className="text-sm text-muted">Loading meetings…</p>}
      {meetings !== null && shown.length === 0 && <p className="text-sm text-muted">No meetings in this view.</p>}
      {[...groups].map(([label, rows]) => (
        <section key={label} className="flex flex-col gap-2">
          <h2 className="text-[15px] font-bold text-fg">{label}</h2>
          <ul className="flex flex-col gap-2">
            {rows.map((meeting) => (
              <li key={meeting.id}>
                <button
                  type="button"
                  onClick={() => {
                    openMeeting(meeting.id);
                  }}
                  className="flex w-full items-center gap-3 rounded-lg border border-line bg-surface px-3 py-2 text-left hover:bg-raised focus-visible:outline-2 focus-visible:outline-accent"
                >
                  <span
                    aria-hidden="true"
                    className="flex h-8 w-8 shrink-0 items-center justify-center rounded-md bg-accent/15 text-sm font-medium text-fg"
                  >
                    {appLabel(meeting.app_bundle_id).charAt(0)}
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-sm font-medium text-fg">
                      {meeting.title === null || meeting.title === "" ? "Untitled meeting" : meeting.title}
                    </span>
                    <span className="block text-xs text-muted">
                      {appLabel(meeting.app_bundle_id)} · {formatTime(meeting.started_at)} · {durationLabel(meeting)} ·{" "}
                      {meeting.transcripts} segments
                    </span>
                  </span>
                  {meeting.ended_at === null && (
                    <span className="rounded-full bg-ok-tint px-2 py-0.5 text-xs font-medium text-ok-fg">In progress</span>
                  )}
                </button>
              </li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}

function MeetingDetail({ id, onBack }: { readonly id: number; readonly onBack: () => void }) {
  const [view, setView] = useState<MeetingView | null>(null);
  const [frames, setFrames] = useState<readonly DayFrame[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [confirmForget, setConfirmForget] = useState(false);
  const [playing, setPlaying] = useState<number | null>(null);
  const [active, setActive] = useState<number | null>(null);
  const meetingAt = useApp((state) => state.meetingAt);
  const [rename, setRename] = useState<{ readonly id: number; readonly label: string } | null>(null);
  const [merge, setMerge] = useState<number | null>(null);
  const audioRef = useRef<HTMLAudioElement>(null);
  const listRef = useRef<HTMLDivElement>(null);

  const load = useCallback(() => {
    ipc
      .getMeeting(id)
      .then((next) => {
        setView(next);
        setError(null);
        const start = next.meeting.started_at;
        const end = Math.min(next.meeting.ended_at ?? Date.now(), start + DAY - 1);
        if (end <= start) {
          setFrames([]);
          return;
        }
        ipc
          .timelineDay(start, end)
          .then((index) => {
            setFrames(index.frames.filter((frame) => frame.ts >= start && frame.ts <= end));
          })
          .catch(() => {
            setFrames([]);
          });
      })
      .catch((failure: unknown) => {
        setError(describe(failure));
      });
  }, [id]);

  useEffect(() => {
    load();
  }, [load]);

  const jumped =
    view === null || meetingAt === null
      ? null
      : (view.turns.find((item) => meetingAt >= item.start_ts && meetingAt < item.end_ts) ?? view.turns[0])?.id ??
        null;
  const shown = playing === null && jumped !== null ? jumped : active;

  useEffect(() => {
    if (jumped === null) {
      return;
    }
    listRef.current?.querySelector(`[data-turn-id="${jumped}"]`)?.scrollIntoView({ block: "nearest" });
  }, [jumped]);

  const play = (chunk: number) => {
    setPlaying(chunk);
    const element = audioRef.current;
    if (element === null) {
      return;
    }
    element.src = audioChunkUrl(chunk);
    void element.play().catch(() => {
      // The control stays; the user can press play on it.
    });
  };

  const onTime = () => {
    const element = audioRef.current;
    if (view === null || playing === null || element === null) {
      return;
    }
    setActive(highlightedTurn(view.turns, playing, element.currentTime));
  };

  const onListKey = (event: KeyboardEvent<HTMLDivElement>) => {
    if (view === null) {
      return;
    }
    const buttons = [...(listRef.current?.querySelectorAll("button[data-turn]") ?? [])];
    const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const next = event.key === "ArrowDown" ? index + 1 : index - 1;
      const button = buttons[Math.max(0, Math.min(buttons.length - 1, next < 0 ? 0 : next))];
      if (button instanceof HTMLButtonElement) {
        button.focus();
      }
    }
  };

  if (error !== null && view === null) {
    return (
      <div className="flex flex-col gap-3 p-5">
        <Button onClick={onBack}>All meetings</Button>
        <Notice tone="error">{error}</Notice>
      </div>
    );
  }
  if (view === null) {
    return <p className="p-5 text-sm text-muted">Loading the meeting…</p>;
  }

  const title = view.meeting.title === null || view.meeting.title === "" ? "Untitled meeting" : view.meeting.title;
  return (
    <div className="flex h-full min-h-0 flex-col gap-5 overflow-y-auto px-6 pb-8 pt-5">
      <div className="flex flex-wrap items-center gap-2">
        <Button onClick={onBack}>All meetings</Button>
        <h1 className="text-[26px] leading-tight text-fg">{title}</h1>
        {view.meeting.ended_at === null && (
          <span className="rounded-full bg-ok-tint px-2 py-0.5 text-xs font-medium text-ok-fg">In progress</span>
        )}
      </div>
      <p className="text-sm text-muted">
        {appLabel(view.meeting.app_bundle_id)} · {formatTime(view.meeting.started_at)} · {durationLabel(view.meeting)} ·{" "}
        {speakerCount(view.turns)} speakers
      </p>
      <audio
        ref={audioRef}
        controls
        aria-label="Meeting audio"
        preload="none"
        className="w-full"
        onTimeUpdate={onTime}
      />
      <div className="flex flex-wrap gap-2">
        <Button
          onClick={() => {
            void navigator.clipboard.writeText(transcriptText(view.turns)).then(
              () => {
                setCopied(true);
              },
              () => {
                setError("The transcript could not be copied.");
              },
            );
          }}
        >
          {copied ? "Copied" : "Copy transcript"}
        </Button>
        <Button
          variant="danger"
          onClick={() => {
            setConfirmForget(true);
          }}
        >
          Forget this meeting
        </Button>
      </div>
      {error !== null && <Notice tone="error">{error}</Notice>}
      {confirmForget && (
        <Notice tone="warn">
          <span className="mb-2 block">This deletes the meeting, its audio, and its transcript.</span>
          <span className="flex gap-2">
            <Button
              variant="danger"
              onClick={() => {
                void ipc.forgetMeeting(id, true).then(onBack, (failure: unknown) => {
                  setError(describe(failure));
                  setConfirmForget(false);
                });
              }}
            >
              Delete this meeting
            </Button>
            <Button
              onClick={() => {
                setConfirmForget(false);
              }}
            >
              Cancel
            </Button>
          </span>
        </Notice>
      )}
      <Speakers
        speakers={view.speakers}
        rename={rename}
        merge={merge}
        onRename={setRename}
        onMerge={setMerge}
        onSaved={() => {
          setRename(null);
          setMerge(null);
          load();
        }}
        onError={setError}
      />
      <div
        ref={listRef}
        role="list"
        aria-label="Transcript"
        className="flex flex-col gap-1"
        onKeyDown={onListKey}
      >
        {view.turns.map((turn) => {
          const current = turn.id === shown;
          return (
            <div
              key={turn.id}
              role="listitem"
              data-turn-id={turn.id}
              className={current ? "rounded-md bg-accent/10" : undefined}
            >
              <button
                type="button"
                data-turn=""
                aria-current={current ? "true" : undefined}
                disabled={turn.chunk === null}
                onClick={() => {
                  if (turn.chunk !== null) {
                    play(turn.chunk);
                  }
                }}
                className="w-full rounded-md px-2 py-1 text-left focus-visible:outline-2 focus-visible:outline-accent disabled:opacity-70"
              >
                <span className="text-xs text-muted">
                  {turn.speaker_label} · {formatTime(turn.start_ts)}
                </span>
                <span className="block text-sm text-fg">{turn.text}</span>
                <span className="sr-only">{turn.chunk === null ? " No audio." : " Play."}</span>
              </button>
            </div>
          );
        })}
      </div>
      <section aria-label="Screen frames from this meeting" className="flex flex-col gap-2">
        <h2 className="text-[15px] font-bold text-fg">Screen</h2>
        {frames.length === 0 ? (
          <p className="text-sm text-muted">No screen frames in this meeting.</p>
        ) : (
          <ul className="film-strip flex gap-3 overflow-x-auto rounded-md px-3 pb-[18px] pt-[18px]">
            {frames.slice(0, 40).map((frame, position) => (
              <li key={frame.id} className="shrink-0">
                <button
                  type="button"
                  aria-label={`${formatTime(frame.ts)}, ${frame.app}`}
                  onClick={() => {
                    useApp.getState().openFrame(frame.id);
                  }}
                  className="group flex flex-col gap-1 text-left focus-visible:outline-none"
                >
                  <span
                    aria-hidden="true"
                    data-edge={String(position + 1).padStart(2, "0")}
                    className="edge-print group-hover:text-edge group-focus-visible:text-edge"
                  />
                  <img
                    src={frameImageUrl(frame.id)}
                    alt=""
                    className="h-16 w-28 rounded-xs bg-film-frame object-cover opacity-85 outline-offset-2 transition-opacity duration-150 group-hover:opacity-100 group-focus-visible:outline-2 group-focus-visible:outline-accent"
                  />
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}

function Speakers({
  speakers,
  rename,
  merge,
  onRename,
  onMerge,
  onSaved,
  onError,
}: {
  readonly speakers: readonly SpeakerCard[];
  readonly rename: { readonly id: number; readonly label: string } | null;
  readonly merge: number | null;
  readonly onRename: (next: { readonly id: number; readonly label: string } | null) => void;
  readonly onMerge: (id: number | null) => void;
  readonly onSaved: () => void;
  readonly onError: (message: string) => void;
}) {
  if (speakers.length === 0) {
    return null;
  }
  return (
    <section aria-label="Speakers" className="flex flex-col gap-2">
      <h2 className="text-[15px] font-bold text-fg">Speakers</h2>
      <ul className="flex flex-col gap-2">
        {speakers.map((speaker) => (
          <li key={speaker.id} className="flex flex-wrap items-center gap-2 text-sm">
            {rename?.id === speaker.id ? (
              <form
                className="flex gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  const problem = labelError(rename.label);
                  if (problem !== null) {
                    onError(problem);
                    return;
                  }
                  void ipc.renameSpeaker(speaker.id, rename.label.trim()).then(onSaved, (failure: unknown) => {
                    onError(describe(failure));
                  });
                }}
              >
                <input
                  aria-label={`Name for ${speaker.label}`}
                  value={rename.label}
                  onChange={(event) => {
                    onRename({ id: speaker.id, label: event.target.value });
                  }}
                  className="rounded-md border border-line-strong bg-surface px-2 py-1 text-sm text-fg"
                />
                <Button type="submit">Save name</Button>
              </form>
            ) : (
              <>
                <span className="text-fg">{speaker.label}</span>
                <Button
                  onClick={() => {
                    onRename({ id: speaker.id, label: speaker.label });
                  }}
                >
                  Rename
                </Button>
              </>
            )}
            {speakers.length > 1 && (
              <Button
                onClick={() => {
                  onMerge(merge === speaker.id ? null : speaker.id);
                }}
              >
                {merge === speaker.id ? "Merging into this one" : "Merge into this"}
              </Button>
            )}
            {merge !== null && merge !== speaker.id && (
              <Button
                onClick={() => {
                  void ipc.mergeSpeakers(merge, speaker.id).then(onSaved, (failure: unknown) => {
                    onError(describe(failure));
                  });
                }}
              >
                Merge {speaker.label}
              </Button>
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}
