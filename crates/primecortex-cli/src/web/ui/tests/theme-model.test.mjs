// Node tests for the unified theme model (F1/F3): effective-token
// contrast for every theme preset x accent preset x mode, CSS == JS
// accent tables, and a source scan proving settings-ui.js no longer
// writes accent variables inline (the 8ca1a7e bug: a single-valued
// amber override flattened every preset and broke dark AA).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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

const { WEB_THEMES } = await import("../js/themes.js");
const tm = await import("../js/theme-model.js");
const { contrastRatio, meetsContrast } = await import("../js/ui-helpers.js");

const UI = new URL("../", import.meta.url).pathname;
const cssText = readFileSync(UI + "css/theme.css", "utf8");
const settingsSrc = readFileSync(UI + "js/settings-ui.js", "utf8");

describe("resolveThemeState", () => {
  test("mode defaults per scheme; system resolves via the OS flag", () => {
    assert.deepEqual(tm.resolveThemeState({}, false), { mode: "dark", preset: "copper-graphite", accent: "", scheme: "dark" });
    assert.deepEqual(tm.resolveThemeState({ theme: "light" }, false), { mode: "light", preset: "paper-light", accent: "", scheme: "light" });
    assert.equal(tm.resolveThemeState({ theme_mode: "system" }, true).preset, "paper-light");
    assert.equal(tm.resolveThemeState({ theme_mode: "system" }, false).preset, "copper-graphite");
  });
  test("explicit preset wins and pulls a non-system mode along", () => {
    const s = tm.resolveThemeState({ theme: "dark", theme_preset: "paper-light" }, false);
    assert.equal(s.preset, "paper-light");
    assert.equal(s.mode, "light");
    assert.equal(tm.resolveThemeState({ theme_mode: "system", theme_preset: "tokyo-night" }, true).scheme, "dark");
  });
  test("legacy amber accent migrates to theme default (no override)", () => {
    assert.equal(tm.normalizeAccent("amber"), "");
    assert.equal(tm.normalizeAccent(""), "");
    assert.equal(tm.normalizeAccent("emerald"), "emerald");
    assert.equal(tm.resolveThemeState({ accent_color: "amber" }, false).accent, "");
  });
});

describe("own colours", () => {
  test("the background decides light or dark and brings a readable text colour", () => {
    assert.equal(tm.customPalette({ background: "", foreground: "" }, "dark", "#171717"), null);
    const light = tm.customPalette({ background: "#fff4d6", foreground: "" }, "dark", "#171717");
    assert.equal(light.scheme, "light");
    assert.ok(meetsContrast(light.vars["--pc-fg"], "#fff4d6"));
    const dark = tm.customPalette({ background: "#10243a", foreground: "" }, "light", "#ffffff");
    assert.equal(dark.scheme, "dark");
    assert.ok(meetsContrast(dark.vars["--pc-fg"], "#10243a"));
  });
  test("an unreadable text colour and anything but a colour are ignored", () => {
    const p = tm.customPalette({ background: "#ffffff", foreground: "#fefefe" }, "dark", "#171717");
    assert.ok(p.unreadable);
    assert.equal(p.vars["--pc-fg"], "#0d0d0d");
    assert.equal(tm.customPalette({ background: "url(x)", foreground: "red" }, "dark", "#171717"), null);
  });
});

describe("preset accents pass AA on their own canvas", () => {
  for (const slug of tm.THEME_SLUGS) {
    test(`${slug}: accent/hover vs onAccent and vs bg`, () => {
      const t = WEB_THEMES[slug];
      assert.ok(t, `WEB_THEMES has ${slug}`);
      assert.ok(meetsContrast(t.onAccent, t.accent), `${slug} onAccent ${t.onAccent} on ${t.accent}`);
      assert.ok(meetsContrast(t.onAccent, t.accentHover), `${slug} hover`);
      assert.ok(meetsContrast(t.accent, t.bg), `${slug} accent as text on ${t.bg}`);
      assert.ok(meetsContrast(t.accentHover, t.bg), `${slug} hover as text`);
    });
  }
});

describe("accent overrides pass AA for every preset x accent x scheme", () => {
  for (const slug of tm.THEME_SLUGS) {
    const t = WEB_THEMES[slug];
    const scheme = tm.SCHEME_OF[slug];
    for (const accentSlug of tm.ACCENT_SLUGS) {
      test(`${slug} + ${accentSlug}`, () => {
        const pair = tm.ACCENT_PRESETS[accentSlug][scheme];
        assert.ok(meetsContrast(pair.onAccent, pair.accent), `onAccent ${pair.onAccent} on ${pair.accent}`);
        assert.ok(meetsContrast(pair.onAccent, pair.hover), "hover onAccent");
        assert.ok(meetsContrast(pair.accent, t.bg), `accent ${pair.accent} as text on preset bg ${t.bg}`);
        assert.ok(meetsContrast(pair.hover, t.bg), "hover as text");
        const eff = tm.effectiveAccent({ accent: accentSlug, scheme }, { accent: t.accent, hover: t.accentHover, onAccent: t.onAccent });
        assert.equal(eff.accent, pair.accent);
      });
    }
  }
  test("contrastRatio sanity (black/white = 21)", () => {
    assert.ok(Math.abs(contrastRatio("#000000", "#ffffff") - 21) < 0.01);
  });
});

describe("css/theme.css accent blocks mirror the JS table", () => {
  for (const accentSlug of tm.ACCENT_SLUGS) {
    for (const scheme of ["dark", "light"]) {
      test(`${accentSlug}/${scheme}`, () => {
        const pair = tm.ACCENT_PRESETS[accentSlug][scheme];
        const sel = scheme === "light"
          ? `:root[data-theme="light"][data-accent="${accentSlug}"]`
          : `:root[data-accent="${accentSlug}"]`;
        const at = cssText.indexOf(sel);
        assert.ok(at >= 0, `missing ${sel}`);
        const block = cssText.slice(at, cssText.indexOf("}", at));
        assert.ok(block.includes(`--primary: ${pair.accent}`), block);
        assert.ok(block.includes(`--primary-hover: ${pair.hover}`), block);
        assert.ok(block.includes(`--on-primary: ${pair.onAccent}`), block);
      });
    }
  }
});

describe("settings-ui.js writes no inline accent variables (F1 regression)", () => {
  test("no setProperty of --primary/--accent/--on-* in settings-ui", () => {
    for (const prop of ["--primary", "--accent", "--on-accent", "--on-primary", "--primary-hover", "--accent-hover"]) {
      assert.ok(!settingsSrc.includes(`setProperty("${prop}"`), `settings-ui still writes ${prop} inline`);
    }
    assert.ok(settingsSrc.includes("applyThemeState") || settingsSrc.includes("data-accent"), "settings delegate to the theme model");
  });
});
