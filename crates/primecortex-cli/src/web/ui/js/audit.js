// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { addMsg, escapeHtml } from "./markdown.js";
import { loadMentions } from "./mentions.js";
import { t } from "./i18n.js";
import { $, currentId } from "./state.js";

// --- Audit & OTel ---
async function loadAudit() {
  const tbody = $("audit-tbody"); tbody.innerHTML = "";
  try {
    const res = await fetch("/api/audit?days=90&limit=50"); if (!res.ok) return;
    const data = await res.json();
    const rows = data.rows || data.entries || [];
    if (!rows.length) {
      const tr = document.createElement("tr");
      tr.innerHTML = `<td colspan="4" class="hint">${t("dyn_no_audit_rows")}</td>`;
      tbody.appendChild(tr);
      return;
    }
    for (const row of rows) {
      const tr = document.createElement("tr");
      tr.innerHTML = `<td class="mono">${escapeHtml(new Date((row.created_at || 0) * 1000).toLocaleString())}</td><td class="mono">${escapeHtml(row.tool || "")}</td><td>${escapeHtml(row.status || "")}</td><td>${escapeHtml((row.detail || "").slice(0, 120))}</td>`;
      tbody.appendChild(tr);
    }
  } catch (e) {}
}
$("audit-refresh").addEventListener("click", loadAudit);

$("otel-btn").addEventListener("click", async () => {
  if (!currentId) return;
  activateView("audit");
  const res = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/otel");
  if (res.ok) { $("otel-output").textContent = JSON.stringify(await res.json(), null, 2); }
});

// --- Assistants ---
async function loadAssistants() {
  const ul = $("assistants-list"); ul.innerHTML = "";
  try {
    const res = await fetch("/api/assistants"); if (!res.ok) return;
    const data = await res.json();
    for (const a of data.assistants || []) {
      const li = document.createElement("li"); li.className = "session-row";
      li.textContent = "@assistant:" + a.name + " (" + a.agent_id + ")";
      const del = document.createElement("button"); del.type = "button"; del.className = "btn secondary"; del.textContent = t("dyn_delete_word");
      del.onclick = async () => { await fetch("/api/assistants/" + encodeURIComponent(a.name), { method: "DELETE" }); await loadAssistants(); };
      li.appendChild(del); ul.appendChild(li);
    }
  } catch (e) {}
}

$("as-save").addEventListener("click", async () => {
  const name = $("as-name").value.trim(); const agent = $("as-agent").value.trim();
  if (!name || !agent) { addMsg("system", t("dyn_assistant_needs")); return; }
  const rawOptions = $("as-options").value.trim(); const options = {};
  if (rawOptions) {
    for (const pair of rawOptions.split(",")) {
      const eq = pair.indexOf("=");
      if (eq > 0) options[pair.slice(0, eq).trim()] = pair.slice(eq + 1).trim();
    }
  }
  const res = await fetch("/api/assistants", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ name, agent_id: agent, options, standing_instructions: $("as-instructions").value }),
  });
  if (res.ok) {
    $("as-name").value = ""; $("as-agent").value = ""; $("as-options").value = ""; $("as-instructions").value = "";
    await loadAssistants(); await loadMentions();
  }
});

async function pollBackground() {
  try {
    const res = await fetch("/api/background");
    if (res.ok) { const b = await res.json(); $("background").textContent = "bg: " + b.total; }
  } catch (e) {}
}
setInterval(pollBackground, 2000);
export { loadAssistants, loadAudit, pollBackground };
