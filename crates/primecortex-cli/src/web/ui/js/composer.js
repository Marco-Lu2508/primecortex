// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { addRefineCard, addSteerCard, addTaskCard, askApproval } from "./approvals.js";
import { renderAttachmentPreviewBar, renderMessageAttachmentCards } from "./attachments.js";
import { autoSizePrompt } from "./inspector.js";
import { addMsg, renderMarkdown } from "./markdown.js";
import { handleWebSlash } from "./mentions.js";
import { attachLiveSessionStream, loadSessions, newSession } from "./sessions.js";
import { notifyBrowserAgentState, setSplitAgentBanner } from "./split-browser-a.js";
import { $, busy, currentApprovalMode, currentId, currentLang, openToolCards, pendingAttachments, picker, setBusy, setPendingAttachments, transcript } from "./state.js";
import { CHEVRON_SVG, addToolCard, finalizeOpenToolCards, resetWorkGroup, thinkingLabel } from "./workgroup.js";

$("prompt").addEventListener("keydown", (ev) => {
  if (ev.key === "Enter" && !ev.shiftKey) { ev.preventDefault(); $("chat-form").requestSubmit(); }
  if (ev.key === "Escape") $("mention-picker").classList.remove("open");
});

$("chat-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const input = $("prompt");
  const text = input.value.trim();
  const sentAttachments = pendingAttachments.slice();
  if (!text && sentAttachments.length === 0) return;
  if (busy && currentId) {
    input.value = "";
    autoSizePrompt();
    const res = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/steer", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text }),
    });
    if (res.ok) addSteerCard({ from: "you (live)", text });
    return;
  }
  if (text.startsWith("/") && sentAttachments.length === 0 && handleWebSlash(text)) {
    input.value = "";
    autoSizePrompt();
    return;
  }
  if (busy) return;
  if (!currentId) await newSession();
  input.value = "";
  setPendingAttachments([]);
  renderAttachmentPreviewBar();
  autoSizePrompt();
  const userMsgEl = addMsg("user", text || "Angehängte Datei(en) analysieren");
  if (sentAttachments.length > 0 && userMsgEl) {
    renderMessageAttachmentCards(userMsgEl, sentAttachments);
  }
  setBusy(true);
  $("send").title = "Live steuern";
  $("send").setAttribute("aria-label", "Steer running agent");
  $("stop-turn").style.display = "inline-flex";
  $("prompt").placeholder = "Nachricht senden, um den laufenden Agenten zu steuern...";

  let assistantNode = null;
  let assistantText = "";
  let thinkingNode = null;
  let thinkingText = "";
  let usedBrowserThisTurn = false;
  let thinkingStartMs = null;
  let thinkingFinalized = false;
  const finishThinking = () => {
    if (!thinkingNode || thinkingFinalized) return;
    thinkingFinalized = true;
    thinkingNode.classList.add("done");
    const sum = thinkingNode.querySelector(":scope > summary");
    if (sum) sum.innerHTML = `<span class="thinking-pulse"></span><span>${thinkingLabel()}</span>${CHEVRON_SVG}`;
  };
  const ensureAssistant = () => {
    finishThinking();
    if (!assistantNode) assistantNode = addMsg("assistant", "");
    return assistantNode;
  };
  const ensureThinking = () => {
    if (!thinkingNode) {
      thinkingStartMs = Date.now();
      thinkingNode = document.createElement("details");
      thinkingNode.className = "thinking-card";
      thinkingNode.innerHTML = `<summary><span class="thinking-pulse"></span><span>${thinkingLabel()}</span>${CHEVRON_SVG}</summary><div class="thinking-body"></div>`;
      transcript.appendChild(thinkingNode);
    }
    return thinkingNode.querySelector(".thinking-body");
  };
  resetWorkGroup();

  try {
    const res = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/chat", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        text,
        approval_mode: currentApprovalMode,
        attachments: sentAttachments.map((a) => ({
          id: a.id,
          filename: a.filename,
          mime_type: a.mime_type,
        })),
      }),
    });
    if (!res.ok || !res.body) { addMsg("system", "HTTP " + res.status); return; }
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const frames = buffer.split("\n\n");
      buffer = frames.pop();
      for (const frame of frames) {
        let event = "message"; let data = "";
        for (const line of frame.split("\n")) {
          if (line.startsWith("event:")) event = line.slice(6).trim();
          else if (line.startsWith("data:")) data += line.slice(5).trim();
        }
        if (!data) continue;
        let payload;
        try { payload = JSON.parse(data); } catch (e) { continue; }
        if (event === "text_delta") {
          assistantText += payload.text || "";
          ensureAssistant().innerHTML = renderMarkdown(assistantText);
          transcript.scrollTop = transcript.scrollHeight;
        } else if (event === "thinking_delta") {
          thinkingText += payload.text || "";
          ensureThinking().textContent = thinkingText;
        } else if (event === "tool_started") {
          // Start a fresh assistant message bubble AFTER the tool cards so final replies appear below them cleanly!
          assistantNode = null;
          assistantText = "";
          addToolCard(payload.tool, payload.arguments, false);
          if (String(payload.tool || "").startsWith("browser.")) {
            usedBrowserThisTurn = true;
            notifyBrowserAgentState("working", payload.tool, payload.arguments);
          }
        } else if (event === "tool_finished") {
          addToolCard(payload.tool, null, true, payload.is_error);
        } else if (event === "tool_result") {
          addToolCard(payload.tool, null, true, payload.is_error, payload.preview);
          if (String(payload.tool || "").startsWith("browser.") && String(payload.preview || "").includes('"captcha_detected":true')) {
            setSplitAgentBanner("captcha", "⚠ Abfrage / Captcha erkannt — bitte kurz im Browser lösen");
          }
        } else if (event === "approval_requested") {
          await askApproval(payload);
        } else if (event === "self_refine_feedback") {
          addRefineCard(payload);
        } else if (event === "delegation_updated") {
          addTaskCard(payload);
        } else if (event === "remote_steer") {
          addSteerCard(payload);
        } else if (event === "error") {
          addMsg("system", "Error: " + (payload.error || "unknown"));
        } else if (event === "done") {
          finishThinking();
          finalizeOpenToolCards();
          if (usedBrowserThisTurn) {
            notifyBrowserAgentState("done");
          }
          if (payload && payload.finished_cleanly === false && !payload.cancelled) {
            const de = (typeof currentLang !== "undefined" && currentLang === "de");
            const sr = String(payload.stop_reason || "");
            let notice = "";
            if (sr === "max_steps") {
              notice = de
                ? `Hinweis: Maximale Schrittzahl erreicht (${payload.steps || 80} Schritte). Schreib einfach „weiter“, dann mache ich direkt weiter.`
                : `Note: Reached max step limit (${payload.steps || 80} steps). Send "continue" to keep going.`;
            } else if (sr === "stall_aborted") {
              notice = de
                ? "Hinweis: Ich habe mehrere Schritte keinen Fortschritt mehr erkannt und pausiert. Sag mir kurz, wie ich weitermachen soll, oder schreib „weiter“."
                : "Note: Paused after detecting no further progress. Give a quick hint or send \"continue\".";
            } else if (!assistantText.trim()) {
              notice = de
                ? "Hinweis: Vorgang ohne Abschlussantwort beendet. Schreib „weiter“, falls ich fortfahren soll."
                : "Note: Turn ended without a final reply. Send \"continue\" if you want me to proceed.";
            }
            if (notice) addMsg("system", notice);
          }
          await loadSessions();
          // Refresh sidebar again shortly after so background AI-generated chat titles appear automatically!
          setTimeout(() => { void loadSessions(); }, 2400);
        }
      }
    }
  } catch (e) {
    // Auto-reattach seamlessly if the browser/proxy dropped a long SSE stream while the
    // detached server turn is still running!
    let reattached = false;
    if (currentId) {
      try {
        await new Promise((r) => setTimeout(r, 800));
        const sr = await fetch("/api/sessions");
        if (sr.ok) {
          const sd = await sr.json();
          const cur = (sd.sessions || []).find((s) => s.id === currentId);
          if (cur && cur.running) {
            reattached = true;
          }
        }
      } catch (_) {}
    }
    if (reattached) {
      setBusy(false);
      void attachLiveSessionStream(currentId);
      return;
    }
    addMsg("system", "Verbindung kurz unterbrochen (" + e + ") — bitte Seite neu laden oder „weiter“ senden.");
  } finally {
    setBusy(false);
    $("send").title = "Senden";
    $("send").setAttribute("aria-label", "Send message");
    $("send").classList.toggle("ready", ($("prompt")?.value || "").trim().length > 0);
    $("stop-turn").style.display = "none";
    $("prompt").placeholder = "Frag etwas, @ für Dateien, / für Aktionen...";
    openToolCards.clear();
  }
});
$("stop-turn")?.addEventListener("click", async () => {
  if (!currentId) return;
  await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/cancel", { method: "POST" });
});

