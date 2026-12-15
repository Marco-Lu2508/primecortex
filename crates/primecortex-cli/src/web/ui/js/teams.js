// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Teams ---
async function loadTeams() {
  const box = $("teams-list"); const sel = $("team-select");
  try {
    const res = await fetch("/api/teams"); if (!res.ok) return;
    const data = await res.json(); const teams = data.teams || [];
    sel.innerHTML = "";
    if (!teams.length) { box.textContent = t("dyn_no_teams"); return; }
    box.innerHTML = "";
    for (const t of teams) {
      const opt = document.createElement("option"); opt.value = t.name; opt.textContent = t("dyn_team_bots", t.name, (t.members || []).length); sel.appendChild(opt);
      const div = document.createElement("div"); div.style.padding = "7px 0"; div.style.borderBottom = "1px solid var(--border)";
      div.innerHTML = `<strong>${escapeHtml(t.name)}</strong> ${(t.members || []).map(m => `<span class="meta-pill">${escapeHtml(m.name)}</span>`).join(" ")}`;
      box.appendChild(div);
    }
  } catch (e) { box.textContent = t("dyn_teams_load_failed"); }
}

$("team-save").addEventListener("click", async () => {
  const name = $("team-name").value.trim(); if (!name) return;
  let members = [];
  try { members = JSON.parse($("team-members").value || "[]"); } catch (e) { alert(t("dyn_invalid_members")); return; }
  await fetch("/api/teams", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ name, description: "", members, coordinator_prompt: $("team-synth").value.trim() || "" }),
  });
  await loadTeams();
});

$("team-run").addEventListener("click", async () => {
  const name = $("team-select").value; const goal = $("team-task").value.trim();
  if (!name || !goal) return;
  $("team-run").disabled = true;
  try {
    const res = await fetch("/api/teams/" + encodeURIComponent(name) + "/run", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ goal }),
    });
    const data = await res.json();
    $("team-output-card").style.display = "flex";
    $("team-output").textContent = JSON.stringify(data, null, 2);
  } finally { $("team-run").disabled = false; }
});

export { loadTeams };
