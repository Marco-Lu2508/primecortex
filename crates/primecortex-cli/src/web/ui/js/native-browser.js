// Browser panel inside the Windows desktop app: the tabs are native
// views docked over #split-browser-stage by the shell. This module
// sends their geometry and commands, and draws the tab strip from the
// state the shell reports. In a normal web browser it does nothing.
import { t } from "./i18n.js";
import { escapeHtml } from "./markdown.js";
import { $, currentId } from "./state.js";

const nativeBrowser = Boolean(window.__pcNativeBrowser && window.ipc);
if (window.__pcDesktop) document.documentElement.classList.add("pc-desktop");
if (nativeBrowser) document.documentElement.classList.add("pc-native-browser");
let lastBounds = "";
let syncQueued = false;

function sendNative(msg) {
  if (nativeBrowser) window.ipc.postMessage(JSON.stringify(msg));
}

/** Whether page content (menu, dialog, ...) lies above the stage. A
 * native view always paints on top, so it has to step aside then. */
function stageIsCovered(stage, r) {
  for (const fx of [0.02, 0.25, 0.5, 0.75, 0.98]) {
    for (const fy of [0.02, 0.25, 0.5, 0.75, 0.98]) {
      const top = document.elementFromPoint(r.left + r.width * fx, r.top + r.height * fy);
      if (top && !stage.contains(top)) return true;
    }
  }
  return false;
}

function syncNativeBounds() {
  syncQueued = false;
  const stage = $("split-browser-stage");
  if (!stage) return;
  const r = stage.getBoundingClientRect();
  const visible = r.width >= 40 && r.height >= 40 && !stageIsCovered(stage, r);
  const msg = visible
    ? { type: "browser_bounds", visible, x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height), scale: window.devicePixelRatio || 1 }
    : { type: "browser_bounds", visible: false };
  const key = JSON.stringify(msg);
  if (key === lastBounds) return;
  lastBounds = key;
  sendNative(msg);
}
function queueNativeSync() {
  if (syncQueued) return;
  syncQueued = true;
  requestAnimationFrame(syncNativeBounds);
}

function renderNativeTabs(tabs, reveal) {
  const active = tabs.find((tab) => tab.active);
  const strip = $("split-browser-tabs-strip");
  if (strip) {
    strip.style.display = tabs.length ? "flex" : "none";
    strip.innerHTML = tabs.map((tab, i) => {
      const title = (tab.title || tab.url || t("dyn_tab", i + 1)).slice(0, 22);
      const label = tab.agent ? t("dyn_agent_cursor", title) : title;
      return `<div class="insp-tab native-tab ${tab.active ? "active" : ""}" data-native-tab="${Number(tab.id)}" title="${escapeHtml(tab.url || title)}">` +
        `<span class="tab-dot ${tab.loading ? "busy" : tab.active ? "live" : ""}"></span><span>${escapeHtml(label)}</span>` +
        `<button type="button" data-native-close="${Number(tab.id)}" title="${escapeHtml(t("dyn_close_tab"))}">×</button></div>`;
    }).join("");
  }
  const url = $("split-b-url");
  if (url && document.activeElement !== url) url.value = active?.url || "";
  if ($("split-b-back")) $("split-b-back").disabled = !active?.can_back;
  if ($("split-b-fwd")) $("split-b-fwd").disabled = !active?.can_forward;
  if ($("split-b-reload")) $("split-b-reload").disabled = !active;
  if ($("split-b-newtab")) $("split-b-newtab").style.display = "inline-flex";
  $("split-browser-dot")?.classList.toggle("live", tabs.length > 0);
  if ($("split-browser-empty")) $("split-browser-empty").style.display = tabs.length ? "none" : "block";
  if (reveal) document.dispatchEvent(new CustomEvent("pc:reveal-browser"));
  queueNativeSync();
}

function initNativeBrowser() {
  const stage = $("split-browser-stage");
  if (!nativeBrowser || !stage) return;
  // The banner sits above the page instead of being hidden by it.
  const banner = $("split-agent-banner");
  if (banner) {
    banner.classList.add("docked");
    stage.before(banner);
  }
  window.__pcBrowserState = renderNativeTabs;
  window.__pcBrowserError = (message) => {
    if ($("split-browser-hint")) $("split-browser-hint").textContent = String(message);
    if ($("split-browser-empty")) $("split-browser-empty").style.display = "block";
  };
  $("split-browser-tabs-strip")?.addEventListener("click", (e) => {
    const close = e.target.closest("[data-native-close]");
    const tab = e.target.closest("[data-native-tab]");
    if (close) sendNative({ type: "browser_close", id: Number(close.dataset.nativeClose) });
    else if (tab) sendNative({ type: "browser_activate", id: Number(tab.dataset.nativeTab) });
  });
  // The tab of the chat on screen comes to the front, not that of others.
  sendNative({ type: "chat_view", id: currentId || "" });
  document.addEventListener("pc:chat", (e) => sendNative({ type: "chat_view", id: e.detail.id }));
  new ResizeObserver(queueNativeSync).observe(stage);
  new MutationObserver(queueNativeSync).observe(document.body, {
    subtree: true, childList: true, attributes: true, attributeFilter: ["class", "style", "open", "hidden"],
  });
  window.addEventListener("resize", queueNativeSync);
  // Animations move elements without any of the events above.
  document.addEventListener("transitionend", queueNativeSync, true);
  document.addEventListener("animationend", queueNativeSync, true);
}
initNativeBrowser();

export { nativeBrowser, queueNativeSync, sendNative };
