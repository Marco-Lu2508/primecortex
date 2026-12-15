// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { $, safeLocalGet, safeLocalSet, setThemeState, setUserPickedTheme, themeState, userPickedTheme } from "./state.js";
import { SCHEME_OF, resolveThemeState } from "./theme-model.js";

// --- Themes, Providers, Workspace Files & Knowledge Graph ---
const WEB_THEMES = {
  "copper-graphite": {
    scheme: "dark", bg: "#0f0f11", rail: "#131316", drawer: "#131316", panel: "#121215", elev: "#18181c", menu: "#1e1e23",
    segActive: "#25252b", segShadow: "0 1px 2px rgba(0,0,0,0.35), inset 0 1px 0 rgba(255,255,255,0.06)",
    track: "rgba(255,255,255,0.05)", hover: "rgba(255,255,255,0.055)", active: "rgba(255,255,255,0.09)",
    border: "rgba(255,255,255,0.075)", borderStrong: "rgba(255,255,255,0.14)",
    text: "#f2f2f5", textDim: "#aeaeb8", muted: "#8b8b98", accent: "#d97a4a", accentHover: "#e58c5c", onAccent: "#200f06",
    btnBg: "#1c1c21", inputBg: "#141418",
    btnShadow: "inset 0 0 0 1px rgba(255,255,255,0.08)",
    btnHover: "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(255,255,255,0.02) 100%)",
    inputShadow: "inset 0 0 0 1px rgba(255,255,255,0.09)",
    shadow: "inset 0 0 0 1px rgba(255,255,255,0.09), 0 14px 40px -16px rgba(0,0,0,0.72)",
    menuShadow: "0 0 0 1px rgba(255,255,255,0.10), 0 18px 48px -12px rgba(0,0,0,0.80)",
    label: "Obsidian",
  },
  "paper-light": {
    scheme: "light", bg: "#faf9f5", rail: "#f0eee6", drawer: "#f0eee6", panel: "#f4f2eb", elev: "#ffffff", menu: "#ffffff",
    segActive: "#ffffff", segShadow: "0 1px 3px rgba(42,37,29,0.10), inset 0 0 0 1px rgba(42,37,29,0.08)",
    track: "rgba(42,37,29,0.06)", hover: "rgba(42,37,29,0.055)", active: "rgba(42,37,29,0.095)",
    border: "rgba(42,37,29,0.10)", borderStrong: "rgba(42,37,29,0.18)",
    text: "#22201c", textDim: "#524f48", muted: "#6b675e", accent: "#a94f28", accentHover: "#9a4a24", onAccent: "#ffffff",
    btnBg: "#ffffff", inputBg: "#ffffff",
    btnShadow: "0 1px 2px rgba(42,37,29,0.07), inset 0 0 0 1px rgba(42,37,29,0.14)",
    btnHover: "linear-gradient(180deg, rgba(42,37,29,0.01) 0%, rgba(42,37,29,0.04) 100%)",
    inputShadow: "inset 0 1px 2px rgba(42,37,29,0.04), inset 0 0 0 1px rgba(42,37,29,0.14)",
    shadow: "inset 0 0 0 1px rgba(42,37,29,0.11), 0 8px 24px -10px rgba(42,37,29,0.11), 0 1px 3px rgba(42,37,29,0.04)",
    menuShadow: "0 0 0 1px rgba(42,37,29,0.10), 0 14px 36px -10px rgba(42,37,29,0.16), 0 2px 6px rgba(42,37,29,0.05)",
    label: "Light",
  },
  "tokyo-night": {
    scheme: "dark", bg: "#161722", rail: "#10111a", drawer: "#10111a", panel: "#191b28", elev: "#1e2030", menu: "#23263a",
    segActive: "#2e324a", track: "rgba(255,255,255,0.055)", hover: "rgba(255,255,255,0.06)", active: "rgba(255,255,255,0.095)",
    border: "rgba(255,255,255,0.09)", borderStrong: "rgba(255,255,255,0.16)",
    text: "#e6eaf5", textDim: "#a9b1d6", muted: "#8b93b8", accent: "#7aa2f7", accentHover: "#8eb2ff", onAccent: "#10111a",
    btnBg: "#232638", btnShadow: "0 1px 1px rgba(0,0,0,0.45), inset 0 1px 0 rgba(255,255,255,0.07), inset 0 0 0 1px rgba(255,255,255,0.09)",
    btnHover: "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(255,255,255,0.02) 100%)",
    inputShadow: "inset 0 1px 2px rgba(0,0,0,0.22), inset 0 0 0 1px rgba(255,255,255,0.09)",
    shadow: "0 0 0 1px rgba(255,255,255,0.09), 0 14px 36px -12px rgba(0,0,0,0.58)",
    menuShadow: "0 0 0 1px rgba(255,255,255,0.10), 0 16px 40px -12px rgba(0,0,0,0.7)", label: "Tokyo",
  },
  "catppuccin-mocha": {
    scheme: "dark", bg: "#1e1e2e", rail: "#151521", drawer: "#151521", panel: "#212134", elev: "#26263a", menu: "#2a2a40",
    segActive: "#363650", track: "rgba(255,255,255,0.055)", hover: "rgba(255,255,255,0.06)", active: "rgba(255,255,255,0.095)",
    border: "rgba(255,255,255,0.09)", borderStrong: "rgba(255,255,255,0.16)",
    text: "#cdd6f4", textDim: "#a6adc8", muted: "#9aa0b8", accent: "#b48ead", accentHover: "#c59fbe", onAccent: "#17121f",
    btnBg: "#2c2c42", btnShadow: "0 1px 1px rgba(0,0,0,0.45), inset 0 1px 0 rgba(255,255,255,0.07), inset 0 0 0 1px rgba(255,255,255,0.09)",
    btnHover: "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(255,255,255,0.02) 100%)",
    inputShadow: "inset 0 1px 2px rgba(0,0,0,0.22), inset 0 0 0 1px rgba(255,255,255,0.09)",
    shadow: "0 0 0 1px rgba(255,255,255,0.09), 0 14px 36px -12px rgba(0,0,0,0.58)",
    menuShadow: "0 0 0 1px rgba(255,255,255,0.10), 0 16px 40px -12px rgba(0,0,0,0.7)", label: "Mocha",
  },
  "gruvbox-dark": {
    scheme: "dark", bg: "#1d2021", rail: "#151718", drawer: "#151718", panel: "#222526", elev: "#282828", menu: "#2e2c2b",
    segActive: "#3c3836", track: "rgba(255,255,255,0.055)", hover: "rgba(255,255,255,0.06)", active: "rgba(255,255,255,0.095)",
    border: "rgba(255,255,255,0.09)", borderStrong: "rgba(255,255,255,0.16)",
    text: "#ebdbb2", textDim: "#bdae93", muted: "#a89a83", accent: "#e56d1c", accentHover: "#f07f2e", onAccent: "#2a1400",
    btnBg: "#32302f", btnShadow: "0 1px 1px rgba(0,0,0,0.45), inset 0 1px 0 rgba(255,255,255,0.07), inset 0 0 0 1px rgba(255,255,255,0.09)",
    btnHover: "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(255,255,255,0.02) 100%)",
    inputShadow: "inset 0 1px 2px rgba(0,0,0,0.22), inset 0 0 0 1px rgba(255,255,255,0.09)",
    shadow: "0 0 0 1px rgba(255,255,255,0.09), 0 14px 36px -12px rgba(0,0,0,0.58)",
    menuShadow: "0 0 0 1px rgba(255,255,255,0.10), 0 16px 40px -12px rgba(0,0,0,0.7)", label: "Gruvbox",
  },
  "monochrome": {
    scheme: "dark", bg: "#121212", rail: "#0a0a0a", drawer: "#0a0a0a", panel: "#161616", elev: "#1b1b1b", menu: "#202020",
    segActive: "#2e2e2e", track: "rgba(255,255,255,0.055)", hover: "rgba(255,255,255,0.06)", active: "rgba(255,255,255,0.095)",
    border: "rgba(255,255,255,0.095)", borderStrong: "rgba(255,255,255,0.16)",
    text: "#f0f0f0", textDim: "#b0b0b0", muted: "#9a9a9a", accent: "#e5e5e5", accentHover: "#ffffff", onAccent: "#121212",
    btnBg: "#222222", btnShadow: "0 1px 1px rgba(0,0,0,0.45), inset 0 1px 0 rgba(255,255,255,0.07), inset 0 0 0 1px rgba(255,255,255,0.095)",
    btnHover: "linear-gradient(180deg, rgba(255,255,255,0.06) 0%, rgba(255,255,255,0.02) 100%)",
    inputShadow: "inset 0 1px 2px rgba(0,0,0,0.22), inset 0 0 0 1px rgba(255,255,255,0.095)",
    shadow: "0 0 0 1px rgba(255,255,255,0.095), 0 14px 36px -12px rgba(0,0,0,0.58)",
    menuShadow: "0 0 0 1px rgba(255,255,255,0.10), 0 16px 40px -12px rgba(0,0,0,0.7)", label: "Mono",
  },
};
const THEME_CACHE_KEY = "pc-theme-state-v1";
const ACCENT_PROPS = ["--accent", "--accent-hover", "--primary", "--primary-hover", "--accent-soft", "--primary-soft", "--on-accent", "--on-primary"];

