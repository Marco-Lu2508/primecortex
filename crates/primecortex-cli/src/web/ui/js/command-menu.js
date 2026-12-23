// ChatGPT-parity extras: unified model+effort control wiring,
// Ctrl+K command menu, Ctrl+/ shortcut list with editable bindings,
// Esc/Enter approval keys, skydive sidebar button, split/full panel
// view toggles, settings pc-switch + theme segment sync, font selects.
// Bindings persist in localStorage; defaults follow commands.md (Linux/Windows).
import { activateView } from "./core-views.js";
import { t } from "./i18n.js";
import { $, setCurrentLang, themeState } from "./state.js";
import { applyThemeState } from "./themes.js";
import { openSplitPane, closeSplitPane } from "./split-pane.js";

const BIND_KEY = "pc-keybindings-v1";
const CMD_DEFS = [
  { id: "new-chat", def: "Ctrl+N", run: () => $("new-session")?.click() },
  { id: "search-chats", def: "Ctrl+K", run: () => openCmdk() },
  { id: "open-settings", def: "Ctrl+,", run: () => activateView("general-settings") },
  { id: "keyboard-shortcuts", def: "Ctrl+/", run: () => openShortcuts() },
  { id: "toggle-sidebar", def: "Ctrl+B", run: () => $("sidebar-collapse")?.click() },
  { id: "toggle-panel", def: "Ctrl+Shift+B", run: () => togglePanelCycle() },
  { id: "full-view", def: "Ctrl+Shift+F", run: () => toggleFullView() },
  { id: "select-effort", def: "Ctrl+Shift+M", run: () => { $("model-control-btn")?.click(); setTimeout(() => $("effort-cycle")?.focus(), 60); } },
  { id: "open-browser-tab", def: "Ctrl+T", run: () => { activateView("chat"); openSplitPane("browser"); } },
  { id: "focus-address-bar", def: "Ctrl+L", run: () => { activateView("chat"); openSplitPane("browser"); setTimeout(() => $("split-b-url")?.focus(), 60); } },
  { id: "back-to-chat", def: "Ctrl+Alt+B", run: () => activateView("chat") },
];
let bindings = {};
try { bindings = JSON.parse(localStorage.getItem(BIND_KEY) || "{}") || {}; } catch (_) { bindings = {}; }
function bindFor(id) { return bindings[id] || (CMD_DEFS.find((c) => c.id === id) || {}).def || ""; }
function saveBindings() { try { localStorage.setItem(BIND_KEY, JSON.stringify(bindings)); } catch (_) {} }
function comboOf(ev) {
  const parts = [];
  if (ev.ctrlKey || ev.metaKey) parts.push("Ctrl");
  if (ev.altKey) parts.push("Alt");
  if (ev.shiftKey) parts.push("Shift");
  let k = ev.key;
  if (k === " ") k = "Space";
  if (/^[a-z]$/i.test(k)) k = k.toUpperCase();
  if (k.length === 1 || ["Enter","Escape","Tab","ArrowLeft","ArrowRight","ArrowUp","ArrowDown","Backspace"].includes(k)) parts.push(k);
  return parts.join("+");
}
function matchesCombo(ev, combo) { return !!combo && comboOf(ev).toLowerCase() === combo.toLowerCase(); }

function togglePanelCycle() {
  const insp = $("codeg-inspector");
  if (!insp || !insp.classList.contains("open")) { activateView("chat"); openSplitPane("browser"); return; }
  if (insp.classList.contains("fullscreen")) { insp.classList.remove("fullscreen"); $("split-fullscreen")?.setAttribute("aria-pressed", "false"); return; }
  closeSplitPane();
}
function toggleFullView() {
  const insp = $("codeg-inspector");
  if (!insp) return;
  if (!insp.classList.contains("open")) { activateView("chat"); openSplitPane("browser"); }
  insp.classList.toggle("fullscreen");
  $("split-fullscreen")?.setAttribute("aria-pressed", insp.classList.contains("fullscreen") ? "true" : "false");
}

