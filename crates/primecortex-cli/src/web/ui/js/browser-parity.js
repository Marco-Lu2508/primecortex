// Built-in browser parity (rows B1-B13): address-bar suggestions,
// permission cards, sign-in + takeover bars, site-tools button,
// download-ask, and the shell bridges the native app calls
// (__pcBrowser*). Works in the web UI too (screencast path):
// suggestions, permissions, sign-in and site tools are backend
// features; annotate/adjust needs the native page (see annotate.js).
import { t } from "./i18n.js";
import { escapeHtml } from "./markdown.js";
import { $, currentId, pendingAttachments, setPendingAttachments } from "./state.js";
import { renderAttachmentPreviewBar } from "./attachments.js";
import { nativeBrowser, sendNative } from "./native-browser.js";

const shownPerms = new Map();

function hostOf(url) {
  try { return new URL(url).hostname; } catch { return ""; }
}

async function fetchJson(url, opts) {
  const res = await fetch(url, opts).catch(() => null);
  if (!res || !res.ok) return null;
  return res.json().catch(() => null);
}

// ---- B1: address-bar suggestions (history, else Google) ----
function initSuggestions() {
  const form = $("split-browser-form");
  const input = $("split-b-url");
  if (!form || !input) return;
  const box = document.createElement("div");
  box.id = "pc-browser-suggest";
  box.className = "pc-browser-suggest";
  box.style.display = "none";
  form.style.position = "relative";
  form.appendChild(box);
  let timer = 0;
  let activeIdx = -1;
  input.setAttribute("autocomplete", "off");
  async function refresh() {
    const q = input.value.trim();
    if (!q) { box.style.display = "none"; return; }
    const data = await fetchJson("/api/browser/history?q=" + encodeURIComponent(q) + "&limit=8");
    const entries = data?.entries || [];
    const rows = entries.map((e) => `<button type="button" class="pc-browser-suggest-row" data-url="${escapeHtml(e.url)}"><span class="pc-browser-suggest-title">${escapeHtml(e.title || e.url)}</span><span class="pc-browser-suggest-url">${escapeHtml(e.url)}</span></button>`).join("");
    const searchRow = `<button type="button" class="pc-browser-suggest-row" data-search="${escapeHtml(q)}"><span class="pc-browser-suggest-title">${escapeHtml(t("dyn_browser_search_google", q))}</span><span class="pc-browser-suggest-url">google.com</span></button>`;
    box.innerHTML = rows + searchRow;
    box.style.display = "block";
    activeIdx = -1;
  }
  input.addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(refresh, 120); });
  input.addEventListener("focus", refresh);
  input.addEventListener("blur", () => setTimeout(() => { box.style.display = "none"; }, 180));
  input.addEventListener("keydown", (e) => {
    const rows = [...box.querySelectorAll(".pc-browser-suggest-row")];
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      activeIdx = e.key === "ArrowDown" ? Math.min(rows.length - 1, activeIdx + 1) : Math.max(0, activeIdx - 1);
      rows.forEach((r, i) => r.classList.toggle("active", i === activeIdx));
    } else if (e.key === "Enter" && activeIdx >= 0 && rows[activeIdx]) {
      e.preventDefault();
      pick(rows[activeIdx]);
    }
  });
  box.addEventListener("click", (e) => {
    const row = e.target.closest("[data-url],[data-search]");
    if (row) pick(row);
  });
  function pick(row) {
    const url = row.dataset.url || ("https://www.google.com/search?q=" + encodeURIComponent(row.dataset.search || ""));
    input.value = url;
    box.style.display = "none";
    form.requestSubmit();
  }
}

// ---- B4/B9/B12: permission cards from the hub poll ----
function permLabel(slot, host, label) {
  if (slot === "cdp") return t("dyn_browser_perm_cdp", host);
  if (slot === "history") return t("dyn_browser_perm_history");
  if (slot === "confirm") return t("dyn_browser_perm_confirm", label || "");
  return t("dyn_browser_perm_slot", slot, host);
}

async function answerPerm(id, choice) {
  shownPerms.delete(id);
  document.querySelectorAll(`[data-pc-perm="${CSS.escape(id)}"]`).forEach((el) => el.remove());
  await fetch("/api/sessions/" + encodeURIComponent(currentId || "browser") + "/approve", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ approval_id: id, approved: choice !== "decline", browser_answer: choice }),
  });
}

