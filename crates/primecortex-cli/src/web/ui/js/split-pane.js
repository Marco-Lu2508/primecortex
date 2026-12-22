// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { loadSplitCanvas } from "./canvas.js";
import { activateView } from "./core-views.js";
import { loadInspector } from "./inspector.js";
import { scheduleSplitBrowserResize } from "./split-browser-a.js";
import { launchSplitBrowser, navigateSplitBrowser, syncSplitBrowserSessions } from "./split-browser-b.js";
import { openSplitTerminalSession, syncSplitTerminal } from "./split-mirror.js";
import { $, activeSplitTab, activeTermId, setActiveSplitTab, splitBrowserId } from "./state.js";

// ---- Right Split-Pane (Live Browser + Agent Mouse + Terminal + Canvas + New Tab) ----

function openSplitPane(tab, launch = true) {
  const insp = $("codeg-inspector");
  const shell = $("app-shell");
  if (!insp) return;
  insp.classList.add("open");
  shell?.classList.add("inspector-open");
  if (tab) switchSplitTab(tab, launch);
}
function closeSplitPane() {
  const insp = $("codeg-inspector");
  insp?.classList.remove("open", "fullscreen");
  $("app-shell")?.classList.remove("inspector-open");
}
function switchSplitTab(tab, launch = true) {
  setActiveSplitTab(tab);
  document.querySelectorAll("[data-split-tab]").forEach((b) => {
    b.classList.toggle("active", b.dataset.splitTab === tab);
  });
  document.querySelectorAll(".split-pane-panel").forEach((p) => {
    p.classList.toggle("active", p.id === "split-panel-" + tab);
  });
  if (tab === "browser") {
    syncSplitBrowserSessions(launch);
    scheduleSplitBrowserResize();
  } else if (tab === "terminal") {
    syncSplitTerminal();
  } else if (tab === "canvas") {
    loadSplitCanvas();
  } else if (tab === "files") {
    loadInspector();
  }
}
document.querySelectorAll("[data-split-tab]").forEach((btn) => {
  btn.addEventListener("click", () => switchSplitTab(btn.dataset.splitTab));
});
document.querySelectorAll("[data-newtab-open]").forEach((tile) => {
  tile.addEventListener("click", () => {
    const t = tile.dataset.newtabOpen;
    switchSplitTab(t);
    if (t === "browser" && !splitBrowserId) launchSplitBrowser();
    if (t === "terminal" && !activeTermId) openSplitTerminalSession();
  });
});
$("newtab-search-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const q = ($("newtab-search-input")?.value || "").trim();
  if (!q) return;
  if (/^https?:\/\//i.test(q) || (/^[a-z0-9.-]+\.[a-z]{2,}/i.test(q) && !q.includes(" "))) {
    const url = /^https?:\/\//i.test(q) ? q : "https://" + q;
    if ($("split-b-url")) $("split-b-url").value = url;
    switchSplitTab("browser");
    if (splitBrowserId) {
      navigateSplitBrowser(url);
    } else {
      launchSplitBrowser(url);
    }
  } else {
    switchSplitTab("files");
    if ($("files-filter")) { $("files-filter").value = q; }
  }
});
$("open-split-browser-rail")?.addEventListener("click", () => {
  activateView("chat");
  openSplitPane("browser");
});
// The desktop app opened a tab (agent, link or popup).
document.addEventListener("pc:reveal-browser", () => {
  const open = $("codeg-inspector")?.classList.contains("open");
  if (open && activeSplitTab === "browser") return;
  activateView("chat");
  openSplitPane("browser");
});
$("split-fullscreen")?.addEventListener("click", () => {
  $("codeg-inspector")?.classList.toggle("fullscreen");
  scheduleSplitBrowserResize();
});
$("insp-close")?.addEventListener("click", closeSplitPane);
$("inspector-toggle")?.addEventListener("click", () => {
  if ($("codeg-inspector")?.classList.contains("open")) {
    closeSplitPane();
  } else {
    openSplitPane(splitBrowserId ? "browser" : activeSplitTab || "newtab");
  }
});

export { closeSplitPane, openSplitPane, switchSplitTab };
