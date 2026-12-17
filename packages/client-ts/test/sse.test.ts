import assert from "node:assert/strict";
import test from "node:test";

import { ChatStreamError, parseChatEvents } from "../src/sse.ts";

test("chat events parse without keeping a log of the text", () => {
  const body = [
    "event: token",
    'data: {"text":"alpha"}',
    "",
    "event: done",
    'data: {"text":"alpha","grounded":true}',
    "",
    "",
  ].join("\n");
  const events = parseChatEvents(body);
  assert.equal(events.length, 2);
  assert.equal(events[0]?.event, "token");
  assert.equal(events[1]?.event, "done");
  assert.equal(events[0]?.code, "");
});

test("an error event is a typed failure and not the question", () => {
  const events = parseChatEvents('event: error\ndata: {"code":"model_missing","message":"the model is missing"}\n\n');
  const event = events[0];
  assert.ok(event);
  assert.equal(event.event, "error");
  const error = new ChatStreamError(event.code, event.message);
  assert.equal(error.code, "model_missing");
  assert.equal(error.message, "the model is missing");
  assert.equal(error.message.includes("password"), false);
});
