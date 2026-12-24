// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { loadMemoryGraph } from "./memory-graph.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Learning ---
let learnTimer = null;

/** State of learning, and the button for the chats from before. */
async function loadLearning() {
  clearTimeout(learnTimer);
  const [status, button] = [$("learn-status"), $("learn-old-chats")];
  if (!status || !button) return;
  const res = await fetch("/api/memory/learn").catch(() => null);
  if (!res?.ok) return;
  const { run, enabled, unread } = await res.json();
  button.style.display = unread > 0 || run.running ? "" : "none";
  button.disabled = run.running;
  button.textContent = t("dyn_learn_old_btn", unread);
  if (run.running) status.textContent = t("dyn_learn_running", run.done, run.total, run.learned);
  else if (run.error) status.textContent = t("dyn_learn_failed", run.error);
  else if (run.total) status.textContent = t("dyn_learn_done", run.done, run.learned);
  else status.textContent = enabled ? "" : t("dyn_learn_off");
  if (run.running) learnTimer = setTimeout(() => { void loadLearning(); void loadMemory(); }, 2000);
}
$("learn-old-chats")?.addEventListener("click", async () => {
  $("learn-old-chats").disabled = true;
  const res = await fetch("/api/memory/learn", { method: "POST" }).catch(() => null);
  if (res?.ok) { await loadLearning(); return; }
  $("learn-old-chats").disabled = false;
  $("learn-status").textContent = t("dyn_learn_failed", (await res?.json().catch(() => null))?.error || "");
});

// --- Memory ---
async function loadMemory() {
  const box = $("memory-list"); if (!box) return;
  const q = encodeURIComponent(($("mem-query")?.value || "").trim());
  try {
    const res = await fetch("/api/memory?q=" + q); if (!res.ok) return;
    const data = await res.json(); const list = data.memories || [];
    if (!list.length) { box.textContent = t("dyn_no_memories"); return; }
    box.innerHTML = "";
    for (const m of list) {
      const row = document.createElement("div");
      row.style.cssText = "padding:7px 0;border-bottom:1px solid var(--border);display:flex;gap:8px;align-items:flex-start;justify-content:space-between;";
      const info = document.createElement("div");
      info.style.minWidth = "0";
      info.innerHTML = `<div class="row" style="gap:5px;margin-bottom:4px;flex-wrap:wrap;"><span class="meta-pill">${escapeHtml(t(m.kind))}</span><span class="meta-pill mono">${escapeHtml(String(m.id).slice(0, 8))}</span></div><div>${escapeHtml(m.text)}</div>`;
      const acts = document.createElement("div"); acts.className = "row"; acts.style.flexShrink = "0";
      const fromBtn = document.createElement("button"); fromBtn.type = "button"; fromBtn.className = "btn secondary"; fromBtn.textContent = t("dyn_from_word");
      fromBtn.onclick = () => { $("link-from").value = m.id; };
      const toBtn = document.createElement("button"); toBtn.type = "button"; toBtn.className = "btn secondary"; toBtn.textContent = t("dyn_to_word");
      toBtn.onclick = () => { $("link-to").value = m.id; };
      const del = document.createElement("button"); del.type = "button"; del.className = "btn secondary"; del.textContent = t("dyn_forget_word");
      del.onclick = async () => { await fetch("/api/memory/" + encodeURIComponent(m.id), { method: "DELETE" }); await loadMemory(); await loadMemoryGraph(); };
      acts.append(fromBtn, toBtn, del);
      row.appendChild(info); row.appendChild(acts); box.appendChild(row);
    }
  } catch (e) { box.textContent = t("dyn_memories_load_failed"); }
}
$("mem-search").addEventListener("click", loadMemory);
$("mem-save").addEventListener("click", async () => {
  const text = $("mem-text").value.trim(); if (!text) return;
  const kind = $("mem-kind").value;
  const res = await fetch("/api/memory", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ text, kind }),
  });
  if (res.ok) { $("mem-text").value = ""; await loadMemory(); }
});

export { loadLearning, loadMemory };
