import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";

const html = new URL("../html/", import.meta.url);

test("no form is nested inside another form (HTML drops the inner one)", () => {
  for (const file of readdirSync(html).filter((f) => f.endsWith(".html"))) {
    let depth = 0;
    for (const m of readFileSync(new URL(file, html), "utf8").matchAll(/<(\/?)form\b/g)) {
      depth += m[1] ? -1 : 1;
      assert.ok(depth <= 1, `${file}: nested <form>`);
    }
  }
});

test("the native browser bridge is inert in a normal web browser", async () => {
  const posted = [];
  const documentElement = { classList: { add() {} } };
  globalThis.document = new Proxy({ documentElement }, { get: (d, k) => d[k] ?? (k === "querySelectorAll" ? () => [] : () => null) });
  globalThis.window = { ipc: { postMessage: (m) => posted.push(m) } };
  const src = readFileSync(new URL("../js/native-browser.js", import.meta.url), "utf8").replace(/^import .*$/gm, "");
  const run = new Function("t", "escapeHtml", "$", src.replace(/^export .*$/m, "return { nativeBrowser, sendNative };"));
  const web = run((k) => k, String, () => null);
  web.sendNative({ type: "browser_show" });
  assert.equal(web.nativeBrowser, false);
  assert.equal(posted.length, 0);
  window.__pcNativeBrowser = true;
  const app = run((k) => k, String, () => null);
  app.sendNative({ type: "browser_show" });
  assert.deepEqual(posted, ['{"type":"browser_show"}']);
});
