// Server-sent events for `POST /v1/chat/sessions/{id}/messages`.
//
// Nothing in this file logs the question, the tokens, or the answer. An error
// event becomes a `ChatStreamError` whose message is the daemon's fixed sentence.

import { AftersightError } from "./errors.ts";

/** One SSE event. `data` is the JSON object from the `data:` line. */
export interface ChatEvent {
  readonly event: "token" | "citation" | "done" | "error";
  readonly data: Readonly<Record<string, unknown>>;
  /** Present on `error`: a short stable code such as `model_missing`. */
  readonly code: string;
  /** Present on `error`: the daemon's fixed sentence. */
  readonly message: string;
}

/** The stream ended with an `error` event. The question is not included. */
export class ChatStreamError extends AftersightError {
  override name = "ChatStreamError";
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.code = code;
  }
}

const EVENTS = new Set(["token", "citation", "done", "error"]);

/**
 * Parses an SSE body into events. Throws `ChatStreamError` is the caller's
 * job: this returns the error event so the caller can decide.
 */
export function parseChatEvents(body: string): ChatEvent[] {
  const events: ChatEvent[] = [];
  for (const block of body.split("\n\n")) {
    if (block.trim().length === 0) {
      continue;
    }
    let name = "";
    const data: string[] = [];
    for (const line of block.split("\n")) {
      if (line.startsWith("event:")) {
        name = line.slice("event:".length).trim();
      } else if (line.startsWith("data:")) {
        data.push(line.slice("data:".length).trim());
      }
    }
    if (!EVENTS.has(name)) {
      throw new ChatStreamError("bad_event", "the chat stream sent an unknown event");
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(data.join("\n"));
    } catch {
      throw new ChatStreamError("bad_event", "the chat stream sent an unreadable event");
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      throw new ChatStreamError("bad_event", "the chat stream sent an unreadable event");
    }
    const record = parsed as Record<string, unknown>;
    const code = typeof record["code"] === "string" ? record["code"].slice(0, 32) : "";
    const message = typeof record["message"] === "string" ? record["message"].slice(0, 128) : "";
    events.push({
      event: name as ChatEvent["event"],
      data: record,
      code,
      message,
    });
  }
  return events;
}