function renderPermCards(pending) {
  for (const item of pending || []) {
    const bp = item.browser_permission || {};
    const id = item.approval_id || "";
    if (!id || shownPerms.has(id)) continue;
    // Strip the poll-only fields before storing for the card.
    shownPerms.set(id, bp);
    const card = document.createElement("div");
    card.className = "pc-perm-card";
    card.dataset.pcPerm = id;
    card.setAttribute("role", "alert");
    const text = document.createElement("span");
    text.textContent = permLabel(bp.slot || "", bp.host || "", bp.label || "");
    card.appendChild(text);
    const actions = document.createElement("div");
    actions.className = "pc-perm-actions";
    const mk = (choice, label, cls) => {
      const b = document.createElement("button");
      b.type = "button"; b.className = cls; b.textContent = label;
      b.addEventListener("click", () => answerPerm(id, choice));
      actions.appendChild(b);
    };
    if (bp.slot === "history" || bp.slot === "confirm") {
      mk("once", t("dyn_browser_perm_once"), "btn accent");
    } else {
      mk("once", t("dyn_browser_perm_once"), "btn secondary");
      mk("site", t("dyn_browser_perm_site"), "btn secondary");
      mk("all", t("dyn_browser_perm_all"), "btn accent");
    }
    mk("decline", t("dyn_browser_perm_decline"), "btn ghost");
    card.appendChild(actions);
    const host = $("split-browser-stage") || $("transcript");
    if (host && host.id === "split-browser-stage") host.before(card);
    else if ($("transcript")) $("transcript").appendChild(card);
    else document.body.appendChild(card);
    // Native page paints over the stage: hide it while a card shows.
    if (nativeBrowser) sendNative({ type: "browser_bounds", visible: false });
  }
}

async function pollPerms() {
  const url = "/api/browser/permissions/pending" + (currentId ? "?session=" + encodeURIComponent(currentId) : "");
  const data = await fetchJson(url);
  renderPermCards(data?.pending || []);
  // Hide is re-synced by native-browser.js observers once cards go.
}

// ---- B12: sign-in bar + B11: takeover bar (in-page, above stage) ----
function showBar(kind, text, actionLabel, onAction) {
  hideBar(kind);
  const bar = document.createElement("div");
  bar.className = kind === "signin" ? "pc-signin-bar" : "pc-takeover-bar";
  bar.dataset.pcBar = kind;
  bar.setAttribute("role", "status");
  const span = document.createElement("span");
  span.textContent = text;
  const btn = document.createElement("button");
  btn.type = "button"; btn.className = "btn accent"; btn.textContent = actionLabel;
  btn.addEventListener("click", onAction);
  bar.append(span, btn);
  const stage = $("split-browser-stage");
  if (stage) stage.before(bar);
  else document.body.appendChild(bar);
  if (nativeBrowser) sendNative({ type: "browser_bounds", visible: false });
  return bar;
}
function hideBar(kind) {
  document.querySelectorAll(`[data-pc-bar="${kind}"]`).forEach((el) => el.remove());
}

async function signinDone(host) {
  await fetch("/api/browser/signin", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ host, paused: false }),
  }).catch(() => {});
  hideBar("signin");
  if (nativeBrowser) sendNative({ type: "browser_signin_done", host });
}

// ---- B10: site-tools button in the toolbar ----
function initSiteToolsButton() {
  const form = $("split-browser-form");
  if (!form || $("split-b-sitetools")) return;
  const btn = document.createElement("button");
  btn.type = "button"; btn.id = "split-b-sitetools";
  btn.className = "btn ghost icon-only";
  btn.title = t("dyn_browser_site_tools");
  btn.setAttribute("aria-label", t("dyn_browser_site_tools"));
  btn.textContent = "⚙";
  btn.addEventListener("click", async () => {
    const id = window.__pcSplitBrowserId || "shared";
    const res = await fetch("/api/browser/site-tools?id=" + encodeURIComponent(id)).catch(() => null);
    const data = res && res.ok ? await res.json().catch(() => null) : null;
    const tools = data?.tools || [];
    if (!tools.length) {
      showBar("sitetools", t("dyn_browser_site_tools_none"), t("dyn_browser_perm_decline"), () => hideBar("sitetools"));
      return;
    }
    hideBar("sitetools");
    const bar = document.createElement("div");
    bar.className = "pc-perm-card"; bar.dataset.pcBar = "sitetools";
    const wrap = document.createElement("div"); wrap.className = "pc-site-tools";
    for (const tool of tools) {
      const b = document.createElement("button");
      b.type = "button"; b.className = "pc-site-tool-btn";
      b.textContent = tool.title || tool.name;
      b.title = tool.description || tool.name;
      b.addEventListener("click", () => callSiteTool(id, tool.name, bar));
      wrap.appendChild(b);
    }
    bar.appendChild(wrap);
    const stage = $("split-browser-stage");
    if (stage) stage.before(bar); else document.body.appendChild(bar);
    if (nativeBrowser) sendNative({ type: "browser_bounds", visible: false });
  });
  form.appendChild(btn);
}

