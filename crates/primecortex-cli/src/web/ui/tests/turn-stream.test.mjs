// One chat on screen, others working in the background (js/turn-stream.js).
import assert from "node:assert/strict";
import { test } from "node:test";

function el() {
  const classes = new Set();
  return {
    style: { setProperty() {}, removeProperty() {} }, dataset: {}, children: [],
    classList: { add: (c) => classes.add(c), remove: (c) => classes.delete(c), toggle() {}, contains: (c) => classes.has(c) },
    textContent: "", innerHTML: "", value: "",
    addEventListener() {}, setAttribute() {}, remove() {}, append() {}, prepend() {}, insertBefore() {}, focus() {},
    appendChild(c) { this.children.push(c); return c; },
    querySelectorAll: () => [], querySelector: () => el(),
  };
}
const els = new Map();
const sent = [];
globalThis.document = {
  getElementById: (id) => { if (!els.has(id)) els.set(id, el()); return els.get(id); },
  querySelectorAll: () => [], querySelector: () => null, createElement: () => el(), createTextNode: () => el(),
  addEventListener() {}, dispatchEvent: (e) => sent.push(e.detail),
  body: el(), documentElement: el(),
};
globalThis.localStorage = { getItem: () => null, setItem() {} };
globalThis.window = globalThis;
globalThis.MutationObserver = class { observe() {} disconnect() {} };
globalThis.setInterval = () => 0;

const { attachLiveSessionStream, leaveStream, parseFrames } = await import("../js/turn-stream.js");
const state = await import("../js/state.js");

const frame = (name, data) => `event: ${name}\ndata: ${JSON.stringify(data)}\n\n`;

/** Answers of the server; `/stream` stays open until the test ends it. */
const streams = new Map();
globalThis.fetch = async (url) => {
  const chat = /sessions\/(\w+)\/stream/.exec(url)?.[1];
  if (!chat) return new Response(JSON.stringify({ sessions: [] }));
  const s = { cancelled: false };
  const body = new ReadableStream({ start(c) { s.push = (t) => c.enqueue(new TextEncoder().encode(t)); s.end = () => c.close(); }, cancel() { s.cancelled = true; } });
  streams.set(chat, s);
  return new Response(body);
};
const settle = () => new Promise((r) => setTimeout(r, 20));

test("frames may arrive in pieces", () => {
  const whole = frame("text_delta", { text: "Hi" }) + frame("done", {});
  const first = parseFrames(whole.slice(0, 40));
  const second = parseFrames(first.rest + whole.slice(40));
  assert.deepEqual([...first.events, ...second.events], [["text_delta", { text: "Hi" }], ["done", {}]]);
  assert.equal(second.rest, "");
});

test("another chat neither blocks this one nor writes into it", async () => {
  void attachLiveSessionStream("a");
  await settle();
  assert.equal(state.busy, true);
  leaveStream();
  assert.equal(state.busy, false, "the next chat accepts a message");
  assert.equal(sent.at(-1).state, "left");
  await settle();
  assert.equal(streams.get("a").cancelled, true);

  void attachLiveSessionStream("b");
  await settle();
  assert.equal(state.busy, true, "the end of the first one must not end this one");
  leaveStream();
  await settle();
});

test("repeating the past leaves the browser panel alone until it is live", async () => {
  void attachLiveSessionStream("c");
  await settle();
  sent.length = 0;
  const c = streams.get("c");
  const click = { tool: "browser.act", arguments: { action: "click" } };
  c.push(frame("tool_started", click) + frame("tool_result", { tool: "browser.act", preview: "ok" }) + frame("tool_started", click));
  await settle();
  assert.equal(sent.length, 0);
  c.push(frame("live", {}));
  await settle();
  assert.deepEqual(sent.map((d) => d.state), ["working"]);
  leaveStream();
});
