// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $, activeTermId, setActiveTermId, setTermHistoryIdx, setTermPollTimer, setTermWs, termHistory, termHistoryIdx, termPollTimer, termWs } from "./state.js";
import { VT100Screen, appendTermChunk, renderTermOutput, termBuffers, termScreens } from "./terminal-core.js";

function computeTermGridSize() {
  const out = $("term-output");
  if (!out) return { cols: 120, rows: 32 };
  const rect = out.getBoundingClientRect();
  const fs = parseFloat(getComputedStyle(out).fontSize) || 12.5;
  const charW = fs * 0.605;
  const lineH = fs * 1.45;
  const cols = Math.max(40, Math.min(260, Math.floor((rect.width - 28) / charW)));
  const rows = Math.max(12, Math.min(100, Math.floor((rect.height - 24) / lineH)));
  return { cols, rows };
}
function closeTermWs() {
  if (termWs) { try { termWs.close(); } catch (e) {} setTermWs(null); }
}
function connectTermWs(id) {
  closeTermWs();
  if (!id) return;
  try {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const tok = (typeof authToken !== "undefined" && authToken) ? `?token=${encodeURIComponent(authToken)}` : "";
    const ws = new WebSocket(`${proto}//${location.host}/api/terminal/ws/${encodeURIComponent(id)}${tok}`);
    setTermWs(ws);
    ws.onopen = () => {
      const sz = computeTermGridSize();
      termScreens[id] = new VT100Screen(sz.cols, sz.rows);
      try { ws.send(JSON.stringify({ type: "resize", cols: sz.cols, rows: sz.rows })); } catch (e) {}
    };
    ws.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg.type === "snapshot") {
          // Non-destructive server scrollback snapshot: reset local buffer to prevent duplicate lines on reconnect/tab switch
          termBuffers[id] = "";
          const sz = computeTermGridSize();
          termScreens[id] = new VT100Screen(sz.cols, sz.rows);
          if (msg.data) appendTermChunk(id, msg.data);
        } else if (msg.type === "output" && msg.data) {
          appendTermChunk(id, msg.data);
        }
      } catch (e) {}
    };
    ws.onclose = () => {
      if (termWs === ws) setTermWs(null);
    };
  } catch (e) {}
}
if (typeof ResizeObserver !== "undefined" && $("term-output")) {
  let termResizeTimer = null;
  new ResizeObserver(() => {
    if (!activeTermId || !termWs || termWs.readyState !== 1) return;
    clearTimeout(termResizeTimer);
    termResizeTimer = setTimeout(() => {
      const sz = computeTermGridSize();
      try { termWs.send(JSON.stringify({ type: "resize", cols: sz.cols, rows: sz.rows })); } catch (_) {}
    }, 120);
  }).observe($("term-output"));
}
async function loadTerminalSessions() {
  try {
    const res = await fetch("/api/terminal/sessions");
    if (!res.ok) return;
    const d = await res.json();
    const list = d.sessions || [];
    const prev = activeTermId;
    if (!activeTermId && list.length) setActiveTermId(list[0].id);
    if (activeTermId && !list.some((s) => s.id === activeTermId)) setActiveTermId(list[0]?.id || null);
    const bar = $("term-sessions-bar");
    if (bar) {
      bar.innerHTML = list.map((s) => `
        <button class="btn ${s.id === activeTermId ? "accent" : "secondary"}" style="height:28px;font-size:12px;" type="button" data-term-id="${escapeHtml(s.id)}">
          ${escapeHtml(s.id)} <span style="opacity:0.75;">(${escapeHtml(s.owner)}${s.pid ? " · " + s.pid : ""})</span>
        </button>
      `).join("");
      bar.querySelectorAll("[data-term-id]").forEach((b) => {
        b.onclick = () => {
          setActiveTermId(b.dataset.termId);
          renderTermOutput();
          connectTermWs(activeTermId);
          loadTerminalSessions();
        };
      });
    }
    const cur = list.find((s) => s.id === activeTermId);
    if ($("term-status-dot")) {
      $("term-status-dot").style.background = !cur ? "var(--text-faint)" : (cur.alive ? "#8cc265" : "#e06c75");
    }
    if ($("term-active-meta")) {
      const streamMode = (termWs && termWs.readyState === 1) ? "live ws" : "ready";
      $("term-active-meta").textContent = cur
        ? `cwd: ${cur.cwd_full || cur.cwd || "."} · ${cur.alive ? "running" : "exited"} · ${streamMode}`
        : 'No active session — click "+ New Shell" to start a persistent PTY.';
    }
    if (activeTermId && (prev !== activeTermId || !termWs || termWs.readyState > 1)) {
      connectTermWs(activeTermId);
    }
  } catch (e) {}
}
async function pollActiveTerminal() {
  if (!activeTermId || (termWs && termWs.readyState === 1)) return;
  try {
    const res = await fetch("/api/terminal/read", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: activeTermId, wait_ms: 80 }),
    });
    if (!res.ok) return;
    const d = await res.json();
    if (d.output) appendTermChunk(activeTermId, d.output);
  } catch (e) {}
}
function startTerminalPolling() {
  stopTerminalPolling();
  if (activeTermId) connectTermWs(activeTermId);
  setTermPollTimer(setInterval(pollActiveTerminal, 1200));
}
function stopTerminalPolling() {
  if (termPollTimer) { clearInterval(termPollTimer); setTermPollTimer(null); }
  closeTermWs();
}
async function sendTermInput(raw) {
  if (!activeTermId) return;
  if (termWs && termWs.readyState === 1) {
    termWs.send(JSON.stringify({ type: "input", data: raw }));
    return;
  }
  await fetch("/api/terminal/write", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id: activeTermId, input: raw }),
  });
  setTimeout(pollActiveTerminal, 150);
}
$("term-new-btn")?.addEventListener("click", async () => {
  const res = await fetch("/api/terminal/open", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({}),
  });
  const d = await res.json().catch(() => ({}));
  if (res.ok && d.session) {
    setActiveTermId(d.session.id);
    termBuffers[activeTermId] = "";
    renderTermOutput();
    connectTermWs(activeTermId);
    await loadTerminalSessions();
  }
});
$("term-refresh-btn")?.addEventListener("click", () => { loadTerminalSessions(); pollActiveTerminal(); });
$("term-clear-btn")?.addEventListener("click", () => {
  if (activeTermId) termBuffers[activeTermId] = "";
  if ($("term-output")) $("term-output").innerHTML = "";
});
$("term-ctrlc-btn")?.addEventListener("click", () => sendTermInput("\u0003"));
$("term-ctrld-btn")?.addEventListener("click", () => sendTermInput("\u0004"));
$("term-kill-btn")?.addEventListener("click", async () => {
  if (!activeTermId) return;
  closeTermWs();
  await fetch("/api/terminal/" + encodeURIComponent(activeTermId), { method: "DELETE" });
  delete termBuffers[activeTermId];
  setActiveTermId(null);
  if ($("term-output")) $("term-output").innerHTML = "";
  await loadTerminalSessions();
});
$("term-input")?.addEventListener("keydown", (e) => {
  if (e.key === "ArrowUp" && termHistory.length) {
    e.preventDefault();
    setTermHistoryIdx(termHistoryIdx < 0 ? termHistory.length - 1 : Math.max(0, termHistoryIdx - 1));
    $("term-input").value = termHistory[termHistoryIdx] || "";
  } else if (e.key === "ArrowDown" && termHistory.length) {
    e.preventDefault();
    if (termHistoryIdx < 0) return;
    setTermHistoryIdx(termHistoryIdx + 1);
    $("term-input").value = termHistoryIdx >= termHistory.length ? "" : (termHistory[termHistoryIdx] || "");
    if (termHistoryIdx >= termHistory.length) setTermHistoryIdx(-1);
  }
});
$("term-form")?.addEventListener("submit", async (e) => {
  e.preventDefault();
  const inp = $("term-input");
  const cmd = inp?.value || "";
  if (!activeTermId) {
    await $("term-new-btn")?.click();
    await new Promise((r) => setTimeout(r, 250));
  }
  if (!activeTermId) return;
  if (cmd.trim()) {
    termHistory.push(cmd);
    if (termHistory.length > 100) termHistory.shift();
    setTermHistoryIdx(-1);
  }
  await sendTermInput(cmd + "\n");
  if (inp) inp.value = "";
});
export { closeTermWs, computeTermGridSize, connectTermWs, loadTerminalSessions, pollActiveTerminal, sendTermInput, startTerminalPolling, stopTerminalPolling };