// Unified model control: effort popover lives inside the model picker
// footer. The old #effort-cycle button (hidden) still receives clicks
// from the inline effort rows; the visible button syncs its label.
function syncModelControlLabel() {
  const btn = $("model-control-btn");
  const eff = $("model-control-effort");
  const lbl = $("effort-label")?.textContent || "";
  if (eff) eff.textContent = lbl ? ` · ${lbl}` : "";
  if (btn) btn.setAttribute("aria-expanded", $("model-picker-popover")?.classList.contains("open") ? "true" : "false");
}
const labelObs = new MutationObserver(syncModelControlLabel);
const lblEl = $("effort-label");
if (lblEl) labelObs.observe(lblEl, { childList: true, characterData: true, subtree: true });

// Approval keys: Enter approves, Esc declines the first open approval.
document.addEventListener("keydown", (ev) => {
  const card = document.querySelector(".approval");
  if (!card) return;
  if (ev.key === "Enter") {
    const approveBtn = card.querySelector(".approval-allow-btn") || card.querySelector(".btn.accent");
    if (approveBtn) { ev.preventDefault(); approveBtn.click(); }
  } else if (ev.key === "Escape") {
    const denyBtn = card.querySelector(".approval-cancel-btn");
    if (denyBtn) { ev.preventDefault(); denyBtn.click(); }
  }
}, true);

// Skydive beside the profile row (visible when native control exists).
(function mirrorSkydiveBtn() {
  const src = $("skydive-btn");
  const dst = $("pc-skydive-sidebar-btn");
  if (!src || !dst) return;
  const sync = () => { dst.style.display = src.style.display === "none" ? "none" : ""; };
  new MutationObserver(sync).observe(src, { attributes: true, attributeFilter: ["style", "class"] });
  sync();
  dst.addEventListener("click", () => src.click());
})();

// Panel split/full/fullscreen toggles.
$("split-split-view")?.addEventListener("click", () => {
  const insp = $("codeg-inspector");
  insp?.classList.remove("fullscreen");
  if (insp && !insp.classList.contains("open")) { activateView("chat"); openSplitPane("browser"); }
  $("split-fullscreen")?.setAttribute("aria-pressed", "false");
});
$("split-full-view")?.addEventListener("click", () => toggleFullView());
$("split-fullscreen")?.setAttribute("aria-pressed", "false");
$("split-fullscreen")?.addEventListener("click", () => {
  requestAnimationFrame(() => $("split-fullscreen")?.setAttribute("aria-pressed", $("codeg-inspector")?.classList.contains("fullscreen") ? "true" : "false"));
});

// Settings: pc-switch buttons mirror their hidden checkboxes.
function syncSwitches() {
  document.querySelectorAll("[data-pc-switch-for]").forEach((btn) => {
    const inp = $(btn.dataset.pcSwitchFor);
    if (inp) btn.setAttribute("aria-checked", inp.checked ? "true" : "false");
  });
}
document.querySelectorAll("[data-pc-switch-for]").forEach((btn) => {
  btn.addEventListener("click", () => {
    const inp = $(btn.dataset.pcSwitchFor);
    if (!inp) return;
    inp.checked = !inp.checked;
    inp.dispatchEvent(new Event("change", { bubbles: true }));
    btn.setAttribute("aria-checked", inp.checked ? "true" : "false");
  });
});
new MutationObserver(syncSwitches).observe(document.body, { attributes: true, subtree: true, attributeFilter: ["checked"] });
syncSwitches();
setTimeout(syncSwitches, 800);

// Settings: theme segmented control mirrors #set-theme.
function syncThemeSeg() {
  const mode = $("set-theme")?.value || themeState.mode || "dark";
  document.querySelectorAll("[data-theme-mode]").forEach((b) => b.classList.toggle("active", b.dataset.themeMode === mode));
}
document.querySelectorAll("[data-theme-mode]").forEach((b) => {
  b.addEventListener("click", () => {
    const sel = $("set-theme");
    if (sel) sel.value = b.dataset.themeMode;
    applyThemeState({ mode: b.dataset.themeMode, preset: "" }, { persist: true });
    syncThemeSeg();
  });
});
new MutationObserver(syncThemeSeg).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme", "data-preset"] });
syncThemeSeg();

