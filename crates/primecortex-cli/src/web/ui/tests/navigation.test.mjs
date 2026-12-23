// Back and forward through chats and pages (js/navigation.js).
import assert from "node:assert/strict";
import { describe, test } from "node:test";

function stubEl() {
  return {
    style: { setProperty() {}, removeProperty() {} },
    dataset: {},
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    textContent: "",
    innerHTML: "",
    value: "",
    addEventListener() {},
    appendChild() {},
    querySelectorAll: () => [],
    querySelector: () => null,
    setAttribute() {},
  };
}
const stubEls = new Map();
globalThis.document = {
  getElementById: (id) => {
    if (!stubEls.has(id)) stubEls.set(id, stubEl());
    return stubEls.get(id);
  },
  querySelectorAll: () => [],
  querySelector: () => null,
  createElement: () => stubEl(),
  addEventListener: () => {},
  body: stubEl(),
  documentElement: { dataset: {}, style: { setProperty() {}, removeProperty() {} }, classList: { add() {}, remove() {} } },
};
globalThis.localStorage = { getItem: () => null, setItem: () => {} };
globalThis.window = globalThis;
globalThis.MutationObserver = class { observe() {} disconnect() {} };
globalThis.setInterval = () => 0;

const { Trail } = await import("../js/navigation.js");

describe("back and forward", () => {
  const at = (view, chat = "") => ({ view, chat });
  test("goes through chats and pages and stops at the ends", () => {
    const trail = new Trail();
    for (const p of [at("chat", "a"), at("chat", "b"), at("chat", "b"), at("providers")]) trail.visit(p);
    assert.equal(trail.go(1), null);
    assert.deepEqual(trail.go(-1), at("chat", "b"));
    assert.deepEqual(trail.go(-1), at("chat", "a"));
    assert.equal(trail.go(-1), null);
    assert.deepEqual(trail.go(1), at("chat", "b"));
  });
  test("a new place ends the way forward", () => {
    const trail = new Trail();
    for (const p of [at("chat", "a"), at("chat", "b")]) trail.visit(p);
    trail.go(-1);
    trail.visit(at("plugins"));
    assert.equal(trail.go(1), null);
    assert.deepEqual(trail.go(-1), at("chat", "a"));
  });
});
