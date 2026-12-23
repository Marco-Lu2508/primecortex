// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { autoSizePrompt } from "./inspector.js";
import { escapeHtml } from "./markdown.js";
import { newSession } from "./sessions.js";
import { t } from "./i18n.js";
import { $, picker, promptEl, transcript } from "./state.js";

// --- @-mention picker ---
const MENTION_TABS = ["agents", "assistants", "files", "skills", "sessions", "commits", "computer", "apps"];
let mentionData = null; let mentionTab = "agents";

async function loadMentions() {
  try { const res = await fetch("/api/mentions"); if (res.ok) mentionData = await res.json(); } catch (e) {}
  renderMentionTabs(); renderMentionItems();
}

function renderMentionTabs() {
  const tabs = $("mention-tabs"); tabs.innerHTML = "";
  for (const tab of MENTION_TABS) {
    const b = document.createElement("button"); b.type = "button"; b.textContent = tab;
    if (tab === mentionTab) b.className = "active";
    b.onclick = () => { mentionTab = tab; renderMentionTabs(); renderMentionItems(); };
    tabs.appendChild(b);
  }
}

function mentionValue(item) {
  if (mentionTab === "agents") return "@agent:" + item.id;
  if (mentionTab === "assistants") return "@assistant:" + item.name;
  if (mentionTab === "files") return "@file:" + item;
  if (mentionTab === "skills") return "@skill:" + item;
  if (mentionTab === "sessions") return "@session:" + item.id;
  if (mentionTab === "computer") return item.value || "@Computer";
  if (mentionTab === "apps") return item.value || ("@" + item.id);
  return "@commit:" + (item.sha || "");
}

function mentionLabel(item) {
  if (mentionTab === "agents") return item.label + " (" + item.id + ")" + (item.installed ? "" : t("dyn_not_installed_suffix"));
  if (mentionTab === "assistants") return item.name + " -> " + item.agent_id;
  if (mentionTab === "files" || mentionTab === "skills") return String(item);
  if (mentionTab === "sessions") return (item.title || t("dyn_untitled")) + " (" + item.id + ")";
  if (mentionTab === "computer" || mentionTab === "apps") return item.value || item.id;
  return (item.sha || "") + " " + (item.subject || "");
}

const WEB_SLASH = [
  ["/new", "dyn_slash_new"],
  ["/providers", "dyn_slash_providers"],
  ["/files", "dyn_slash_files"],
  ["/memory", "dyn_slash_memory"],
  ["/skills", "dyn_slash_skills"],
  ["/plugins", "dyn_slash_plugins"],
  ["/fork", "dyn_slash_fork"],
  ["/clear", "dyn_slash_clear"],
];

function handleWebSlash(text) {
  const cmd = text.trim().toLowerCase();
  if (cmd === "/new") { newSession(); return true; }
  if (cmd === "/clear") { transcript.innerHTML = ""; return true; }
  if (cmd === "/fork") { $("fork-btn")?.click(); return true; }
  if (cmd === "/compact") { $("compact-btn")?.click(); return true; }
  const map = { "/providers": "providers", "/models": "providers", "/mcp": "mcp", "/github": "mcp", "/setup": "mcp", "/files": "files", "/memory": "memory", "/skills": "skills", "/plugins": "plugins", "/teams": "teams", "/audit": "audit" };
  if (map[cmd]) { activateView(map[cmd]); return true; }
  return false;
}

function renderMentionItems() {
  const ul = $("mention-items"); ul.innerHTML = "";
  const items = mentionData && mentionData.tabs ? (mentionData.tabs[mentionTab] || []) : [];
  for (const item of items) {
    const li = document.createElement("li"); li.textContent = mentionLabel(item);
    li.onclick = () => insertMention(mentionValue(item));
    ul.appendChild(li);
  }
  if (!items.length) { const li = document.createElement("li"); li.className = "hint"; li.textContent = t("dyn_nothing_here"); ul.appendChild(li); }
}

function insertMention(value) {
  const start = promptEl.selectionStart || promptEl.value.length;
  const before = promptEl.value.slice(0, start);
  const at = before.lastIndexOf("@");
  const head = at >= 0 ? before.slice(0, at) : before;
  promptEl.value = head + value + " " + promptEl.value.slice(start);
  autoSizePrompt(); promptEl.focus(); picker.classList.remove("open");
}

promptEl.addEventListener("input", () => {
  autoSizePrompt();
  const val = promptEl.value;
  if (val.startsWith("/") && !val.includes(" ") && !val.includes("\n")) {
    const q = val.toLowerCase();
    const hits = WEB_SLASH.filter(([c]) => c.startsWith(q));
    if (hits.length) {
      $("mention-tabs").innerHTML = "";
      const ul = $("mention-items"); ul.innerHTML = "";
      for (const [cmd, desc] of hits) {
        const li = document.createElement("li");
        li.innerHTML = `<strong>${escapeHtml(cmd)}</strong> <span class="hint">${escapeHtml(t(desc))}</span>`;
        li.onclick = () => { promptEl.value = cmd; picker.classList.remove("open"); handleWebSlash(cmd); promptEl.value = ""; autoSizePrompt(); };
        ul.appendChild(li);
      }
      picker.classList.add("open");
      return;
    }
  }
  const before = val.slice(0, promptEl.selectionStart || val.length);
  const show = before.includes("@") && !before.slice(before.lastIndexOf("@")).includes(" ");
  picker.classList.toggle("open", show);
  if (show) {
    if (!mentionData) loadMentions();
    else { renderMentionTabs(); renderMentionItems(); }
  }
});

export { MENTION_TABS, WEB_SLASH, handleWebSlash, insertMention, loadMentions, mentionData, mentionLabel, mentionValue, renderMentionItems, renderMentionTabs };
