// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Plugins ---
async function loadPlugins() {
  const box = $("plugins-list");
  try {
    const res = await fetch("/api/plugins"); if (!res.ok) return;
    const data = await res.json();
    const installed = data.plugins || [];
    const catalog = data.catalog || [];
    const byName = new Map(installed.map((p) => [p.name, p]));
    const rows = [...installed];
    for (const c of catalog) { if (!byName.has(c.name)) rows.push({ ...c, catalog_only: true }); }
    if (!rows.length) { box.textContent = t("dyn_no_plugins"); return; }
    box.innerHTML = "";
    for (const p of rows) {
      const d = document.createElement("div");
      d.style.cssText = "padding:8px 0;border-bottom:1px solid var(--border);display:flex;gap:8px;align-items:center;justify-content:space-between;";
      const info = document.createElement("div");
      const badge = p.catalog_only ? t("dyn_catalog_word") : (p.enabled ? t("dyn_enabled_word") : t("dyn_disabled_word"));
      info.innerHTML = `<strong>${escapeHtml(p.name)}</strong> <span class="meta-pill">${badge}</span> <span class="meta-pill">v${escapeHtml(p.version)}</span> ${escapeHtml(p.description || "")}`;
      const btn = document.createElement("button"); btn.type = "button"; btn.className = "btn secondary";
      if (p.catalog_only) {
        btn.textContent = t("dyn_install");
        btn.onclick = async () => { await fetch("/api/plugins", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ action: "install", name: p.name }) }); await loadPlugins(); };
      } else {
        btn.textContent = p.enabled ? t("dyn_disable_btn") : t("dyn_enable_btn");
        btn.onclick = async () => { await fetch("/api/plugins", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ action: "toggle", name: p.name, enabled: !p.enabled }) }); await loadPlugins(); };
      }
      d.append(info, btn);
      box.appendChild(d);
    }
  } catch (e) { box.textContent = t("dyn_plugins_load_failed"); }
}
$("plug-create")?.addEventListener("click", async () => {
  const name = $("plug-name").value.trim(); if (!name) return;
  const description = $("plug-desc").value.trim() || t("dyn_custom_plugin");
  const res = await fetch("/api/plugins", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ action: "create", name, description }) });
  if (res.ok) { $("plug-name").value = ""; $("plug-desc").value = ""; await loadPlugins(); }
});

export { loadPlugins };
