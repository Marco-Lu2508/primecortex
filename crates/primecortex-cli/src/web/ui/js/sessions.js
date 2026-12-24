// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { addMsg } from "./markdown.js";
import { t } from "./i18n.js";
import { $, currentId, promptEl, sessionsCache, setCurrentId, setSessionsCache, transcript } from "./state.js";
import { formatRelativeTime } from "./ui-helpers.js";
import { notifyTurn } from "./shell-notify.js";
import { attachLiveSessionStream, leaveStream } from "./turn-stream.js";
import { addThinkingBlock, addToolCard, finalizeOpenToolCards, resetWorkGroup } from "./workgroup.js";

async function loadModelsHeader() {
  try {
    const res = await fetch("/v1/models");
    if (res.ok) {
      const data = await res.json();
      const first = (data.data || [])[0];
      if (first && first.id) $("model-pill").textContent = first.id;
    }
  } catch (e) {}
}

async function loadSessions() {
  const res = await fetch("/api/sessions");
  if (!res.ok) return;
  const data = await res.json();
  const before = sessionsCache;
  setSessionsCache(data.sessions || []);
  reportOtherChats(before, sessionsCache);
  renderSessionsList();
  clearTimeout(watchTimer);
  // Chats in the background say through the list when they are done.
  if (sessionsCache.some((s) => s.running && s.id !== currentId)) {
    watchTimer = setTimeout(() => { void loadSessions().catch(() => {}); }, 3000);
  }
}
let watchTimer = null;

/** Notify about chats the user is not looking at. */
function reportOtherChats(before, after) {
  for (const s of after) {
    const old = before.find((o) => o.id === s.id);
    if (!old || s.id === currentId) continue;
    if (s.waiting && !old.waiting) notifyTurn(s.id, "approval");
    else if (old.running && !s.running) notifyTurn(s.id, "done");
  }
}

function renderSessionsList() {
  const q = ($("session-filter").value || "").toLowerCase();
  const ul = $("sessions");
  ul.innerHTML = "";
  const filtered = sessionsCache.filter((s) => {
    const title = (s.title || t("new_chat")).toLowerCase();
    return !q || title.includes(q) || s.id.toLowerCase().includes(q);
  });
  if (!filtered.length) {
    const empty = document.createElement("li");
    empty.className = "sessions-empty";
    empty.textContent = q ? t("dyn_no_matching") : t("dyn_no_threads_yet");
    ul.appendChild(empty);
    return;
  }
  for (const s of filtered) {
    const li = document.createElement("li");
    li.className = "session-row" + (s.id === currentId ? " active" : "");
    const span = document.createElement("span");
    span.className = "stitle";
    span.textContent = s.title || t("new_chat");
    span.title = s.title || t("dyn_dbl_rename");
    const doRename = async (ev) => {
      ev.stopPropagation();
      const cur = s.title || "";
      const next = window.prompt(t("dyn_rename_prompt"), cur);
      if (!next || !next.trim() || next.trim() === cur) return;
      await fetch("/api/sessions/" + encodeURIComponent(s.id), {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ title: next.trim() }),
      });
      await loadSessions();
    };
    span.ondblclick = doRename;
    const ren = document.createElement("button");
    ren.type = "button"; ren.className = "sdel"; ren.title = t("dyn_rename_btn"); ren.textContent = "✎";
    ren.onclick = doRename;
    const del = document.createElement("button");
    del.type = "button"; del.className = "sdel"; del.title = t("dyn_delete_thread"); del.textContent = "×";
    del.onclick = async (ev) => {
      ev.stopPropagation();
      await fetch("/api/sessions/" + encodeURIComponent(s.id), { method: "DELETE" });
      if (currentId === s.id) { leaveStream(); setCurrentId(null); showChat(""); $("session-pill").textContent = "draft"; transcript.innerHTML = ""; }
      await loadSessions();
    };
    const age = document.createElement("span");
    age.className = "sage";
    if (s.updated_at) {
      age.textContent = formatRelativeTime(s.updated_at, Date.now(), t("dyn_now"));
      if (s.updated_at) age.title = new Date(Number(s.updated_at) * 1000).toLocaleString();
    }
    if (s.running) {
      const dot = document.createElement("span");
      dot.title = t(s.waiting ? "dyn_approval_waiting" : "dyn_agent_bg");
      const color = s.waiting ? "210,153,34" : "63,185,80";
      dot.style.cssText = `width:7px;height:7px;border-radius:999px;background:rgb(${color});flex:0 0 auto;box-shadow:0 0 0 3px rgba(${color},0.22);`;
      li.append(dot, span, age, ren, del);
    } else {
      li.append(span, age, ren, del);
    }
    li.onclick = () => { openSession(s.id); $("drawer").classList.remove("open"); };
    ul.appendChild(li);
  }
}