function systemPrefersLight() {
  try { return !!(window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches); } catch (_) { return false; }
}
function cacheThemeState(state) {
  safeLocalSet(THEME_CACHE_KEY, JSON.stringify({ mode: state.mode, preset: state.preset, accent: state.accent }));
}
function readCachedThemeState() {
  try { const raw = safeLocalGet(THEME_CACHE_KEY); return raw ? JSON.parse(raw) : null; } catch (_) { return null; }
}

// Surface tokens come from the preset table (inline). Accent tokens are
// NOT set inline when an accent override is active: removing them lets
// the per-scheme CSS pairs under [data-accent] in css/theme.css govern,
// so a preset switch or mode switch recolors the accent live (F1).
function applyPresetSurfaces(t, accentOverride) {
  const r = document.documentElement.style;
  r.setProperty("--bg", t.bg);
  r.setProperty("--bg-rail", t.rail);
  r.setProperty("--bg-drawer", t.drawer);
  r.setProperty("--bg-panel", t.panel || t.drawer);
  r.setProperty("--bg-elev", t.elev);
  r.setProperty("--bg-menu", t.menu || t.elev);
  r.setProperty("--bg-seg-active", t.segActive || t.elev);
  r.setProperty("--seg-active-shadow", t.segShadow || "0 1px 2px rgba(0,0,0,0.28), inset 0 1px 0 rgba(255,250,240,0.08)");
  r.setProperty("--bg-track", t.track || "rgba(255,255,255,0.055)");
  r.setProperty("--bg-hover", t.hover);
  r.setProperty("--bg-active", t.active);
  r.setProperty("--border", t.border);
  r.setProperty("--border-strong", t.borderStrong);
  r.setProperty("--text", t.text);
  r.setProperty("--text-dim", t.textDim);
  r.setProperty("--muted", t.muted);
  if (accentOverride) {
    for (const prop of ACCENT_PROPS) r.removeProperty(prop);
  } else {
    r.setProperty("--accent", t.accent);
    r.setProperty("--accent-hover", t.accentHover || t.accent);
    r.setProperty("--primary", t.accent);
    r.setProperty("--primary-hover", t.accentHover || t.accent);
    r.setProperty("--accent-soft", `color-mix(in oklab, ${t.accent} 16%, transparent)`);
    r.setProperty("--primary-soft", `color-mix(in oklab, ${t.accent} 16%, transparent)`);
    r.setProperty("--on-accent", t.onAccent || "#0f0f11");
    r.setProperty("--on-primary", t.onAccent || "#0f0f11");
  }
  r.setProperty("--text-2", t.textDim);
  r.setProperty("--text-3", t.muted);
  r.setProperty("--bg-2", t.elev);
  r.setProperty("--btn-neutral-bg", t.btnBg || t.elev);
  r.setProperty("--input-bg", t.inputBg || t.elev);
  r.setProperty("--btn-neutral-shadow", t.btnShadow || "inset 0 0 0 1px var(--border)");
  r.setProperty("--btn-neutral-hover", t.btnHover || "none");
  r.setProperty("--input-shadow", t.inputShadow || "inset 0 0 0 1px var(--border)");
  r.setProperty("--shadow-composer", t.shadow);
  r.setProperty("--shadow-menu", t.menuShadow || t.shadow);
}

