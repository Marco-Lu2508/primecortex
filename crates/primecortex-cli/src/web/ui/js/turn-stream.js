// The running turn of the chat on screen.
//
// Several chats can work at the same time, but only one is shown. When the
// user goes to another chat, this window stops listening; the server goes
// on. Coming back, it gets everything so far and then what follows.
import { addRefineCard, addSteerCard, addTaskCard, askApproval } from "./approvals.js";
import { t } from "./i18n.js";
import { addMsg, renderMarkdown } from "./markdown.js";
import { loadSessions, openSession } from "./sessions.js";
import { notifyTurn } from "./shell-notify.js";
import { $, currentId, openToolCards, sessionsCache, setBusy, transcript } from "./state.js";
import { explainEarlyEnd } from "./turn-end.js";
import { addToolCard, finalizeOpenToolCards, newThinkingCard, resetWorkGroup, setThinkingSummary } from "./workgroup.js";

/** Tell the browser panel what the agent does there. An event, so that the
 * transcript does not load the whole panel. */
const notifyBrowserAgentState = (state, tool, args) => document.dispatchEvent(new CustomEvent("pc:browser-agent", { detail: { state, tool, args } }));

/** The stream on screen, or null while the chat rests. */
let shown = null;

function showRunning(on, placeholder = "") {
  setBusy(on);
  const [send, stop, prompt] = [$("send"), $("stop-turn"), $("prompt")];
  if (send) {
    send.title = t(on ? "dyn_steer_live" : "senden");
    send.setAttribute("aria-label", t(on ? "dyn_steer_aria" : "send_message"));
    send.classList.toggle("ready", (prompt?.value || "").trim().length > 0);
  }
  if (stop) stop.style.display = on ? "inline-flex" : "none";
  if (prompt) prompt.placeholder = t(on ? placeholder : "dyn_ask_pc");
}

/** Split server-sent events into `[name, payload]`; the rest is incomplete. */
function parseFrames(buffer) {
  const frames = buffer.split("\n\n");
  const rest = frames.pop();
  const events = [];
  for (const frame of frames) {
    let name = "message";
    let data = "";
    for (const line of frame.split("\n")) {
      if (line.startsWith("event:")) name = line.slice(6).trim();
      else if (line.startsWith("data:")) data += line.slice(5).trim();
    }
    if (!data) continue;
    try { events.push([name, JSON.parse(data)]); } catch (_) {}
  }
  return { events, rest };
}

/** Draws the events of one turn into the transcript. */
class TurnView {
  constructor(chatId, live) {
    this.chatId = chatId;
    // While the past is repeated nothing is announced and the browser
    // panel stays as it is.
    this.live = live;
    this.answer = null;
    this.text = "";
    this.thinking = null;
    this.thinkingText = "";
    this.reasoningTokens = 0;
    this.usedBrowser = false;
    this.browserCall = null;
    this.done = false;
    resetWorkGroup();
  }

  thinkingCard() {
    this.thinking ||= newThinkingCard(this.answer);
    // Text arrived after all: back to the ordinary heading.
    if (this.thinkingText.trim() && this.thinking.classList.contains("no-text")) setThinkingSummary(this.thinking);
    return this.thinking;
  }

  /** Reasoned, but the provider sent no text to read. */
  showTokens(tokens) {
    this.reasoningTokens = tokens;
    if (tokens > 0 && !this.thinkingText.trim()) setThinkingSummary(this.thinkingCard(), tokens);
  }

  browser(state, payload) {
    if (!String(payload.tool || "").startsWith("browser.")) return;
    this.usedBrowser = true;
    this.browserCall = state === "working" ? payload : null;
    if (!this.live) return;
    notifyBrowserAgentState(state, payload.tool, payload.arguments);
    if (String(payload.preview || "").includes('"captcha_detected":true')) notifyBrowserAgentState("captcha");
  }