async function callSiteTool(id, name, bar) {
  hideBar("sitetools");
  const res = await fetch("/api/browser/site-tools/call", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id, name, arguments: {} }),
  }).catch(() => null);
  const data = res && res.ok ? await res.json().catch(() => null) : null;
  const text = data ? JSON.stringify(data.result ?? data).slice(0, 400) : t("dyn_browser_site_tool_failed");
  showBar("sitetools", text, t("dyn_browser_perm_decline"), () => hideBar("sitetools"));
}

// ---- B3: download ask (native only; web uses Chromium's folder) ----
async function downloadAsk() {
  let chosen = null;
  try {
    const picker = window.showDirectoryPicker;
    if (picker) {
      const handle = await picker();
      chosen = handle.name || null;
    }
  } catch { chosen = null; }
  if (chosen) sendNative({ type: "browser_download_answer", path: chosen });
  else sendNative({ type: "browser_download_answer", path: null });
}

// ---- B7/B8: annotations arrive as pendingAttachments ----
async function addAnnotationAttachment(ann) {
  const res = await fetch("/api/attachments", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      filename: "annotation.png", mime_type: "image/png",
      data_base64: (ann.screenshotDataUrl || "").split(",")[1] || "",
    }),
  }).catch(() => null);
  if (!res || !res.ok) return;
  const meta = await res.json().catch(() => null);
  if (!meta) return;
  const summary = [
    t("dyn_browser_annotation_summary"),
    ann.url || "",
    ann.selector ? "selector: " + ann.selector : "",
    ann.text ? "text: " + ann.text : "",
    ann.comment || "",
    ...(ann.adjustments || []).map((a) => `${a.label}: ${a.oldValue} → ${a.newValue}`),
  ].filter(Boolean).join("\n");
  const note = await fetch("/api/attachments", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      filename: "annotation.txt", mime_type: "text/plain",
      data_base64: btoa(unescape(encodeURIComponent(summary))),
    }),
  }).catch(() => null);
  const noteMeta = note && note.ok ? await note.json().catch(() => null) : null;
  const extra = noteMeta ? [noteMeta] : [];
  setPendingAttachments([...pendingAttachments, meta, ...extra]);
  renderAttachmentPreviewBar();
}

// ---- init + shell bridges ----
window.__pcBrowserFocusUrl = () => { $("split-b-url")?.focus(); $("split-b-url")?.select(); };
window.__pcBrowserCopyUrl = async (url) => {
  try { await navigator.clipboard.writeText(url || ""); } catch { /* clipboard may be denied */ }
};
window.__pcBrowserDownloadAsk = () => { void downloadAsk(); };
window.__pcBrowserDownloadSaved = () => {};
window.__pcBrowserSigninDone = (host) => { hideBar("signin"); };
window.__pcBrowserRecordVisit = async (url, title) => {
  if (!url || url === "about:blank") return;
  await fetch("/api/browser/history/record", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ url, title: title || "" }),
  }).catch(() => {});
};


// ---- B11: take over / return control ----
// The agent working in a tab shows a "Take over" button; clicking it
// pauses agent automation on that tab (backend marker) and the
// button becomes "Return control". On the native path the person
// already drives the same WebView2 tab; the marker still stops the
// agent's next tool step from acting (its tools check the marker
// through the store's signin-style pause list is NOT reused here —
// takeover is a UI hint + session flag via the takeover endpoint).
async function setTakeover(on) {
  const id = window.__pcSplitBrowserId || "shared";
  await fetch("/api/browser/takeover", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id, on }),
  }).catch(() => {});
  const btn = $("split-b-takeover");
  if (btn) btn.textContent = on ? t("dyn_browser_return_control") : t("dyn_browser_take_over");
  if (on) showBar("takeover", t("dyn_browser_agent_control") + " — " + t("dyn_browser_take_over"), t("dyn_browser_return_control"), () => setTakeover(false));
  else hideBar("takeover");
}
function initTakeover() {
  const btn = $("split-b-takeover");
  btn?.addEventListener("click", () => {
    const on = btn.textContent !== t("dyn_browser_return_control");
    void setTakeover(on);
  });
  // Watch the agent banner: while it says the agent controls the
  // browser, offer takeover.
  const banner = $("split-agent-banner");
  if (banner) {
    new MutationObserver(() => {
      const working = banner.classList.contains("working") || banner.classList.contains("visible");
      if (btn) btn.style.display = working ? "inline-flex" : "none";
    }).observe(banner, { attributes: true, attributeFilter: ["class"] });
  }
}

