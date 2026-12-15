// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { hideHero } from "./markdown.js";
import { $, currentLang, openToolCards, transcript } from "./state.js";

let activeWorkGroup = null;
const CHEVRON_SVG = `<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2"><polyline points="9 6 15 12 9 18"/></svg>`;

function resetWorkGroup() {
  activeWorkGroup = null;
  openToolCards.clear();
}

function workLabels() {
  return {
    de: { busy: "Arbeite…", done: "Gearbeitet", thinking: "Denken" },
    fr: { busy: "En cours…", done: "Terminé", thinking: "Réflexion" },
    es: { busy: "Trabajando…", done: "Hecho", thinking: "Pensando" },
    ja: { busy: "作業中…", done: "完了", thinking: "思考中" },
    zh: { busy: "进行中…", done: "已完成", thinking: "思考中" },
  }[currentLang] || { busy: "Working…", done: "Worked", thinking: "Thinking" };
}
function thinkingLabel() { return workLabels().thinking; }

function updateWorkGroupSummary(group, finished) {
  if (!group) return;
  const count = Number(group.dataset.toolCount || 0);
  const sum = group.querySelector(":scope > summary");
  if (!sum) return;
  const labels = workLabels();
  if (finished) {
    group.classList.add("done");
    const lbl = count > 1 ? `${labels.done} (${count})` : labels.done;
    sum.innerHTML = `<span class="thinking-pulse"></span><span>${lbl}</span>${CHEVRON_SVG}`;
  } else {
    group.classList.remove("done");
    const lbl = count > 1 ? `${labels.busy} (${count})` : labels.busy;
    sum.innerHTML = `<span class="thinking-pulse"></span><span>${lbl}</span>${CHEVRON_SVG}`;
  }
}

function ensureWorkGroup(initialDone) {
  if (!activeWorkGroup || !activeWorkGroup.isConnected) {
    const g = document.createElement("details");
    g.className = "work-group" + (initialDone ? " done" : "");
    g.dataset.toolCount = "0";
    const labels = workLabels();
    g.innerHTML = `<summary><span class="thinking-pulse"></span><span>${initialDone ? labels.done : labels.busy}</span>${CHEVRON_SVG}</summary><div class="work-group-body"></div>`;
    transcript.appendChild(g);
    activeWorkGroup = g;
  }
  return activeWorkGroup;
}

function addThinkingBlock(text, done) {
  if (!text || !text.trim()) return null;
  hideHero();
  const node = document.createElement("details");
  node.className = "thinking-card" + (done ? " done" : "");
  node.innerHTML = `<summary><span class="thinking-pulse"></span><span>${thinkingLabel()}</span>${CHEVRON_SVG}</summary><div class="thinking-body"></div>`;
  node.querySelector(".thinking-body").textContent = text;
  transcript.appendChild(node);
  return node;
}

function toolStatusPrefix(done, isErr) {
  const de = (typeof currentLang !== "undefined" && currentLang === "de");
  if (!done) return de ? "⟳ Läuft: " : "⟳ Running: ";
  if (isErr) return de ? "✕ Fehler: " : "✕ Error: ";
  return de ? "✓ Fertig: " : "✓ Done: ";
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

export { CHEVRON_SVG, activeWorkGroup, addThinkingBlock, addToolCard, ensureWorkGroup, finalizeOpenToolCards, resetWorkGroup, thinkingLabel, toolStatusPrefix, updateWorkGroupSummary };
