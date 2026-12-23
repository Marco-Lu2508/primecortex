// Browser panel: address suggestions, permission questions, the sign-in
// and take-over bars, site tools and shortcuts. Annotations are in
// annotate.js, tabs in native-browser.js (desktop app) and split-tabs.js.
import { apiFetch } from "./api.js";
import { t } from "./i18n.js";
import { escapeHtml } from "./markdown.js";
import { $, currentApprovalMode, currentId, splitBrowserId } from "./state.js";
import { nativeBrowser, sendNative } from "./native-browser.js";

const shownPerms = new Map();

function hostOf(url) {
  try { return new URL(url).hostname; } catch { return ""; }
}

async function fetchJson(url, opts) {
  const res = await apiFetch(url, opts).catch(() => null);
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

function removePermCard(id) {
  shownPerms.delete(id);
  document.querySelectorAll(`[data-pc-perm="${CSS.escape(id)}"]`).forEach((el) => el.remove());
}
async function answerPerm(id, choice) {
  removePermCard(id);
  await apiFetch("/api/sessions/" + encodeURIComponent(currentId || "browser") + "/approve", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ approval_id: id, approved: choice !== "decline", browser_answer: choice }),
  });
}

function renderPermCards(pending) {
  // Answered elsewhere, or the turn is over.
  const open = new Set(pending.map((item) => item.approval_id));
  for (const id of [...shownPerms.keys()]) if (!open.has(id)) removePermCard(id);
  for (const item of pending) {
    const bp = item.browser_permission || {};
    const id = item.approval_id || "";
    if (!id || shownPerms.has(id)) continue;
    // Full access switched on while the question was open.
    if (currentApprovalMode === "full_auto" && ["browse", "download", "upload"].includes(bp.slot)) {
      void answerPerm(id, "once");
      continue;
    }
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
    // Beside the page when the browser is open, else in the chat.
    const stage = $("split-browser-stage");
    if (stage?.offsetParent) stage.before(card);
    else { $("transcript").appendChild(card); card.scrollIntoView({ block: "nearest" }); }
  }
}

async function pollPerms() {
  const url = "/api/browser/permissions/pending" + (currentId ? "?session=" + encodeURIComponent(currentId) : "");
  const data = await fetchJson(url);
  if (data) renderPermCards(data.pending || []);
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
  return bar;
}
function hideBar(kind) {
  document.querySelectorAll(`[data-pc-bar="${kind}"]`).forEach((el) => el.remove());
}

async function signinDone(host) {
  await apiFetch("/api/browser/signin", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ host, paused: false }),
  }).catch(() => {});
  hideBar("signin");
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
  btn.innerHTML = '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M14.5 6.5a4 4 0 0 0 5 5L11 20a2.1 2.1 0 0 1-3-3l8.500-8.500"/><path d="M14.500 6.500l3-3"/></svg>';
  btn.addEventListener("click", async () => {
    const id = splitBrowserId || "shared";
    const res = await apiFetch("/api/browser/site-tools?id=" + encodeURIComponent(id)).catch(() => null);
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
  });
  form.appendChild(btn);
}

async function callSiteTool(id, name, bar) {
  hideBar("sitetools");
  const res = await apiFetch("/api/browser/site-tools/call", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id, name, arguments: {} }),
  }).catch(() => null);
  const data = res && res.ok ? await res.json().catch(() => null) : null;
  const text = data ? JSON.stringify(data.result ?? data).slice(0, 400) : t("dyn_browser_site_tool_failed");
  showBar("sitetools", text, t("dyn_browser_perm_decline"), () => hideBar("sitetools"));
}

// ---- init + shell bridges ----
window.__pcBrowserFocusUrl = () => { $("split-b-url")?.focus(); $("split-b-url")?.select(); };
window.__pcBrowserCopyUrl = async (url) => {
  try { await navigator.clipboard.writeText(url || ""); } catch { /* clipboard may be denied */ }
};
window.__pcBrowserRecordVisit = async (url, title) => {
  if (!url || url === "about:blank") return;
  await apiFetch("/api/browser/history/record", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ url, title: title || "" }),
  }).catch(() => {});
};


// ---- Take over: the chat's agent waits while the person drives ----
let takenOver = null;
async function setTakeover(on) {
  const chat = on ? currentId : takenOver;
  if (!chat) return;
  const res = await apiFetch("/api/browser/takeover", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id: chat, on }),
  }).catch(() => null);
  if (!res?.ok) return;
  takenOver = on ? chat : null;
  if ($("split-b-takeover")) $("split-b-takeover").textContent = t(on ? "dyn_browser_return_control" : "dyn_browser_take_over");
  if (on) showBar("takeover", t("dyn_browser_you_control"), t("dyn_browser_return_control"), () => void setTakeover(false));
  else hideBar("takeover");
}
function initTakeover() {
  const btn = $("split-b-takeover");
  const banner = $("split-agent-banner");
  btn?.addEventListener("click", () => void setTakeover(!takenOver));
  if (!btn || !banner) return;
  // Offered while the banner says that the agent works in the browser.
  const sync = () => {
    const working = banner.classList.contains("working") || banner.classList.contains("visible");
    btn.style.display = working || takenOver ? "inline-flex" : "none";
  };
  new MutationObserver(sync).observe(banner, { attributes: true, attributeFilter: ["class"] });
  sync();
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

// ---- Keyboard shortcuts while the panel itself has the focus. The page
// of a native tab has its own (browser.rs in the desktop app). ----
function initShortcuts() {
  const click = (id) => $(id)?.click();
  document.addEventListener("keydown", (e) => {
    const stage = $("split-browser-stage");
    const url = $("split-b-url");
    if (e.repeat || !(stage?.contains(document.activeElement) || document.activeElement === url)) return;
    const ctrl = e.ctrlKey || e.metaKey;
    const combo = (ctrl ? "ctrl+" : "") + (e.altKey ? "alt+" : "") + (e.shiftKey ? "shift+" : "") + e.key.toLowerCase();
    const run = {
      "ctrl+t": () => click("split-b-newtab"),
      "ctrl+l": () => { url?.focus(); url?.select(); },
      "alt+arrowleft": () => click("split-b-back"),
      "alt+arrowright": () => click("split-b-fwd"),
      "ctrl+r": () => click("split-b-reload"),
      "ctrl+shift+r": () => (nativeBrowser ? sendNative({ type: "browser_action", action: "reload_hard" }) : click("split-b-reload")),
      "ctrl+shift+c": () => void window.__pcBrowserCopyUrl(url?.value),
      "ctrl+w": () => document.querySelector(".insp-tab.active [data-native-close], .insp-tab.active button")?.click(),
      "ctrl+shift+.": () => window.__pcAnnotateToggle?.(),
      "ctrl+shift+:": () => window.__pcAnnotateToggle?.(),
    }[combo];
    if (!run) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    run();
  }, true);
}

function initBrowserParity() {
  initSuggestions();
  initSiteToolsButton();
  initTakeover();
  initShortcuts();
  checkSigninOffer();
  setInterval(checkSigninOffer, 8000);
  pollPerms();
  // The agent waits for the answer, so ask soon.
  setInterval(pollPerms, 1000);
  document.addEventListener("pc:full-access", () => {
    for (const [id, bp] of [...shownPerms]) if (["browse", "download", "upload"].includes(bp.slot)) void answerPerm(id, "once");
  });
}

if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", initBrowserParity);
else initBrowserParity();

export { hostOf, renderPermCards, showBar, hideBar, signinDone };
