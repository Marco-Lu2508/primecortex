// Node tests for the DOM-free helpers in js/ui-helpers.js:
// relative-time formatting for the sidebar and the WCAG contrast
// helper that pins the palette tables (MASTER.md contrast values).
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { contrastRatio, formatRelativeTime, meetsContrast, nearestEffort, parseHexColor, relativeLuminance } from "../js/ui-helpers.js";

const NOW_MS = 1_800_000_000_000; // fixed clock: 2027-01-15T08:00:00Z-ish
const NOW_S = Math.floor(NOW_MS / 1000);

describe("formatRelativeTime", () => {
  test("just-now and minute/hour/day/month buckets", () => {
    assert.equal(formatRelativeTime(NOW_S, NOW_MS), "now");
    assert.equal(formatRelativeTime(NOW_S - 59, NOW_MS), "now");
    assert.equal(formatRelativeTime(NOW_S - 60, NOW_MS), "1m");
    assert.equal(formatRelativeTime(NOW_S - 18 * 60, NOW_MS), "18m");
    assert.equal(formatRelativeTime(NOW_S - 3599, NOW_MS), "59m");
    assert.equal(formatRelativeTime(NOW_S - 3600, NOW_MS), "1h");
    assert.equal(formatRelativeTime(NOW_S - 2 * 3600, NOW_MS), "2h");
    assert.equal(formatRelativeTime(NOW_S - 86399, NOW_MS), "23h");
    assert.equal(formatRelativeTime(NOW_S - 86400, NOW_MS), "1d");
    assert.equal(formatRelativeTime(NOW_S - 3 * 86400, NOW_MS), "3d");
    assert.equal(formatRelativeTime(NOW_S - 2591999, NOW_MS), "29d");
    assert.equal(formatRelativeTime(NOW_S - 2592000, NOW_MS), "1mo");
    assert.equal(formatRelativeTime(NOW_S - 2 * 2592000, NOW_MS), "2mo");
  });
  test("future timestamps clamp to now, invalid input is empty", () => {
    assert.equal(formatRelativeTime(NOW_S + 3600, NOW_MS), "now");
    assert.equal(formatRelativeTime(0, NOW_MS), "");
    assert.equal(formatRelativeTime(null, NOW_MS), "");
    assert.equal(formatRelativeTime(undefined, NOW_MS), "");
    assert.equal(formatRelativeTime("nope", NOW_MS), "");
    assert.equal(formatRelativeTime(NaN, NOW_MS), "");
  });
  test("custom now label is honoured", () => {
    assert.equal(formatRelativeTime(NOW_S, NOW_MS, "jetzt"), "jetzt");
  });
});

describe("parseHexColor + relativeLuminance", () => {
  test("parses short and long hex, rejects junk", () => {
    assert.deepEqual(parseHexColor("#abc"), [170, 187, 204]);
    assert.deepEqual(parseHexColor("#A94F28"), [169, 79, 40]);
    assert.equal(parseHexColor("red"), null);
    assert.equal(parseHexColor("#12345"), null);
    assert.equal(parseHexColor(null), null);
  });
  test("black is 0, white is 1", () => {
    assert.equal(relativeLuminance("#000000"), 0);
    assert.ok(Math.abs(relativeLuminance("#ffffff") - 1) < 1e-9);
    assert.equal(relativeLuminance("junk"), null);
  });
});

describe("contrastRatio + meetsContrast (palette pins)", () => {
  test("black on white is 21:1 and symmetric", () => {
    assert.ok(Math.abs(contrastRatio("#000000", "#ffffff") - 21) < 0.01);
    assert.equal(contrastRatio("#a94f28", "#ffffff"), contrastRatio("#ffffff", "#a94f28"));
    assert.equal(contrastRatio("junk", "#fff"), null);
  });
  test("copper primary passes AA with its on-accent in both themes", () => {
    assert.ok(meetsContrast("#200f06", "#d97a4a")); // dark CTA
    assert.ok(meetsContrast("#ffffff", "#a94f28")); // light CTA
    assert.ok(meetsContrast("#200f06", "#e58c5c")); // dark hover
    assert.ok(meetsContrast("#ffffff", "#9a4a24")); // light hover
  });
  test("muted text passes AA on canvas in both themes", () => {
    assert.ok(meetsContrast("#8b8b98", "#0f0f11"));
    assert.ok(meetsContrast("#6b675e", "#faf9f5"));
  });
  test("a washed-out accent fails AA (the old light copper did)", () => {
    assert.equal(meetsContrast("#ffffff", "#c86d44"), false);
    assert.equal(meetsContrast("#ffffff", "#c25a34"), false);
  });
});

describe("nearestEffort", () => {
  test("takes the next lower level the model has", () => {
    assert.equal(nearestEffort(["low", "medium", "high"], "max"), "high");
    assert.equal(nearestEffort(["low", "medium", "high"], "minimal"), "low");
    assert.equal(nearestEffort(["minimal", "medium", "high"], "low"), "minimal");
    assert.equal(nearestEffort(["low", "max"], "max"), "max");
    assert.equal(nearestEffort(["off", "on"], "high"), "on");
    assert.equal(nearestEffort(["off", "on"], "off"), "off");
  });
});
