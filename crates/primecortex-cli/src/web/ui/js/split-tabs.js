// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { loadApprovalMode } from "./approval-mode.js";
import { initDictation } from "./dictation.js";
import { syncHarnessConfig } from "./i18n.js";
import { escapeHtml } from "./markdown.js";
import { loadNativePlugins, renderNativePluginsGrid } from "./plugins-b.js";
import { scheduleSplitBrowserResize } from "./split-browser-a.js";
import { launchSplitBrowser, showSplitBrowserSession, splitBrowserSessions, syncSplitBrowserSessions } from "./split-browser-b.js";
import { t } from "./i18n.js";
import { nativeBrowser, sendNative } from "./native-browser.js";
import { $, activeSplitTab, setSyncSplitBrowserHook, splitBrowserId } from "./state.js";

// ---- Multi-Tab Chromium Strip inside Split-Pane Browser ----
async function refreshSplitBrowserTabs() {
  if (nativeBrowser) return;
  const strip = $("split-browser-tabs-strip");
  const addBtn = $("split-b-newtab");
  if (!strip) return;
  if (!splitBrowserId) {
    strip.style.display = "none";
    if (addBtn) addBtn.style.display = "none";
    return;
  }
  if (addBtn) addBtn.style.display = "inline-flex";
  try {
    const res = await fetch("/api/browser/tabs/" + encodeURIComponent(splitBrowserId));
    if (!res.ok) return;
    const d = await res.json();
    const tabs = d.tabs || [];
    strip.style.display = tabs.length ? "flex" : "none";
    const sessions = splitBrowserSessions();
    const chips = sessions.length < 2 ? "" : sessions.map((s) => `
        <button type="button" class="insp-tab ${s.id === splitBrowserId ? "active" : ""}" style="height:26px;padding:0 9px;font-size:11.5px;flex-shrink:0;" data-bsession="${escapeHtml(s.id)}" title="${escapeHtml(s.url || "")}">${escapeHtml(t(s.persistent_profile ? "dyn_browser_mine" : "dyn_browser_agent"))}</button>
      `).join("") + `<span style="width:1px;height:16px;background:var(--border);flex-shrink:0;"></span>`;
    strip.innerHTML = chips + tabs.map((tb, idx) => {
      const title = (tb.title || tb.url || t("dyn_tab", idx + 1)).slice(0, 22);
      return `
        <div class="insp-tab ${tb.active ? "active" : ""}" style="height:26px;padding:0 6px 0 9px;gap:6px;font-size:11.5px;border:1px solid ${tb.active ? "var(--border)" : "transparent"};" data-btab-switch="${escapeHtml(tb.target_id)}" title="${escapeHtml(tb.url || title)}">
          <span class="tab-dot ${tb.active ? "live" : ""}"></span>
          <span>${escapeHtml(title)}</span>
          <button type="button" data-btab-close="${escapeHtml(tb.target_id)}" style="border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:13px;line-height:1;padding:0 2px;" title="${t("dyn_close_tab")}">×</button>
        </div>
      `;
    }).join("") + `<button id="split-btab-plus" type="button" class="btn ghost icon-only" style="width:24px;height:24px;font-size:15px;flex-shrink:0;" title="New tab">+</button>`;
    strip.querySelectorAll("[data-bsession]").forEach((el) => {
      el.onclick = () => {
        showSplitBrowserSession(el.dataset.bsession);
        void refreshSplitBrowserTabs();
      };
    });
    strip.querySelectorAll("[data-btab-switch]").forEach((el) => {
      el.onclick = async (e) => {
        if (e.target.closest("[data-btab-close]")) return;
        await fetch("/api/browser/tab/switch", {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ id: splitBrowserId, target_id: el.dataset.btabSwitch }),
        });
        await refreshSplitBrowserTabs();
        scheduleSplitBrowserResize();
      };
    });
    strip.querySelectorAll("[data-btab-close]").forEach((btn) => {
      btn.onclick = async (e) => {
        e.stopPropagation();
        await fetch("/api/browser/tab/close", {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ id: splitBrowserId, target_id: btn.dataset.btabClose }),
        });
        await syncSplitBrowserSessions();
        await refreshSplitBrowserTabs();
      };
    });
    $("split-btab-plus")?.addEventListener("click", () => openNewBrowserTab());
  } catch (e) {}
}
async function openNewBrowserTab(url) {
  if (nativeBrowser) { sendNative({ type: "browser_new_tab", url: url || null }); return; }
  if (!splitBrowserId) { await launchSplitBrowser(url || "https://www.google.com"); return; }
  await fetch("/api/browser/tab/new", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id: splitBrowserId, url: url || "https://www.google.com" }),
  });
  await refreshSplitBrowserTabs();
  scheduleSplitBrowserResize();
}
$("split-b-newtab")?.addEventListener("click", () => openNewBrowserTab());
setSyncSplitBrowserHook(async () => { await refreshSplitBrowserTabs(); });
setInterval(() => { if (splitBrowserId && activeSplitTab === "browser") refreshSplitBrowserTabs(); }, 4000);

initDictation();
syncHarnessConfig(true);
loadApprovalMode();
loadNativePlugins();

// Live search input for all 68+ native plugins
$("native-plugin-search")?.addEventListener("input", () => renderNativePluginsGrid());

export { openNewBrowserTab, refreshSplitBrowserTabs };
