// The settings form reads and fills fields by id; a wrong id silently
// falls back to the default and overwrites what the user chose.
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { describe, test } from "node:test";

const UI = new URL("../", import.meta.url).pathname;
const src = readFileSync(UI + "js/settings-ui.js", "utf8");
const html = readdirSync(UI + "html").map((f) => readFileSync(UI + "html/" + f, "utf8")).join("\n");

describe("settings form", () => {
  test("every field id exists in the page", () => {
    const ids = [...src.matchAll(/\b(?:val|chk|setVal|setChk)\("([^"]+)"/g)].map((m) => m[1]);
    assert.ok(ids.length > 40, `only ${ids.length} ids found`);
    assert.deepEqual([...new Set(ids)].filter((id) => !html.includes(`id="${id}"`)), []);
  });
  test("every side list entry has its pane", () => {
    const tabs = [...html.matchAll(/data-stab="([^"]+)"/g)].map((m) => m[1]).sort();
    const panes = [...html.matchAll(/data-spane="([^"]+)"/g)].map((m) => m[1]).sort();
    assert.deepEqual(tabs, panes);
  });
});
