// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { addRefineCard, addSteerCard, addTaskCard, askApproval } from "./approvals.js";
import { renderAttachmentPreviewBar, renderMessageAttachmentCards } from "./attachments.js";
import { autoSizePrompt } from "./inspector.js";
import { addMsg, renderMarkdown } from "./markdown.js";
import { handleWebSlash } from "./mentions.js";
import { attachLiveSessionStream, loadSessions, newSession } from "./sessions.js";
import { notifyBrowserAgentState, setSplitAgentBanner } from "./split-browser-a.js";
import { t } from "./i18n.js";
import { notifyTurn } from "./shell-notify.js";
import { $, busy, currentApprovalMode, currentId, openToolCards, pendingAttachments, picker, setBusy, setPendingAttachments, transcript } from "./state.js";
import { addToolCard, finalizeOpenToolCards, newThinkingCard, resetWorkGroup, setThinkingSummary } from "./workgroup.js";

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
    if (res.ok) addSteerCard({ from: t("dyn_you_live"), text });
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
  const userMsgEl = addMsg("user", text || t("dyn_analyze_attachments"));
  if (sentAttachments.length > 0 && userMsgEl) {
    renderMessageAttachmentCards(userMsgEl, sentAttachments);
  }
  setBusy(true);
  $("send").title = t("dyn_steer_live");
  $("send").setAttribute("aria-label", t("dyn_steer_aria"));
  $("stop-turn").style.display = "inline-flex";
  $("prompt").placeholder = t("dyn_steer_ph");

  let assistantNode = null;
  let assistantText = "";
  let thinkingNode = null;
  let thinkingText = "";
  let usedBrowserThisTurn = false;
  let thinkingFinalized = false;
  let reasoningTokens = 0;
  const finishThinking = () => {
    if (!thinkingNode || thinkingFinalized) return;
    thinkingFinalized = true;
    thinkingNode.classList.add("done");
  };
  // Reasoned, but the provider sent no text to read.
  const showReasoningTokens = (tokens) => {
    reasoningTokens = tokens;
    if (thinkingText.trim() || reasoningTokens <= 0) return;
    ensureThinking();
    setThinkingSummary(thinkingNode, reasoningTokens);
  };
  const ensureAssistant = () => {
    finishThinking();
    if (!assistantNode) assistantNode = addMsg("assistant", "");
    return assistantNode;
  };
  const ensureThinking = () => {
    if (!thinkingNode) {
      thinkingNode = newThinkingCard(assistantNode);
    }
    // Text arrived after all: back to the ordinary heading.
    if (thinkingText.trim() && thinkingNode.classList.contains("no-text")) setThinkingSummary(thinkingNode);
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
        } else if (event === "reasoning_usage") {
          // One event per step.
          showReasoningTokens(reasoningTokens + Number(payload.reasoning_tokens || 0));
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
          if (String(payload.tool || "").startsWith("browser.")) notifyBrowserAgentState("result");
          if (String(payload.tool || "").startsWith("browser.") && String(payload.preview || "").includes('"captcha_detected":true')) {
            setSplitAgentBanner("captcha", t("dyn_captcha"));
          }
        } else if (event === "approval_requested") {
          notifyTurn(currentId, "approval");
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
          notifyTurn(currentId, "done");
          showReasoningTokens(Number(payload?.usage?.reasoning_tokens || 0) || reasoningTokens);
          finishThinking();
          finalizeOpenToolCards();
          if (usedBrowserThisTurn) {
            notifyBrowserAgentState("done");
          }
          if (payload && payload.finished_cleanly === false && !payload.cancelled) {
            const sr = String(payload.stop_reason || "");
            let notice = "";
            if (sr === "max_steps") {
              notice = t("dyn_note_max_steps", payload.steps || 80);
            } else if (sr === "stall_aborted") {
              notice = t("dyn_note_stall");
            } else if (!assistantText.trim()) {
              notice = t("dyn_note_no_reply");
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
    addMsg("system", t("dyn_conn_lost", e));
  } finally {
    setBusy(false);
    $("send").title = t("senden");
    $("send").setAttribute("aria-label", t("send_message"));
    $("send").classList.toggle("ready", ($("prompt")?.value || "").trim().length > 0);
    $("stop-turn").style.display = "none";
    $("prompt").placeholder = t("dyn_ask_pc");
    openToolCards.clear();
  }
});
$("stop-turn")?.addEventListener("click", async () => {
  if (!currentId) return;
  await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/cancel", { method: "POST" });
});