// ---- B12: sign-in detection on the web path ----
// A password field on the current page offers the pause: the
// person signs in on the page while the agent holds no screenshots
// or field values (backend-enforced). "I'm done" resumes.
async function checkSigninOffer() {
  const data = await fetchJson("/api/browser/data");
  const paused = data?.signin_paused || [];
  if (paused.length && !document.querySelector('[data-pc-bar="signin"]')) {
    const host = paused[0];
    showBar("signin", t("dyn_browser_signin_text") + " (" + host + ")", t("dyn_browser_signin_done"), () => signinDone(host));
  }
}

// ---- B13: keyboard shortcuts (web path; native uses the shell's
// AcceleratorKeyPressed, which drives the same IPC events) ----
function initShortcuts() {
  document.addEventListener("keydown", (e) => {
    const stage = $("split-browser-stage");
    const inBrowser = document.activeElement === stage || stage?.contains(document.activeElement) || document.activeElement === $("split-b-url");
    if (!inBrowser) return;
    const ctrl = e.ctrlKey || e.metaKey;
    const key = e.key.toLowerCase();
    const fire = (name) => { e.preventDefault(); document.dispatchEvent(new CustomEvent("pc:browser-shortcut", { detail: { name } })); };
    if (ctrl && !e.shiftKey && key === "t") { fire("new_tab"); openNewFromShortcut(); }
    else if (ctrl && !e.shiftKey && key === "w") fire("close_tab");
    else if (ctrl && e.shiftKey && key === "t") fire("reopen_tab");
    else if (ctrl && !e.shiftKey && key === "l") { e.preventDefault(); $("split-b-url")?.focus(); $("split-b-url")?.select(); }
    else if (e.altKey && !ctrl && e.key === "ArrowLeft") fire("back");
    else if (e.altKey && !ctrl && e.key === "ArrowRight") fire("forward");
    else if (ctrl && !e.shiftKey && key === "r") fire("reload");
    else if (ctrl && e.shiftKey && key === "r") fire("reload_hard");
    else if (ctrl && e.shiftKey && key === "c") fire("copy_url");
    else if (ctrl && e.shiftKey && key === ".") { e.preventDefault(); document.dispatchEvent(new CustomEvent("pc:toggle-annotate")); }
  });
}
function openNewFromShortcut() {
  if (nativeBrowser) sendNative({ type: "browser_new_tab", url: "https://www.google.com" });
  else $("split-b-newtab")?.click();
}

function initBrowserParity() {
  initSuggestions();
  initSiteToolsButton();
  initTakeover();
  initShortcuts();
  checkSigninOffer();
  setInterval(checkSigninOffer, 8000);
  pollPerms();
  setInterval(pollPerms, 2500);
  // Annotate toggle (toolbar button + Ctrl+Shift+. via shell event).
  const toggle = () => document.dispatchEvent(new CustomEvent("pc:toggle-annotate"));
  $("split-b-annotate")?.addEventListener("click", toggle);
  document.addEventListener("pc:toggle-annotate", () => {
    // annotate.js (loaded separately) owns the in-page editor; on the
    // web path without a native page it explains which surface works.
    if (!nativeBrowser && !window.__pcAnnotateToggle) {
      showBar("annotate", t("dyn_browser_annotate_web_note"), t("dyn_browser_perm_decline"), () => hideBar("annotate"));
    }
  });
  document.addEventListener("pc:annotation-saved", (e) => {
    void addAnnotationAttachment(e.detail || {});
  });
  // Sign-in pause detection helper for the screencast path: the
  // backend owns the pause state; poll the store view cheaply.
  const stage = $("split-browser-stage");
  if (stage) {
    const obs = new MutationObserver(() => { /* bars re-render via poll */ });
    obs.observe(stage, { childList: true, subtree: true });
  }
}

if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", initBrowserParity);
else initBrowserParity();

export { addAnnotationAttachment, hostOf, renderPermCards, showBar, hideBar, signinDone };
