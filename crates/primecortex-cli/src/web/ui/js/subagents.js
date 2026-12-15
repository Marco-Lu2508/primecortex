// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

async function loadSubagentsTree() {
  const box = $("subagents-list"); if (!box) return;
  const r = await fetch("/api/subagents"); if (!r.ok) return;
  const d = await r.json();
  const items = d.subagents || [];
  if (!items.length) {
    box.textContent = t("dyn_no_subagents", d.max_depth || 3);
    return;
  }
  box.innerHTML = "";
  for (const s of items) {
    const row = document.createElement("div");
    row.style.cssText = `padding:8px 10px;margin:6px 0;margin-left:${Math.max(0, (s.depth || 1) - 1) * 18}px;border-left:2px solid var(--accent);background:var(--bg-soft,rgba(255,255,255,0.03));border-radius:6px;`;
    const head = document.createElement("div");
    head.style.cssText = "display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;";
    const badge = document.createElement("span");
    badge.className = "mono";
    badge.innerHTML = `<strong>${escapeHtml(s.id)}</strong> <span class="hint">d${s.depth}/${s.max_depth}, ${escapeHtml(s.status)}${s.read_only ? ", ro" : ""}, ${s.steps} ${t("dyn_steps_word")}, ${s.elapsed_ms}ms</span>`;
    const actions = document.createElement("div");
    actions.style.cssText = "display:flex;gap:6px;";
    if (s.status === "running") {
      const steerBtn = document.createElement("button");
      steerBtn.className = "btn secondary"; steerBtn.type = "button"; steerBtn.textContent = t("dyn_steer_word");
      steerBtn.onclick = async () => {
        const msg = prompt(t("dyn_steer_prompt", s.id));
        if (!msg) return;
        await fetch("/api/subagents/" + encodeURIComponent(s.id) + "/steer", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ message: msg }) });
        loadSubagentsTree();
      };
      const stopBtn = document.createElement("button");
      stopBtn.className = "btn secondary"; stopBtn.type = "button"; stopBtn.textContent = t("dyn_stop_word");
      stopBtn.onclick = async () => {
        await fetch("/api/subagents/" + encodeURIComponent(s.id) + "/stop", { method: "POST" });
        loadSubagentsTree();
      };
      actions.append(steerBtn, stopBtn);
    } else {
      const contBtn = document.createElement("button");
      contBtn.className = "btn secondary"; contBtn.type = "button"; contBtn.textContent = t("dyn_continue_word");
      contBtn.onclick = async () => {
        const msg = prompt(t("dyn_followup_prompt", s.id));
        if (!msg) return;
        await fetch("/api/subagents/" + encodeURIComponent(s.id) + "/continue", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ message: msg }) });
        loadSubagentsTree();
      };
      actions.append(contBtn);
    }
    head.append(badge, actions);
    const goal = document.createElement("div");
    goal.className = "hint"; goal.style.marginTop = "4px";
    goal.textContent = s.goal || "";
    row.append(head, goal);
    if (s.summary) {
      const sum = document.createElement("pre");
      sum.className = "mono"; sum.style.cssText = "white-space:pre-wrap;margin:6px 0 0;font-size:12px;max-height:110px;overflow:auto;";
      sum.textContent = s.summary;
      row.append(sum);
    }
    box.appendChild(row);
  }
}
$("subagents-refresh")?.addEventListener("click", loadSubagentsTree);

export { loadSubagentsTree };
