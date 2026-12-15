// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { addMsg, renderMarkdown } from "./markdown.js";
import { $, busy, currentId, currentLang, promptEl, sessionsCache, setBusy, setCurrentId, setSessionsCache, transcript } from "./state.js";
import { formatRelativeTime } from "./ui-helpers.js";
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
  setSessionsCache(data.sessions || []);
  renderSessionsList();
}

function renderSessionsList() {
  const q = ($("session-filter").value || "").toLowerCase();
  const ul = $("sessions");
  ul.innerHTML = "";
  const filtered = sessionsCache.filter((s) => {
    const title = (s.title || "New thread").toLowerCase();
    return !q || title.includes(q) || s.id.toLowerCase().includes(q);
  });
  if (!filtered.length) {
    const empty = document.createElement("li");
    empty.className = "sessions-empty";
    const emptyStr = {
      de: "Keine übereinstimmenden Chats.",
      fr: "Aucune conversation correspondante.",
      es: "Sin chats coincidentes.",
      ja: "該当するスレッドはありません。",
      zh: "没有匹配的对话。",
    }[currentLang] || "No matching threads.";
    const emptyAll = {
      de: "Noch keine Chats. Schick eine Nachricht oder klicke Neuer Chat.",
      fr: "Aucune conversation pour le moment. Envoyez un message ou cliquez sur Nouveau chat.",
      es: "Aún no hay chats. Envía un mensaje o haz clic en Nuevo chat.",
      ja: "スレッドはまだありません。メッセージを送信するか、新しいチャットをクリックしてください。",
      zh: "暂无对话。发送消息或点击新对话。",
    }[currentLang] || "No threads yet. Send a prompt or click New thread.";
    empty.textContent = q ? emptyStr : emptyAll;
    ul.appendChild(empty);
    return;
  }
  for (const s of filtered) {
    const li = document.createElement("li");
    li.className = "session-row" + (s.id === currentId ? " active" : "");
    const span = document.createElement("span");
    span.className = "stitle";
    const sessStr = {
      de: { fresh: "Neuer Chat", dbl: "Doppelklick zum Umbenennen", prompt: "Chat umbenennen:", rename: "Umbenennen", del: "Chat löschen" },
      fr: { fresh: "Nouveau chat", dbl: "Double-cliquer pour renommer", prompt: "Renommer le chat :", rename: "Renommer", del: "Supprimer le chat" },
      es: { fresh: "Nuevo chat", dbl: "Doble clic para renombrar", prompt: "Renombrar chat:", rename: "Renombrar", del: "Eliminar chat" },
      ja: { fresh: "新しいチャット", dbl: "ダブルクリックで名前を変更", prompt: "チャット名を変更:", rename: "名前を変更", del: "チャットを削除" },
      zh: { fresh: "新对话", dbl: "双击重命名", prompt: "重命名对话:", rename: "重命名", del: "删除对话" },
    }[currentLang] || { fresh: "New chat", dbl: "Double-click to rename", prompt: "Rename chat:", rename: "Rename", del: "Delete thread" };
    span.textContent = s.title || sessStr.fresh;
    span.title = s.title || sessStr.dbl;
    const doRename = async (ev) => {
      ev.stopPropagation();
      const cur = s.title || "";
      const next = window.prompt(sessStr.prompt, cur);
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
    ren.type = "button"; ren.className = "sdel"; ren.title = sessStr.rename; ren.textContent = "✎";
    ren.onclick = doRename;
    const del = document.createElement("button");
    del.type = "button"; del.className = "sdel"; del.title = sessStr.del; del.textContent = "×";
    del.onclick = async (ev) => {
      ev.stopPropagation();
      await fetch("/api/sessions/" + encodeURIComponent(s.id), { method: "DELETE" });
      if (currentId === s.id) { setCurrentId(null); $("session-pill").textContent = "draft"; transcript.innerHTML = ""; }
      await loadSessions();
    };
    const age = document.createElement("span");
    age.className = "sage";
    if (s.updated_at) {
      const nowLabels = { de: "jetzt", fr: "à l'instant", es: "ahora", ja: "今", zh: "刚刚" };
      age.textContent = formatRelativeTime(s.updated_at, Date.now(), nowLabels[currentLang] || "now");
      if (s.updated_at) age.title = new Date(Number(s.updated_at) * 1000).toLocaleString();
    }
    if (s.running) {
      const dot = document.createElement("span");
      dot.title = "Agent arbeitet im Hintergrund";
      dot.style.cssText = "width:7px;height:7px;border-radius:999px;background:#3fb950;flex:0 0 auto;box-shadow:0 0 0 3px rgba(63,185,80,0.22);";
      li.append(dot, span, age, ren, del);
    } else {
      li.append(span, age, ren, del);
    }
    li.onclick = () => { openSession(s.id); $("drawer").classList.remove("open"); };
    ul.appendChild(li);
  }
}

$("session-filter").addEventListener("input", renderSessionsList);

async function openSession(id) {
  setCurrentId(id);
  $("session-pill").textContent = id.slice(0, 8);
  const res = await fetch("/api/sessions/" + encodeURIComponent(id));
  if (!res.ok) return;
  const data = await res.json();
  transcript.innerHTML = "";
  resetWorkGroup();
  if (!(data.messages || []).length) addMsg("system", "Empty session (" + id.slice(0, 8) + ")", "empty-session-note");
  for (const m of data.messages || []) {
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
  // Auto-reattach live SSE if a detached background turn is currently running for this session
  const matched = sessionsCache.find((s) => s.id === id);
  if (matched && matched.running && !busy) {
    attachLiveSessionStream(id);
  }
}

async function attachLiveSessionStream(id) {
  if (busy) return;
  setBusy(true);
  $("stop-turn").style.display = "inline-flex";
  $("prompt").placeholder = "Hintergrund-Agent läuft weiter — tippe zum live Steuern...";
  let assistantNode = null;
  let assistantText = "";
  let reattachThinkingNode = null;
  let reattachThinkingText = "";
  resetWorkGroup();
  try {
    const res = await fetch("/api/sessions/" + encodeURIComponent(id) + "/stream");
    if (!res.ok || !res.body) return;
    const reader = res.body.getReader();
    const dec = new TextDecoder();
    let buf = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      let idx;
      while ((idx = buf.indexOf("\n\n")) !== -1) {
        const raw = buf.slice(0, idx);
        buf = buf.slice(idx + 2);
        let evName = "message";
        let dataLine = "";
        for (const line of raw.split("\n")) {
          if (line.startsWith("event:")) evName = line.slice(6).trim();
          else if (line.startsWith("data:")) dataLine += line.slice(5).trim();
        }
        if (!dataLine) continue;
        let payload = {};
        try { payload = JSON.parse(dataLine); } catch {}
        if ((evName === "text_delta" || evName === "delta") && payload.text) {
          if (reattachThinkingNode) reattachThinkingNode.classList.add("done");
          if (!assistantNode) assistantNode = addMsg("assistant", "");
          assistantText += payload.text;
          assistantNode.innerHTML = renderMarkdown(assistantText);
          transcript.scrollTop = transcript.scrollHeight;
        } else if (evName === "thinking_delta" && payload.text) {
          reattachThinkingText += payload.text;
          if (!reattachThinkingNode) {
            reattachThinkingNode = addThinkingBlock(reattachThinkingText, false);
          } else {
            reattachThinkingNode.querySelector(".thinking-body").textContent = reattachThinkingText;
          }
        } else if (evName === "tool_started") {
          assistantNode = null;
          assistantText = "";
          addToolCard(payload.tool || "tool", payload.arguments, false);
        } else if (evName === "tool_finished") {
          addToolCard(payload.tool || "tool", null, true, Boolean(payload.is_error));
        } else if (evName === "tool_result") {
          addToolCard(payload.tool || "tool", null, true, Boolean(payload.is_error), payload.preview || payload.output || "");
        } else if (evName === "done") {
          if (reattachThinkingNode) reattachThinkingNode.classList.add("done");
          finalizeOpenToolCards();
          if (payload.text && !assistantText) addMsg("assistant", payload.text);
        }
      }
    }
  } catch (e) {}
  finally {
    setBusy(false);
    $("stop-turn").style.display = "none";
    $("prompt").placeholder = "Frag PrimeCortex etwas...";
    loadSessions().catch(() => {});
  }
}

async function newSession() {
  const res = await fetch("/api/sessions", { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" });
  if (!res.ok) return;
  const data = await res.json();
  const s = data.session || data;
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

export { attachLiveSessionStream, loadModelsHeader, loadSessions, newSession, openSession, renderSessionsList };