// Settings: UI / code font selects (local fonts; empty = theme default).
function applyFonts() {
  const ui = $("set-ui-font")?.value || "";
  const code = $("set-code-font")?.value || "";
  document.documentElement.style.setProperty("--font", ui === "system" ? "system-ui, sans-serif" : ui === "inter" ? 'Inter, system-ui, sans-serif' : "");
  document.documentElement.style.setProperty("--mono", code === "system" ? "ui-monospace, Menlo, Consolas, monospace" : code === "jetbrains" ? '"JetBrains Mono", ui-monospace, monospace' : "");
  const body = { theme_background: "", ui_font: ui, code_font: code };
  try { localStorage.setItem("pc-fonts-v1", JSON.stringify(body)); } catch (_) {}
  fetch("/api/settings/theme", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ui_font: ui, code_font: code }) }).catch(() => {});
}
$("set-ui-font")?.addEventListener("change", applyFonts);
$("set-code-font")?.addEventListener("change", applyFonts);
try {
  const saved = JSON.parse(localStorage.getItem("pc-fonts-v1") || "{}");
  if (saved.ui_font && $("set-ui-font")) $("set-ui-font").value = saved.ui_font;
  if (saved.code_font && $("set-code-font")) $("set-code-font").value = saved.code_font;
  if (saved.ui_font || saved.code_font) applyFonts();
} catch (_) {}

// Language + theme controls live in the profile menu area: show the
// sidebar extra row when the profile button is activated via settings.
$("profile-settings-btn")?.addEventListener("click", () => {
  const extra = $("sidebar-extra-controls");
  if (extra) extra.style.display = extra.style.display === "flex" ? "none" : "flex";
});

