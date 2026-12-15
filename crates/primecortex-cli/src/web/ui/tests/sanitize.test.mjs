// Node tests for the DOM-free sanitizers (js/sanitize.js). No npm deps:
// run with `node --test` (see scripts/check-web-ui.sh).
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { escapeHtml, safeUrl } from "../js/sanitize.js";

describe("escapeHtml", () => {
  test("escapes the six HTML-significant characters", () => {
    assert.equal(escapeHtml("&<>\"'`"), "&amp;&lt;&gt;&quot;&#39;&#96;");
  });
  test("escapes ampersand first (no double-escaping of its own output)", () => {
    assert.equal(escapeHtml("&lt;"), "&amp;lt;");
  });
  test("null/undefined become empty, non-strings are coerced", () => {
    assert.equal(escapeHtml(null), "");
    assert.equal(escapeHtml(undefined), "");
    assert.equal(escapeHtml(42), "42");
  });
});

describe("safeUrl blocks dangerous schemes", () => {
  const blocked = [
    "javascript:alert(1)",
    "JaVaScRiPt:alert(1)",
    "java\tscript:alert(1)",
    "java\nscript:alert(1)",
    "java\rscript:alert(1)",
    "\u0001javascript:alert(1)",
    "\u0002javascript:alert(1)",
    " javascript:alert(1)",
    "\tjavascript:alert(1)",
    "data:text/html,<script>alert(1)</script>",
    "data:image/svg+xml,<svg onload=alert(1)>",
    "vbscript:msgbox(1)",
    "VBSCRIPT:x",
    "file:///etc/passwd",
    "mailto:a@example.com",
    "tel:+123",
    "blob:https://example.com/123",
    "about:blank",
    "feed:https://example.com/",
    "",
    "   ",
    null,
    undefined,
  ];
  for (const u of blocked) {
    test(`blocks ${JSON.stringify(u)}`, () => {
      assert.equal(safeUrl(u), "#");
    });
  }
});

describe("safeUrl allows http(s) and relative references", () => {
  const allowed = [
    "https://example.com/path?q=1#frag",
    "http://127.0.0.1:8080/api/sessions",
    "HTTPS://EXAMPLE.COM/",
    "//example.com/proto-relative",
    "/api/media/artifacts/a/b.png",
    "/",
    "relative/path.png",
    "./sibling.js",
    "../up.js",
    "#fragment",
    "?query=1",
    "page.html#section",
  ];
  for (const u of allowed) {
    test(`allows ${JSON.stringify(u)}`, () => {
      assert.equal(safeUrl(u), u);
    });
  }
});
