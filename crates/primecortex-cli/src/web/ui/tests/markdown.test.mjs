// Node tests for renderMarkdown (js/markdown.js), which transitively
// imports js/state.js (document/localStorage at module top level).
// Stub the few DOM globals state.js touches, then dynamic-import.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

globalThis.document = {
  getElementById: () => null,
  querySelectorAll: () => [],
  createElement: () => ({ style: {}, classList: { add() {}, remove() {}, toggle() {} } }),
  addEventListener: () => {},
};
globalThis.localStorage = { getItem: () => null, setItem: () => {} };
globalThis.window = globalThis;

const { renderMarkdown } = await import("../js/markdown.js");

describe("renderMarkdown", () => {
  test("fenced code block keeps its content and gets a Copy button", () => {
    const out = renderMarkdown("before\n```rust\nlet x = 1 < 2;\n```\nafter");
    assert.match(out, /code-block/);
    assert.match(out, /copy-btn/);
    assert.match(out, /x = 1 &lt; 2;/);
    assert.match(out, /before/);
    assert.match(out, /after/);
  });
  test("inline code survives the backtick escape", () => {
    const out = renderMarkdown("use `foo()` here");
    assert.match(out, /<code>foo\(\)<\/code>/);
  });
  test("never emits a raw < from user text", () => {
    const out = renderMarkdown("<script>alert(1)</script> and <b>bold</b>");
    assert.ok(!out.includes("<script>"), out);
    assert.ok(!out.includes("<b>bold</b>"), out);
    assert.match(out, /&lt;script&gt;/);
  });
  test("escapes quotes/backticks in plain text outside code spans", () => {
    const out = renderMarkdown('a "quoted" `tick`');
    assert.match(out, /&quot;quoted&quot;/);
    // The lone backtick pair forms an inline code span (existing behaviour).
    assert.match(out, /<code>tick<\/code>/);
  });
  test("bold and line breaks still render", () => {
    const out = renderMarkdown("**strong**\nnext");
    assert.match(out, /<strong>strong<\/strong>/);
    assert.match(out, /<br>/);
  });
});