// ---- Command menu (Ctrl+K) ----
function ensureDialogs() {
  if ($("pc-cmdk-backdrop")) return;
  const wrap = document.createElement("div");
  wrap.innerHTML = `
  <div id="pc-cmdk-backdrop" role="dialog" aria-modal="true" aria-label="Command menu">
    <div class="pc-dialog pc-cmdk-card">
      <input id="pc-cmdk-input" class="pc-cmdk-input" type="search" autocomplete="off">
      <div id="pc-cmdk-list" class="pc-cmdk-list" role="listbox"></div>
    </div>
  </div>
  <div id="pc-shortcuts-backdrop" role="dialog" aria-modal="true" aria-label="Keyboard shortcuts">
    <div class="pc-dialog pc-cmdk-card" style="padding:16px 18px;">
      <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;margin-bottom:8px;">
        <strong data-i18n="keyboard_shortcuts_title">Keyboard shortcuts</strong>
        <button id="pc-shortcuts-close" class="btn ghost icon-only" type="button" aria-label="Close">×</button>
      </div>
      <div id="pc-shortcuts-list"></div>
      <div style="display:flex;gap:8px;justify-content:flex-end;margin-top:12px;">
        <button id="pc-bindings-reset" class="btn secondary" type="button">Reset bindings</button>
        <button id="pc-shortcuts-done" class="btn accent" type="button">Done</button>
      </div>
    </div>
  </div>`;
  document.body.appendChild(wrap);
  $("pc-cmdk-input").placeholder = t("dyn_command_search_ph");
  $("pc-cmdk-backdrop").addEventListener("click", (e) => { if (e.target === e.currentTarget) closeCmdk(); });
  $("pc-shortcuts-backdrop").addEventListener("click", (e) => { if (e.target === e.currentTarget) closeShortcuts(); });
  $("pc-shortcuts-close")?.addEventListener("click", closeShortcuts);
  $("pc-shortcuts-done")?.addEventListener("click", closeShortcuts);
  $("pc-bindings-reset")?.addEventListener("click", () => { bindings = {}; saveBindings(); renderShortcuts(); });
  $("pc-cmdk-input").addEventListener("input", renderCmdk);
  $("pc-cmdk-input").addEventListener("keydown", (ev) => {
    const items = Array.from(document.querySelectorAll(".pc-cmdk-item"));
    const idx = items.findIndex((el) => el.classList.contains("active"));
    if (ev.key === "ArrowDown") { ev.preventDefault(); items[(idx + 1) % items.length]?.click(); setCmdkActive((idx + 1) % items.length); }
    else if (ev.key === "ArrowUp") { ev.preventDefault(); const n = (idx - 1 + items.length) % items.length; setCmdkActive(n); }
    else if (ev.key === "Enter") { ev.preventDefault(); items[idx]?.click(); }
    else if (ev.key === "Escape") { ev.preventDefault(); closeCmdk(); }
  });
}
function setCmdkActive(i) {
  document.querySelectorAll(".pc-cmdk-item").forEach((el, j) => el.classList.toggle("active", j === i));
}
function cmdkEntries() {
  const views = [["chat","dyn_cmd_chat"],["general-settings","dyn_cmd_settings"],["providers","dyn_cmd_providers"],["plugins","dyn_cmd_plugins"],["files","dyn_cmd_files"],["terminal","dyn_cmd_terminal"],["memory","dyn_cmd_memory"],["skills","dyn_cmd_skills"],["routines","dyn_cmd_routines"],["audit","dyn_cmd_audit"]];
  const out = views.map(([v, k]) => ({ label: t(k), hint: bindLabelForView(v), run: () => activateView(v) }));
  out.push({ label: t("dyn_cmd_new_chat"), hint: bindFor("new-chat"), run: () => $("new-session")?.click() });
  out.push({ label: t("dyn_cmd_search"), hint: bindFor("search-chats"), run: () => { $("focus-search")?.click(); } });
  out.push({ label: t("dyn_cmd_shortcuts"), hint: bindFor("keyboard-shortcuts"), run: () => openShortcuts() });
  out.push({ label: t("dyn_cmd_toggle_panel"), hint: bindFor("toggle-panel"), run: () => togglePanelCycle() });
  out.push({ label: t("dyn_cmd_full_view"), hint: bindFor("full-view"), run: () => toggleFullView() });
  return out;
}
function bindLabelForView() { return ""; }
function renderCmdk() {
  const q = ($("pc-cmdk-input")?.value || "").toLowerCase();
  const list = $("pc-cmdk-list");
  if (!list) return;
  const entries = cmdkEntries().filter((e) => !q || e.label.toLowerCase().includes(q));
  list.innerHTML = entries.length ? "" : `<div class="pc-cmdk-empty">${t("dyn_cmd_no_match")}</div>`;
  entries.forEach((e, i) => {
    const b = document.createElement("button");
    b.type = "button"; b.className = "pc-cmdk-item" + (i === 0 ? " active" : ""); b.setAttribute("role", "option");
    b.innerHTML = `<span></span><span class="pc-cmdk-hint"></span>`;
    b.querySelector("span").textContent = e.label;
    b.querySelector(".pc-cmdk-hint").textContent = e.hint || "";
    b.addEventListener("click", () => { closeCmdk(); e.run(); });
    b.addEventListener("mouseenter", () => setCmdkActive(i));
    list.appendChild(b);
  });
}
function openCmdk() { ensureDialogs(); renderCmdk(); $("pc-cmdk-backdrop").classList.add("open"); $("pc-cmdk-input").value = ""; renderCmdk(); setTimeout(() => $("pc-cmdk-input")?.focus(), 20); }
function closeCmdk() { $("pc-cmdk-backdrop")?.classList.remove("open"); }
function renderShortcuts() {
  const list = $("pc-shortcuts-list");
  if (!list) return;
  list.innerHTML = "";
  for (const c of CMD_DEFS) {
    const row = document.createElement("div");
    row.className = "pc-shortcut-row";
    const desc = document.createElement("span");
    const scKey = "dyn_sc_" + c.id.replace(/-/g, "_");
    desc.textContent = t(scKey) === scKey ? c.id : t(scKey);
    const btn = document.createElement("button");
    btn.type = "button"; btn.className = "pc-kbd pc-kbd-btn"; btn.dataset.bindFor = c.id; btn.textContent = bindFor(c.id);
    btn.title = "Click, then press a key combination";
    btn.addEventListener("click", () => listenBind(btn, c.id));
    row.append(desc, btn);
    list.appendChild(row);
  }
  const close = $("pc-shortcuts-close"); if (close) close.setAttribute("aria-label", t("dyn_close_word"));
  const done = $("pc-shortcuts-done"); if (done) done.textContent = t("dyn_done_word");
  const reset = $("pc-bindings-reset"); if (reset) reset.textContent = t("dyn_reset_bindings");
}
function listenBind(btn, id) {
  btn.classList.add("listening");
  btn.textContent = "…";
  const handler = (ev) => {
    ev.preventDefault(); ev.stopPropagation();
    document.removeEventListener("keydown", handler, true);
    btn.classList.remove("listening");
    if (ev.key !== "Escape") { bindings[id] = comboOf(ev); saveBindings(); }
    btn.textContent = bindFor(id);
  };
  document.addEventListener("keydown", handler, true);
}
function openShortcuts() { ensureDialogs(); renderShortcuts(); $("pc-shortcuts-backdrop").classList.add("open"); }
function closeShortcuts() { $("pc-shortcuts-backdrop")?.classList.remove("open"); }

