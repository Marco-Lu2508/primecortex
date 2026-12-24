// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { loadAssistants, loadAudit } from "./audit.js";
import { loadBrowserSessions, stopBrowserWs } from "./browser-view.js";
import { VIEW_TITLES, WORKSPACE_VIEWS } from "./core-head.js";
import { loadMcpIntegrations } from "./mcp.js";
import { loadMemoryGraph } from "./memory-graph.js";
import { loadLearning, loadMemory } from "./memory.js";
import { nativeBrowser } from "./native-browser.js";
import { loadPlugins } from "./plugins-view.js";
import { loadProviders } from "./providers-a.js";
import { loadDevices } from "./remote.js";
import { loadRoutines } from "./routines.js";
import { loadRules } from "./rules.js";
import { loadSchedules } from "./schedules.js";
import { loadSkills } from "./skills.js";
import { $, lastSettingsView, lastWorkspaceView, setCurrentView, setLastSettingsView, setLastWorkspaceView, transcript } from "./state.js";
import { loadSubagentsTree } from "./subagents.js";
import { loadTeams } from "./teams.js";
import { loadTerminalSessions, startTerminalPolling, stopTerminalPolling } from "./terminal-ws.js";
import { loadVault } from "./vault.js";
import { loadWorkspaceFiles } from "./workspace.js";

function activateView(target) {
  // The desktop app has one real browser: the panel beside the chat.
  if (target === "browser" && nativeBrowser) {
    document.dispatchEvent(new CustomEvent("pc:reveal-browser"));
    return;
  }
  setCurrentView(target);
  const mode = target === "chat" ? "chat" : (WORKSPACE_VIEWS.has(target) ? "workspace" : "settings");
  if (mode === "workspace") setLastWorkspaceView(target);
  if (mode === "settings") setLastSettingsView(target);

  document.querySelectorAll(".mode-tab").forEach((t) => t.classList.toggle("active", t.dataset.mode === mode));
  $("app-shell")?.classList.toggle("subnav-mode", mode !== "chat");
  $("subnav-workspace")?.classList.toggle("open", mode === "workspace");
  $("subnav-settings")?.classList.toggle("open", mode === "settings");
  document.querySelectorAll("[data-view]").forEach((el) => {
    if (el.classList.contains("rail-btn") || el.classList.contains("subnav-btn")) {
      el.classList.toggle("active", el.dataset.view === target);
    }
  });
  document.querySelectorAll(".view").forEach((v) => v.classList.toggle("active", v.id === "view-" + target));
  if ($("topbar-view-title")) $("topbar-view-title").textContent = VIEW_TITLES[target] || "";
  if ($("inspector-toggle")) $("inspector-toggle").style.display = target === "chat" ? "" : "none";
  if (target !== "chat") {
    $("codeg-inspector")?.classList.remove("open");
    $("app-shell")?.classList.remove("inspector-open");
    $("inspector-toggle")?.classList.remove("active");
  }
  if ($("chat-topbar-actions")) {
    const hasMsgs = transcript && transcript.querySelector(".msg, .tool-card, .thinking-card, .task-card") !== null;
    $("chat-topbar-actions").style.display = (target === "chat" && hasMsgs) ? "flex" : "none";
  }
  $("drawer").classList.remove("open");
  if (target === "files") loadWorkspaceFiles();
  if (target === "terminal") { loadTerminalSessions(); startTerminalPolling(); }
  else { stopTerminalPolling(); }
  if (target === "browser") { loadBrowserSessions(); }
  else { stopBrowserWs(); }
  if (target === "general-settings") window.openSettingsTab?.();
  if (target === "providers") loadProviders();
  if (target === "mcp") loadMcpIntegrations();
  if (target === "teams") { loadTeams(); loadSubagentsTree(); }
  if (target === "routines") { loadRoutines(); loadSchedules(); }
  if (target === "memory") { loadVault(); loadLearning(); loadMemory(); loadMemoryGraph(); }
  if (target === "skills") loadSkills();
  if (target === "plugins") loadPlugins();
  if (target === "audit") { loadAudit(); loadRules(); }
  if (target === "assistants") { loadAssistants(); loadDevices(); }
  document.dispatchEvent(new CustomEvent("pc:place"));
}

for (const tab of document.querySelectorAll(".mode-tab")) {
  tab.addEventListener("click", () => {
    const m = tab.dataset.mode;
    if (m === "chat") activateView("chat");
    else if (m === "workspace") activateView(lastWorkspaceView);
    else activateView(lastSettingsView);
  });
}
for (const btn of document.querySelectorAll("[data-view]")) {
  btn.addEventListener("click", () => activateView(btn.dataset.view));
}

$("focus-search")?.addEventListener("click", () => {
  $("app-shell")?.classList.remove("sidebar-collapsed");
  $("session-filter")?.focus();
});

export { activateView };
