// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { t } from "./i18n.js";
import { $, promptEl, transcript } from "./state.js";


const MIC_SVG = '<svg viewBox="0 0 24 24"><path d="M12 1a3 3 0 0 0-3 3v8a3 3 0 0 0 6 0V4a3 3 0 0 0-3-3z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="23"/><line x1="8" y1="23" x2="16" y2="23"/></svg>';
const STOP_SVG = '<svg viewBox="0 0 24 24"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>';

function toggleSidebar() {
  if (window.innerWidth <= 820) {
    $("drawer").classList.toggle("open");
  } else {
    $("app-shell")?.classList.toggle("sidebar-collapsed");
  }
}
$("drawer-toggle")?.addEventListener("click", toggleSidebar);
$("sidebar-collapse")?.addEventListener("click", toggleSidebar);

// Auto-center composer in empty chat state & hide thread actions when empty
function syncChatEmptyState() {
  const view = $("view-chat");
  if (!view || !transcript) return;
  const hasMsgs = transcript.querySelector(".msg, .tool-card, .thinking-card, .task-card") !== null;
  view.classList.toggle("is-empty", !hasMsgs);
  if ($("chat-topbar-actions") && view.classList.contains("active")) {
    $("chat-topbar-actions").style.display = hasMsgs ? "flex" : "none";
  }
}
new MutationObserver(syncChatEmptyState).observe(transcript, { childList: true });
syncChatEmptyState();

$("copy-setup-cmd")?.addEventListener("click", async () => {
  try { await navigator.clipboard.writeText("primecortex setup"); } catch (e) {}
  const el = $("copy-setup-cmd");
  if (el) { const sp = el.querySelectorAll("span")[1]; if (sp) { sp.textContent = t("dyn_copied_bang"); setTimeout(() => { sp.textContent = "primecortex setup"; }, 1200); } }
});

$("attach-mention")?.addEventListener("click", () => {
  if (!promptEl) return;
  promptEl.focus();
  const sep = promptEl.value && !promptEl.value.endsWith(" ") ? " " : "";
  promptEl.value += sep + "@";
  promptEl.dispatchEvent(new Event("input"));
});

const VIEW_TITLES = {
  chat: "", files: "", teams: "", "general-settings": "", providers: "",
  mcp: "", memory: "", skills: "", routines: "",
  plugins: "", audit: "", assistants: ""
};
const WORKSPACE_VIEWS = new Set(["files", "terminal", "browser", "teams", "memory", "skills", "routines"]);
const SETTINGS_VIEWS = new Set(["general-settings", "providers", "mcp", "plugins", "audit", "assistants"]);

export { MIC_SVG, SETTINGS_VIEWS, STOP_SVG, VIEW_TITLES, WORKSPACE_VIEWS, syncChatEmptyState, toggleSidebar };
