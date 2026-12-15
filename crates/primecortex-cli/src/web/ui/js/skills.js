// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Skills ---
async function loadSkills() {
  const box = $("skills-list"); if (!box) return;
  try {
    const res = await fetch("/api/skills"); if (!res.ok) return;
    const data = await res.json(); const list = data.skills || [];
    if (!list.length) { box.textContent = t("dyn_no_skills"); }
    else {
      box.innerHTML = "";
      for (const s of list) {
        const row = document.createElement("div");
        row.style.cssText = "padding:7px 0;border-bottom:1px solid var(--border);display:flex;gap:8px;align-items:center;justify-content:space-between;";
        const info = document.createElement("div");
        const layerBadge = s.layer && s.layer !== "personal"
          ? ` <span class="meta-pill ok">${escapeHtml(s.layer)}</span>`
          : "";
        info.innerHTML = `<strong>${escapeHtml(s.name)}</strong> <span class="meta-pill">${escapeHtml(s.status)}</span>${layerBadge} ${escapeHtml(s.description || "")}`;
        const edit = document.createElement("button"); edit.type = "button"; edit.className = "btn secondary"; edit.textContent = t("dyn_edit_word");
        edit.onclick = async () => {
          const r = await fetch("/api/skills/" + encodeURIComponent(s.name));
          if (r.ok) { const d = await r.json(); $("skill-raw").value = d.raw || ""; }
        };
        row.appendChild(info); row.appendChild(edit); box.appendChild(row);
      }
    }
    const catBox = $("skills-catalog");
    if (catBox) {
      const cr = await fetch("/api/skills/catalog");
      if (cr.ok) {
        const cd = await cr.json();
        catBox.innerHTML = "";
        for (const c of cd.catalog || []) {
          const row = document.createElement("div");
          row.style.cssText = "padding:6px 0;border-bottom:1px solid var(--border);display:flex;gap:8px;align-items:center;justify-content:space-between;";
          const info = document.createElement("div");
          info.innerHTML = `<strong>${escapeHtml(c.name)}</strong> ${escapeHtml(c.description || "")}`;
          const inst = document.createElement("button"); inst.type = "button"; inst.className = "btn secondary"; inst.textContent = t("dyn_install");
          inst.onclick = async () => {
            await fetch("/api/skills/catalog", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ name: c.name }) });
            await loadSkills();
          };
          row.append(info, inst);
          catBox.appendChild(row);
        }
      }
    }
  } catch (e) { box.textContent = t("dyn_skills_load_failed"); }
}
$("skill-save").addEventListener("click", async () => {
  const raw = $("skill-raw").value.trim(); if (!raw) return;
  const res = await fetch("/api/skills", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ raw }),
  });
  if (res.ok) { await loadSkills(); }
});

export { loadSkills };