document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape") { closeCmdk(); closeShortcuts(); return; }
  const inField = /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName || "");
  for (const c of CMD_DEFS) {
    if (matchesCombo(ev, bindFor(c.id))) {
      if (c.id === "focus-address-bar" && !inField) continue;
      ev.preventDefault();
      c.run();
      return;
    }
  }
}, true);

// Plus menu: attach + mention in one popover (ids attach-file-btn /
// attach-mention keep their behaviour; the visible + toggles both).
$("attach-mention")?.addEventListener("click", (ev) => {
  ev.stopPropagation();
  const pop = $("pc-plus-popover");
  const open = pop?.classList.toggle("open");
  $("attach-mention")?.setAttribute("aria-expanded", open ? "true" : "false");
});
$("plus-attach-item")?.addEventListener("click", () => { $("pc-plus-popover")?.classList.remove("open"); $("attach-file-btn")?.click(); });
$("plus-mention-item")?.addEventListener("click", () => {
  $("pc-plus-popover")?.classList.remove("open");
  const p = $("prompt");
  if (p) { p.focus(); const sep = p.value && !p.value.endsWith(" ") ? " " : ""; p.value += sep + "@"; p.dispatchEvent(new Event("input")); }
});

document.addEventListener("click", (ev) => {
  const pop = $("pc-plus-popover");
  if (pop && pop.classList.contains("open") && !$("plus-menu")?.contains(ev.target)) pop.classList.remove("open");
});
$("model-control-btn")?.addEventListener("click", (ev) => {
  ev.stopPropagation();
  const pop = $("model-picker-popover");
  if (!pop) return;
  const wasOpen = pop.classList.contains("open");
  if (wasOpen) {
    pop.classList.remove("open");
    $("model-control-btn")?.setAttribute("aria-expanded", "false");
    $("provider-pill")?.setAttribute("aria-expanded", "false");
    return;
  }
  // Open paints now; the legacy pill handler (modelpicker.js) fills the
  // list. It computes willOpen from the class, so toggle it closed
  // first and let its own add("open") run, then re-open instantly.
  $("provider-pill")?.click();
  pop.classList.add("open");
  $("model-control-btn")?.setAttribute("aria-expanded", "true");
  setTimeout(() => {
    if (pop.classList.contains("open")) return;
    pop.classList.add("open");
    $("model-control-btn")?.setAttribute("aria-expanded", pop.classList.contains("open") ? "true" : "false");
  }, 60);
});
syncModelControlLabel();

export { bindFor, closeCmdk, openCmdk, openShortcuts };
