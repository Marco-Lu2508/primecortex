// Pure decisions of the desktop bridge, read from the module source: the
// module itself needs the whole page.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const read = (f) => readFileSync(new URL(`../js/${f}`, import.meta.url), "utf8");
const take = (src, name) => {
  const at = src.indexOf(`function ${name}(`);
  return src.slice(at, src.indexOf("\n}\n", at) + 2);
};
const load = (src, name, head = "") => new Function(`${head}\n${take(src, name)}\nreturn ${name};`)();

const bridge = read("shell-bridge.js");

test("an Appshot goes where the setting says", () => {
  const chat = load(bridge, "appshotChat", "const RECENT_MS = 60000;");
  assert.equal(chat("automatic", "a", 59_000), "a");
  assert.equal(chat("automatic", "a", 61_000), null);
  assert.equal(chat("current", "a", 9e9), "a");
  assert.equal(chat("new", "a", 0), null);
  assert.equal(chat(undefined, null, 0), null);
});

test("window shortcuts leave AltGr and held keys alone", () => {
  const make = (popout) => load(bridge, "windowShortcut", `const popout = ${popout};`);
  const key = (k, more) => ({ key: k, ctrlKey: true, ...more });
  assert.equal(make(false)(key("+")), "zoom_in");
  assert.equal(make(false)(key("q")), "quit");
  assert.equal(make(true)(key("q")), "close_window");
  assert.equal(make(false)(key("w")), null);
  assert.equal(make(false)(key("q", { altKey: true })), null, "AltGr+Q is @");
  assert.equal(make(false)(key("+", { repeat: true })), null);
  assert.equal(make(false)({ key: "F11" }), "toggle_fullscreen");
});

test("an annotation tells the model element, comment and changes", () => {
  const text = load(read("annotate.js"), "annotationText", "const t = (k) => k;");
  const out = text({
    url: "https://a.b", comment: "bigger", selector: "#x", text: "Hi",
    box: { x: 1, y: 2, w: 3, h: 4 }, changes: [{ property: "font-size", from: "12px", to: "20px" }],
  });
  for (const part of ["bigger", "https://a.b", "#x", "font-size: 12px -> 20px"]) assert.ok(out.includes(part), part);
});
