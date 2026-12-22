// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { hideHero } from "./markdown.js";
import { t } from "./i18n.js";
import { $, openToolCards, transcript } from "./state.js";

let activeWorkGroup = null;
const CHEVRON_SVG = `<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><polyline points="9 6 15 12 9 18"/></svg>`;

function resetWorkGroup() {
  activeWorkGroup = null;
  openToolCards.clear();
}

function thinkingLabel() { return t("dyn_thinking"); }

/** Heading of a thinking card. Without readable text it names what the
 * provider reported, so reasoning does not look switched off. */
function setThinkingSummary(node, tokens = 0) {
  const label = tokens > 0 ? t("dyn_reasoning_encrypted", tokens) : thinkingLabel();
  node.querySelector(":scope > summary").innerHTML = `<span class="thinking-pulse"></span><span>${label}</span>${tokens > 0 ? "" : CHEVRON_SVG}`;
  node.classList.toggle("no-text", tokens > 0);
}

/** Empty card for a step; goes above the answer it belongs to. */
function newThinkingCard(before) {
  hideHero();
  const node = document.createElement("details");
  node.className = "thinking-card";
  node.innerHTML = `<summary></summary><div class="thinking-body"></div>`;
  setThinkingSummary(node);
  transcript.insertBefore(node, before?.parentNode === transcript ? before : null);
  return node;
}

function updateWorkGroupSummary(group, finished) {
  if (!group) return;
  const count = Number(group.dataset.toolCount || 0);
  const sum = group.querySelector(":scope > summary");
  if (!sum) return;
  if (finished) {
    group.classList.add("done");
    const lbl = count > 1 ? `${t("dyn_worked")} (${count})` : t("dyn_worked");
    sum.innerHTML = `<span class="thinking-pulse"></span><span>${lbl}</span>${CHEVRON_SVG}`;
  } else {
    group.classList.remove("done");
    const lbl = count > 1 ? `${t("dyn_working")} (${count})` : t("dyn_working");
    sum.innerHTML = `<span class="thinking-pulse"></span><span>${lbl}</span>${CHEVRON_SVG}`;
  }
}

function ensureWorkGroup(initialDone) {
  if (!activeWorkGroup || !activeWorkGroup.isConnected) {
    const g = document.createElement("details");
    g.className = "work-group" + (initialDone ? " done" : "");
    g.dataset.toolCount = "0";
    g.innerHTML = `<summary><span class="thinking-pulse"></span><span>${initialDone ? t("dyn_worked") : t("dyn_working")}</span>${CHEVRON_SVG}</summary><div class="work-group-body"></div>`;
    transcript.appendChild(g);
    activeWorkGroup = g;
  }
  return activeWorkGroup;
}

function addThinkingBlock(text, done) {
  if (!text || !text.trim()) return null;
  const node = newThinkingCard(null);
  node.classList.toggle("done", Boolean(done));
  node.querySelector(".thinking-body").textContent = text;
  return node;
}

function toolStatusPrefix(done, isErr) {
  if (!done) return t("dyn_tool_running");
  if (isErr) return t("dyn_tool_error");
  return t("dyn_tool_done");
}
function addToolCard(name, args, done, isErr, preview) {
  hideHero();
  if (done && openToolCards.has(name)) {
    const existing = openToolCards.get(name);
    existing.className = "tool-card " + (isErr ? "err" : "ok");
    const sum = existing.querySelector("summary");
    if (sum) sum.textContent = toolStatusPrefix(true, isErr) + name;
    if (preview) {
      let out = existing.querySelector(".tool-out");
      if (!out) {
        out = document.createElement("pre");
        out.className = "tool-out";
        existing.appendChild(out);
      }
      out.textContent = preview;
    }
    if (preview !== undefined) openToolCards.delete(name);
    if (activeWorkGroup && openToolCards.size === 0) {
      updateWorkGroupSummary(activeWorkGroup, true);
    }
    transcript.scrollTop = transcript.scrollHeight;
    return;
  }
  if (!done && openToolCards.has(name)) {
    const prev = openToolCards.get(name);
    if (!prev.classList.contains("err")) {
      prev.className = "tool-card ok";
      const ps = prev.querySelector("summary");
      if (ps) ps.textContent = toolStatusPrefix(true, false) + name;
    }
    openToolCards.delete(name);
  }
  const group = ensureWorkGroup(done);
  const bodyWrap = group.querySelector(".work-group-body");
  const d = document.createElement("details");
  d.className = "tool-card " + (done ? (isErr ? "err" : "ok") : "");
  const head = document.createElement("summary");
  head.className = "tool-head";
  head.textContent = toolStatusPrefix(done, isErr) + name;
  d.appendChild(head);
  if (args) {
    const body = document.createElement("pre");
    body.className = "tool-args";
    body.textContent = typeof args === "string" ? args : JSON.stringify(args, null, 2);
    d.appendChild(body);
  }
  if (!done) openToolCards.set(name, d);
  if (bodyWrap) bodyWrap.appendChild(d);
  group.dataset.toolCount = String(Number(group.dataset.toolCount || 0) + 1);
  updateWorkGroupSummary(group, done && openToolCards.size === 0);
  transcript.scrollTop = transcript.scrollHeight;
}
function finalizeOpenToolCards() {
  for (const [name, card] of openToolCards.entries()) {
    if (!card.classList.contains("err")) {
      card.className = "tool-card ok";
      const sum = card.querySelector("summary");
      if (sum) sum.textContent = toolStatusPrefix(true, false) + name;
    }
  }
  openToolCards.clear();
  if (activeWorkGroup) {
    updateWorkGroupSummary(activeWorkGroup, true);
    activeWorkGroup = null;
  }
}

export { CHEVRON_SVG, activeWorkGroup, addThinkingBlock, addToolCard, ensureWorkGroup, finalizeOpenToolCards, newThinkingCard, resetWorkGroup, setThinkingSummary, thinkingLabel, toolStatusPrefix, updateWorkGroupSummary };
