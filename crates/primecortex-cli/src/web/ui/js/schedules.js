// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Cron Schedules ---
async function loadSchedules() {
  const box = $("schedules-list"); if (!box) return;
  try {
    const res = await fetch("/api/schedules"); if (!res.ok) return;
    const data = await res.json(); const list = data.jobs || [];
    if (!list.length) { box.textContent = t("dyn_no_schedules"); return; }
    box.innerHTML = "";
    for (const j of list) {
      const row = document.createElement("div");
      row.style.cssText = "padding:7px 0;border-bottom:1px solid var(--border);display:flex;gap:8px;align-items:center;justify-content:space-between;flex-wrap:wrap;";
      const info = document.createElement("div");
      info.innerHTML = `<strong>${escapeHtml(j.label || j.id)}</strong> <span class="meta-pill mono">${escapeHtml(j.expression)}</span> <span class="meta-pill">${j.paused ? t("dyn_paused_word") : t("dyn_active_word")}</span>`;
      const actions = document.createElement("div"); actions.className = "row";
      const tog = document.createElement("button"); tog.type = "button"; tog.className = "btn secondary";
      tog.textContent = j.paused ? t("dyn_resume_word") : t("dyn_pause_word");
      tog.onclick = async () => { await fetch("/api/schedules/" + encodeURIComponent(j.id) + "/toggle", { method: "POST" }); await loadSchedules(); };
      const del = document.createElement("button"); del.type = "button"; del.className = "btn secondary"; del.textContent = t("dyn_delete_word");
      del.onclick = async () => { await fetch("/api/schedules/" + encodeURIComponent(j.id), { method: "DELETE" }); await loadSchedules(); };
      actions.appendChild(tog); actions.appendChild(del);
      row.appendChild(info); row.appendChild(actions); box.appendChild(row);
    }
  } catch (e) { box.textContent = t("dyn_schedules_load_failed"); }
}

$("sched-save").addEventListener("click", async () => {
  const label = $("sched-label").value.trim();
  const expression = $("sched-expr").value.trim();
  const zone = $("sched-zone").value.trim() || "UTC";
  const prompt = $("sched-prompt").value.trim();
  if (!label || !expression || !prompt) return;
  const res = await fetch("/api/schedules", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ label, expression, zone, prompt }),
  });
  if (res.ok) { $("sched-label").value = ""; $("sched-prompt").value = ""; await loadSchedules(); }
});

export { loadSchedules };
