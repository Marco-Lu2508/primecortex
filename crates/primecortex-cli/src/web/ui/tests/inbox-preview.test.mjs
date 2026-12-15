// F4 inbox preview test: a long body with a preview renders collapsed
// (preview + "Show more" toggle, full text present but hidden), and an
// old-shape item without preview renders its body exactly as before.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

function stubEl() {
  return {
    style: {},
    dataset: {},
    children: [],
    childNodes: [],
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    textContent: "",
    innerHTML: "",
    value: "",
    hidden: false,
    addEventListener() {},
    appendChild() {},
    append() {},
    querySelectorAll: () => [],
    querySelector: () => null,
    setAttribute() {},
    getAttribute: () => null,
  };
}
const byId = new Map();
globalThis.document = {
  getElementById: (id) => {
    if (!byId.has(id)) byId.set(id, stubEl());
    return byId.get(id);
  },
  querySelectorAll: () => [],
  querySelector: () => null,
  createElement: () => stubEl(),
  addEventListener: () => {},
  body: stubEl(),
  documentElement: { dataset: {}, style: { setProperty() {}, removeProperty() {} }, classList: { add() {}, remove() {} }, lang: "en" },
  hidden: false,
};
globalThis.localStorage = { getItem: () => null, setItem: () => {} };
globalThis.window = globalThis;
// i18n.js polls the harness config on an interval; keep the loop empty.
globalThis.setInterval = () => 0;
globalThis.MutationObserver = class { observe() {} disconnect() {} };

const state = await import("../js/state.js");
const { renderInbox } = await import("../js/inbox.js");

function listHtml() {
  return byId.get("inbox-list")?.innerHTML || "";
}

describe("inbox preview (F4)", () => {
  test("long body with preview renders collapsed with a toggle", () => {
    const tail = "ENDMARKER";
    const body = "a".repeat(600) + tail + "b".repeat(4000);
    const preview = "a".repeat(600) + "…";
    state.setInboxItemsCache([
      { id: "m1", title: "Big update", body, preview, source: "team", read: false, created_at_unix: 1700000000 },
    ]);
    renderInbox();
    const html = listHtml();
    assert.ok(html.includes(preview), "preview text rendered");
    assert.ok(html.indexOf(preview) < html.indexOf(tail), "preview renders before the hidden full body");
    assert.ok(html.includes('data-inbox-more="m1"'), "toggle button present");
    assert.ok(html.includes("Show more"), "i18n toggle label (en)");
    assert.ok(html.includes('aria-expanded="false"'), "collapsed by default");
    assert.ok(html.includes(`data-inbox-full="m1" hidden`), "full body held hidden for expansion");
    assert.ok(html.includes(tail), "full body available in the hidden block");
  });

  test("old-shape item without preview renders body as before", () => {
    state.setInboxItemsCache([
      { id: "m2", title: "Short", body: "short body text", source: "agent", read: true, created_at_unix: 1700000000 },
    ]);
    renderInbox();
    const html = listHtml();
    assert.ok(html.includes("short body text"), "body rendered");
    assert.ok(!html.includes("data-inbox-more"), "no toggle without a preview");
  });

  test("preview equal to body shows no toggle", () => {
    state.setInboxItemsCache([
      { id: "m3", title: "Same", body: "same text", preview: "same text", source: "agent", read: true },
    ]);
    renderInbox();
    const html = listHtml();
    assert.ok(html.includes("same text"));
    assert.ok(!html.includes("data-inbox-more"), "no toggle when preview is not shorter");
  });
});
