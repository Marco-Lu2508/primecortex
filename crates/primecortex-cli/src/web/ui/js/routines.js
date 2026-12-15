// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Routines ---
async function loadRoutines() {
  const box = $("routines-list");
  try {
    const res = await fetch("/api/routines"); if (!res.ok) return;
    const data = await res.json(); const list = data.routines || [];
    if (!list.length) { box.textContent = t("dyn_no_routines"); return; }
    box.innerHTML = "";
    for (const r of list) {
      const kind = (r.trigger && r.trigger.kind) || "webhook";
      const d = document.createElement("div"); d.style.padding = "7px 0"; d.style.borderBottom = "1px solid var(--border)";
      d.innerHTML = `<strong>${escapeHtml(r.id)}</strong> <span class="meta-pill">${escapeHtml(kind)}</span> <span class="mono">/api/webhooks/${escapeHtml(r.id)}</span>`;
      box.appendChild(d);
    }
  } catch (e) { box.textContent = t("dyn_routines_load_failed"); }
}

$("rt-save").addEventListener("click", async () => {
  const id = $("rt-id").value.trim(); const prompt = $("rt-prompt").value.trim();
  if (!id || !prompt) return;
  const kind = $("rt-kind").value.trim() || "webhook"; const secretEnv = $("rt-secret").value.trim();
  const trigger = kind === "digest"
    ? { kind: "digest", topic: id, sources: [], every_secs: 86400 }
    : { kind: "webhook", secret_env: secretEnv || null, event: "*" };
  await fetch("/api/routines", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id, name: id, trigger, prompt, enabled: true }),
  });
  await loadRoutines();
});

export { loadRoutines };