$("session-filter").addEventListener("input", renderSessionsList);

/** Tell the browser panel which chat is on screen. */
const showChat = (id) => document.dispatchEvent(new CustomEvent("pc:chat", { detail: { id } }));

async function openSession(id) {
  // A turn of the chat before goes on, but not into this transcript.
  leaveStream();
  setCurrentId(id);
  showChat(id);
  document.dispatchEvent(new CustomEvent("pc:place"));
  $("session-pill").textContent = id.slice(0, 8);
  const res = await fetch("/api/sessions/" + encodeURIComponent(id));
  if (!res.ok) return;
  const data = await res.json();
  if (currentId !== id) return; // Already in the next one.
  // The running turn sends its own part.
  const live = data.live;
  const messages = (data.messages || []).slice(0, live ? live.from : undefined);
  transcript.innerHTML = "";
  resetWorkGroup();
  if (!messages.length && !live) addMsg("system", t("dyn_empty_session", id.slice(0, 8)), "empty-session-note");
  for (const m of messages) {
    // Notes of the app to the model, not something the user wrote.
    const first = typeof m.content === "string" ? m.content : m.content?.[0]?.text;
    if (m.role === "user" && String(first || "").startsWith("[harness] ")) continue;
    if (m.role === "user") {
      finalizeOpenToolCards();
    }
    if (typeof m.content === "string") {
      if (m.role === "tool") addToolCard(m.tool_name || "tool", m.content, true, false);
      else if (m.content.trim()) {
        if (m.role === "assistant") finalizeOpenToolCards();
        addMsg(m.role, m.content);
      }
      continue;
    }
    const parts = Array.isArray(m.content) ? m.content : [];
    const textChunks = [];
    for (const p of parts) {
      if (!p || typeof p !== "object") continue;
      if (p.type === "thinking" && typeof p.text === "string" && p.text.trim()) {
        addThinkingBlock(p.text, true);
      } else if (p.type === "text" && typeof p.text === "string" && p.text.trim()) {
        textChunks.push(p.text);
      } else if (p.type === "tool_result") {
        const preview = typeof p.content === "string"
          ? p.content
          : JSON.stringify(p.content ?? {}, null, 2);
        addToolCard(p.name || m.tool_name || "tool", preview.slice(0, 1200), true, Boolean(p.is_error));
      }
    }
    if (textChunks.length) {
      if (m.role === "assistant") finalizeOpenToolCards();
      addMsg(m.role, textChunks.join("\n\n"));
    }
  }
  finalizeOpenToolCards();
  renderSessionsList();
  if (live) {
    if (live.text) addMsg("user", live.text);
    void attachLiveSessionStream(id);
  }
}

async function newSession() {
  const res = await fetch("/api/sessions", { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" });
  if (!res.ok) return;
  const data = await res.json();
  const s = data.session || data;
  leaveStream();
  setCurrentId(s.id);
  $("session-pill").textContent = s.id.slice(0, 8);
  await loadSessions();
  await openSession(s.id);
}

$("new-session").addEventListener("click", () => {
  activateView("chat");
  newSession();
  promptEl?.focus();
});

export { loadModelsHeader, loadSessions, newSession, openSession, renderSessionsList };