function syncThemeControls(state, t) {
  if ($("theme-select")) $("theme-select").value = state.preset;
  if ($("theme-label")) $("theme-label").textContent = t.label || "Dark";
  if ($("theme-icon") && $("theme-icon").innerHTML !== undefined) {
    $("theme-icon").innerHTML = state.scheme === "light"
      ? '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="m4.93 4.93 1.41 1.41"/><path d="m17.66 17.66 1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/></svg>'
      : '<svg viewBox="0 0 24 24"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>';
  }
  if ($("set-theme")) $("set-theme").value = state.mode;
  if ($("set-theme-preset")) $("set-theme-preset").value = state.preset;
  if ($("set-accent")) $("set-accent").value = state.accent || "";
  document.querySelectorAll(".theme-opt").forEach((el) => el.classList.toggle("active", el.dataset.theme === state.preset));
}

async function persistThemeState(state) {
  try {
    await apiFetch("/api/settings/theme", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ theme_mode: state.mode, theme_preset: state.preset, accent_color: state.accent }),
    });
  } catch (_) {}
}

// Single entry point for every theme control (sidebar picker, settings
// selects, server hydration, harness live updates). `partial` may carry
// mode/preset/accent (or legacy theme/theme_preset/accent_color keys).
function applyThemeState(partial, opts = {}) {
  const merged = { ...themeState, ...(partial || {}) };
  const presetPicked = partial && (partial.preset || partial.theme_preset);
  const modePicked = partial && ("mode" in partial || "theme_mode" in partial || "theme" in partial);
  if (presetPicked && !modePicked) merged.mode = SCHEME_OF[merged.preset || merged.theme_preset] || merged.mode;
  const state = resolveThemeState(merged, systemPrefersLight());
  const t = WEB_THEMES[state.preset] || WEB_THEMES["copper-graphite"];
  const docEl = document.documentElement;
  docEl.classList.add("theme-switching");
  docEl.dataset.theme = state.scheme;
  docEl.dataset.preset = state.preset;
  if (state.accent) docEl.dataset.accent = state.accent; else delete docEl.dataset.accent;
  docEl.style.colorScheme = state.scheme;
  applyPresetSurfaces(t, !!state.accent);
  setThemeState(state);
  syncThemeControls(state, t);
  void docEl.offsetHeight;
  if (typeof requestAnimationFrame === "function") {
    requestAnimationFrame(() => requestAnimationFrame(() => docEl.classList.remove("theme-switching")));
  } else {
    docEl.classList.remove("theme-switching");
  }
  cacheThemeState(state);
  if (window.pcAppSettings) {
    window.pcAppSettings.theme = state.mode;
    window.pcAppSettings.theme_mode = state.mode;
    window.pcAppSettings.theme_preset = state.preset;
    window.pcAppSettings.accent_color = state.accent;
  }
  if (opts.persist) void persistThemeState(state);
  return state;
}