  handle(event, payload) {
    switch (event) {
      case "live":
        this.live = true;
        if (this.usedBrowser) this.browser(this.browserCall ? "working" : "result", this.browserCall || { tool: "browser." });
        break;
      case "text_delta":
      case "delta":
        if (!payload.text) break;
        this.text += payload.text;
        this.thinking?.classList.add("done");
        this.answer ||= addMsg("assistant", "");
        this.answer.innerHTML = renderMarkdown(this.text);
        transcript.scrollTop = transcript.scrollHeight;
        break;
      case "thinking_delta":
        this.thinkingText += payload.text || "";
        this.thinkingCard().querySelector(".thinking-body").textContent = this.thinkingText;
        break;
      case "reasoning_usage":
        // One event per step.
        this.showTokens(this.reasoningTokens + Number(payload.reasoning_tokens || 0));
        break;
      case "tool_started":
        // The final answer appears below the tool cards.
        this.answer = null;
        this.text = "";
        addToolCard(payload.tool || "tool", payload.arguments, false);
        this.browser("working", payload);
        break;
      case "tool_finished":
        addToolCard(payload.tool || "tool", null, true, Boolean(payload.is_error));
        break;
      case "tool_result":
        addToolCard(payload.tool || "tool", null, true, Boolean(payload.is_error), payload.preview || payload.output || "");
        this.browser("result", payload);
        break;
      case "approval_requested":
        if (this.live) notifyTurn(this.chatId, "approval");
        void askApproval(payload, transcript, this.chatId);
        break;
      case "self_refine_feedback": addRefineCard(payload); break;
      case "delegation_updated": addTaskCard(payload); break;
      case "remote_steer": addSteerCard(payload); break;
      case "error":
        this.done = true;
        addMsg("system", "Error: " + (payload.error || "unknown"));
        break;
      case "done": this.finish(payload); break;
      default:
    }
  }

  finish(payload) {
    this.done = true;
    if (this.live) notifyTurn(this.chatId, "done");
    this.showTokens(Number(payload?.usage?.reasoning_tokens || 0) || this.reasoningTokens);
    this.thinking?.classList.add("done");
    finalizeOpenToolCards();
    if (this.usedBrowser) notifyBrowserAgentState("done");
    if (payload.text && !this.text) addMsg("assistant", payload.text);
    explainEarlyEnd(payload, this.text || payload.text);
  }
}

/** Stop listening to the chat on screen; its turn goes on. */
function leaveStream() {
  const stream = shown;
  if (!stream) return;
  shown = null;
  void stream.reader?.cancel().catch(() => {});
  // Until the list is loaded again: its end is reported from there.
  const entry = sessionsCache.find((s) => s.id === stream.chatId);
  if (entry && !stream.view.done) entry.running = true;
  notifyBrowserAgentState("left");
  showRunning(false);
  openToolCards.clear();
}

/** Show a turn of `chatId`. `request` starts or joins it and returns the
 * response. */
async function follow(chatId, request, { live, placeholder }) {
  leaveStream();
  const stream = { chatId, reader: null, view: new TurnView(chatId, live) };
  shown = stream;
  showRunning(true, placeholder);
  let lost = null;
  try {
    const res = await request();
    // Left meanwhile: the request itself had to arrive, its answer not.
    if (shown !== stream) { void res.body?.cancel().catch(() => {}); return; }
    if (!res.ok || !res.body) {
      if (live) addMsg("system", "HTTP " + res.status);
      return;
    }
    stream.reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    for (;;) {
      const { value, done } = await stream.reader.read();
      if (shown !== stream) return;
      if (done) break;
      const parsed = parseFrames(buffer + decoder.decode(value, { stream: true }));
      buffer = parsed.rest;
      for (const [event, payload] of parsed.events) stream.view.handle(event, payload);
    }
  } catch (e) {
    lost = e;
  } finally {
    if (shown === stream) {
      shown = null;
      showRunning(false);
      openToolCards.clear();
      if (lost) await reconnect(chatId, lost);
      await loadSessions().catch(() => {});
      // The title of a new chat is written in the background.
      setTimeout(() => { void loadSessions().catch(() => {}); }, 2400);
    }
  }
}

/** The connection broke while the server may still be working. */
async function reconnect(chatId, error) {
  await new Promise((r) => setTimeout(r, 800));
  if (currentId !== chatId) return;
  await loadSessions().catch(() => {});
  if (sessionsCache.find((s) => s.id === chatId)?.running) await openSession(chatId);
  else addMsg("system", t("dyn_conn_lost", error));
}

/** Start a turn with a message of the user. */
const sendTurn = (chatId, body) => follow(chatId, () => fetch("/api/sessions/" + encodeURIComponent(chatId) + "/chat", {
  method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
}), { live: true, placeholder: "dyn_steer_ph" });

/** Join a turn that is already running. */
const attachLiveSessionStream = (chatId) => follow(chatId, () => fetch("/api/sessions/" + encodeURIComponent(chatId) + "/stream"), {
  live: false, placeholder: "dyn_bg_running_ph",
});

export { attachLiveSessionStream, leaveStream, parseFrames, sendTurn };
