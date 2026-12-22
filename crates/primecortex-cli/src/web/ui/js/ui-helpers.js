// DOM-free pure helpers shared by the shell and the node tests
// (tests/ui-helpers.test.mjs). No imports, no globals touched at
// module top level, so both the browser bundle and `node --test`
// can load it directly.

/** Parse a `#rgb`/`#rrggbb` colour into `[r, g, b]` (0-255) or null. */
function parseHexColor(hex) {
  if (typeof hex !== "string") return null;
  const m = /^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/.exec(hex.trim());
  if (!m) return null;
  let h = m[1];
  if (h.length === 3) h = h.split("").map((c) => c + c).join("");
  return [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16));
}

/** WCAG 2.x relative luminance of a hex colour, or null if unparsable. */
function relativeLuminance(hex) {
  const rgb = parseHexColor(hex);
  if (!rgb) return null;
  const [r, g, b] = rgb.map((v) => {
    const c = v / 255;
    return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/** WCAG contrast ratio (1-21) between two hex colours, or null. */
function contrastRatio(hexA, hexB) {
  const la = relativeLuminance(hexA);
  const lb = relativeLuminance(hexB);
  if (la === null || lb === null) return null;
  const hi = Math.max(la, lb);
  const lo = Math.min(la, lb);
  return (hi + 0.05) / (lo + 0.05);
}

/** True when `fg` on `bg` reaches the given WCAG ratio (AA text: 4.5). */
function meetsContrast(hexA, hexB, minRatio = 4.5) {
  const ratio = contrastRatio(hexA, hexB);
  return ratio !== null && ratio >= minRatio;
}

/**
 * Compact relative time for the sidebar thread rows: `now`, `18m`,
 * `2h`, `3d`, then whole months (`2mo`). `updatedAtSeconds` is a Unix
 * timestamp in seconds (the sessions API shape); `nowMs` defaults to
 * the wall clock. Returns "" for missing/invalid timestamps.
 */
function formatRelativeTime(updatedAtSeconds, nowMs = Date.now(), nowLabel = "now") {
  const ts = Number(updatedAtSeconds);
  if (!Number.isFinite(ts) || ts <= 0) return "";
  const diff = Math.max(0, Math.floor(nowMs / 1000) - Math.floor(ts));
  if (diff < 60) return nowLabel;
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  if (diff < 2592000) return `${Math.floor(diff / 86400)}d`;
  return `${Math.floor(diff / 2592000)}mo`;
}

const EFFORT_LADDER = ["minimal", "low", "medium", "high", "xhigh", "max"];

/** The level a model runs at when it lacks the wanted one: the next lower,
 * else the lowest. Same rule as `clamp_level` on the server. */
function nearestEffort(levels, wanted) {
  if (levels.includes(wanted)) return wanted;
  if (levels.includes("on")) return "on";
  const rank = (l) => EFFORT_LADDER.indexOf(l);
  const known = levels.filter((l) => rank(l) >= 0).sort((a, b) => rank(a) - rank(b));
  return known.filter((l) => rank(l) <= rank(wanted)).at(-1) || known[0] || levels[0];
}

export { nearestEffort, contrastRatio, formatRelativeTime, meetsContrast, parseHexColor, relativeLuminance };
