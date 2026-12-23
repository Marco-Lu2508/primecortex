// Pure theme-state model (DOM-free, node-testable). One model for the
// whole UI: a theme *preset* (surface palette, dark or light), a *mode*
// (dark/light/system — picks the default preset for that mode), and an
// optional *accent* override layered on top. The preset is the single
// persisted identity in app-settings.json (`theme_mode`, `theme_preset`,
// `accent_color`); CSS in css/theme.css carries the accent pairs per
// scheme so JS only flips `data-theme`/`data-preset`/`data-accent`.
// See design-system/primecortex/MASTER.md ("Theme model").

import { contrastRatio } from "./ui-helpers.js";

const THEME_SLUGS = ["copper-graphite", "paper-light", "tokyo-night", "catppuccin-mocha", "gruvbox-dark", "monochrome"];
const SCHEME_OF = {
  "copper-graphite": "dark",
  "paper-light": "light",
  "tokyo-night": "dark",
  "catppuccin-mocha": "dark",
  "gruvbox-dark": "dark",
  monochrome: "dark",
};
const DEFAULT_PRESET_FOR_MODE = { dark: "copper-graphite", light: "paper-light" };
const THEME_MODES = ["dark", "light", "system"];
const ACCENT_SLUGS = ["emerald", "cobalt", "violet", "rose"];

// Accent override pairs per scheme. Dark pairs are lightened so the
// accent still passes AA as *text* on every dark preset canvas;
// light pairs are deepened so white text on the accent passes AA.
// The CSS blocks in css/theme.css mirror these values exactly (the
// node test pins CSS == this table). "" (no override) means the
// preset's own accent from js/themes.js WEB_THEMES.
const ACCENT_PRESETS = {
  emerald: {
    dark: { accent: "#34d399", hover: "#6ee7b7", onAccent: "#052e22" },
    light: { accent: "#047857", hover: "#065f46", onAccent: "#ffffff" },
  },
  cobalt: {
    dark: { accent: "#8ab4ff", hover: "#a8c8ff", onAccent: "#0b1226" },
    light: { accent: "#2563eb", hover: "#1d4ed8", onAccent: "#ffffff" },
  },
  violet: {
    dark: { accent: "#c4b5fd", hover: "#ddd0fe", onAccent: "#241145" },
    light: { accent: "#6d28d9", hover: "#5b21b6", onAccent: "#ffffff" },
  },
  rose: {
    dark: { accent: "#fb7185", hover: "#fda4af", onAccent: "#2a0a12" },
    light: { accent: "#be123c", hover: "#9f1239", onAccent: "#ffffff" },
  },
};

function systemSchemeOf(systemPrefersLight) {
  return systemPrefersLight ? "light" : "dark";
}

/** Scheme a mode resolves to right now ("system" via the OS flag). */
function resolveScheme(mode, systemPrefersLight) {
  if (mode === "light" || mode === "dark") return mode;
  return systemSchemeOf(systemPrefersLight);
}

/** Legacy accent values: old default "amber" meant "no override". */
function normalizeAccent(accent) {
  return ACCENT_SLUGS.includes(accent || "") ? accent : "";
}

/**
 * Resolve any (possibly partial/legacy) stored shape into the canonical
 * state {mode, preset, accent, scheme}. An explicit valid preset wins:
 * a non-system mode follows the preset's scheme. Without a preset, the
 * mode's default preset is used (system resolves via the OS flag).
 */
function resolveThemeState(input, systemPrefersLight = false) {
  const src = input || {};
  let mode = src.mode || src.theme_mode || src.theme || "dark";
  if (!THEME_MODES.includes(mode)) mode = "dark";
  const accent = normalizeAccent(src.accent || src.accent_color);
  let preset = src.preset || src.theme_preset || "";
  if (!THEME_SLUGS.includes(preset)) {
    preset = DEFAULT_PRESET_FOR_MODE[resolveScheme(mode, systemPrefersLight)];
  } else if (mode !== "system") {
    mode = SCHEME_OF[preset];
  }
  return { mode, preset, accent, scheme: SCHEME_OF[preset] };
}

/** Effective accent pair for a resolved state + preset accent fallback. */
function effectiveAccent(state, presetAccent) {
  const override = state && state.accent ? ACCENT_PRESETS[state.accent] : null;
  if (override) return override[state.scheme] || override.dark;
  return presetAccent || null;
}

const HEX = /^#[0-9a-f]{6}$/i;

/**
 * Palette for the user's own background and text colour, or null without
 * any. The background decides between light and dark. A text colour that
 * cannot be read on it (below 3:1) is not used, otherwise nobody could
 * find the way back to these settings.
 */
function customPalette(colours, scheme, themeBackground) {
  const bg = HEX.test(colours.background) ? colours.background : "";
  let fg = HEX.test(colours.foreground) ? colours.foreground : "";
  if (!bg && !fg) return null;
  const base = bg || themeBackground;
  if (bg) scheme = contrastRatio(bg, "#ffffff") >= contrastRatio(bg, "#0d0d0d") ? "dark" : "light";
  const unreadable = Boolean(fg) && contrastRatio(fg, base) < 3;
  if (unreadable) fg = "";
  const vars = {};
  const text = fg || (scheme === "dark" ? "#f0f0f0" : "#0d0d0d");
  const mix = (share) => `color-mix(in srgb, ${text} ${share}%, ${base})`;
  if (fg) Object.assign(vars, { "--pc-fg": fg, "--pc-fg-2": mix(78), "--pc-fg-3": mix(66) });
  if (bg) {
    Object.assign(vars, {
      "--pc-bg": bg, "--pc-sidebar": mix(5), "--pc-surface": mix(scheme === "dark" ? 11 : 2), "--pc-menu-bg": mix(scheme === "dark" ? 9 : 1),
      "--pc-fg": text, "--pc-fg-2": mix(78), "--pc-fg-3": mix(66),
      "--bg": bg, "--bg-rail": mix(5), "--bg-drawer": mix(5), "--bg-panel": bg, "--bg-elev": mix(11), "--bg-menu": mix(9), "--bg-2": mix(11),
    });
  }
  if (vars["--pc-fg"]) Object.assign(vars, { "--text": vars["--pc-fg"], "--text-dim": mix(78), "--text-2": mix(78), "--muted": mix(66), "--text-3": mix(66) });
  return { scheme, vars, unreadable };
}

export {
  customPalette,
  ACCENT_PRESETS,
  ACCENT_SLUGS,
  DEFAULT_PRESET_FOR_MODE,
  SCHEME_OF,
  THEME_MODES,
  THEME_SLUGS,
  effectiveAccent,
  normalizeAccent,
  resolveScheme,
  resolveThemeState,
  systemSchemeOf,
};