// Compat shim: a bare slug means "this preset" (scheme follows it).
function applyWebTheme(slug, opts = {}) {
  return applyThemeState({ preset: slug }, opts);
}

async function loadThemeStateFromServer() {
  try {
    const r = await apiFetch("/api/settings");
    if (!r.ok) return;
    const d = await r.json();
    const s = d.settings || {};
    if (userPickedTheme) return;
    applyThemeState({ mode: s.theme_mode || s.theme, preset: s.theme_preset, accent: s.accent_color }, { persist: false });
  } catch (_) {}
}

// System mode follows the OS live, without a reload.
try {
  const mq = window.matchMedia && window.matchMedia("(prefers-color-scheme: light)");
  if (mq && mq.addEventListener) {
    mq.addEventListener("change", () => {
      if (themeState.mode === "system") applyThemeState({ preset: "" }, { persist: false });
    });
  }
} catch (_) {}

$("theme-trigger")?.addEventListener("click", (e) => {
  e.stopPropagation();
  $("theme-popover")?.classList.toggle("open");
});
document.addEventListener("click", (e) => {
  if (!e.target.closest("#theme-popover") && !e.target.closest("#theme-trigger")) {
    $("theme-popover")?.classList.remove("open");
  }
});
for (const opt of document.querySelectorAll(".theme-opt")) {
  opt.addEventListener("click", () => {
    const theme = opt.dataset.theme;
    setUserPickedTheme(theme);
    applyThemeState({ preset: theme }, { persist: true });
    $("theme-popover")?.classList.remove("open");
  });
}
$("theme-select")?.addEventListener("change", () => {
  const theme = $("theme-select").value;
  setUserPickedTheme(theme);
  applyThemeState({ preset: theme }, { persist: true });
});
$("set-theme")?.addEventListener("change", () => {
  setUserPickedTheme($("set-theme").value);
  applyThemeState({ mode: $("set-theme").value, preset: "" }, { persist: true });
});
$("set-theme-preset")?.addEventListener("change", () => {
  setUserPickedTheme($("set-theme-preset").value);
  applyThemeState({ preset: $("set-theme-preset").value }, { persist: true });
});
$("set-accent")?.addEventListener("change", () => {
  applyThemeState({ accent: $("set-accent").value }, { persist: true });
});

// Boot: apply the guarded cache immediately (no flash on reload), then
// reconcile with the persisted server state. Storage may be denied;
// the server store is the source of truth either way.
{
  const cached = readCachedThemeState();
  if (cached) applyThemeState(cached, { persist: false });
  void loadThemeStateFromServer();
}
export { WEB_THEMES, applyThemeState, applyWebTheme, persistThemeState };
