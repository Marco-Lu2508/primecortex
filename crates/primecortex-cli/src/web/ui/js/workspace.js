// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { addMsg, escapeHtml } from "./markdown.js";
import { addAllowedModelsFromInput } from "./modelpicker.js";
import { loadProviders } from "./providers-a.js";
import { openSession } from "./sessions.js";
import { t } from "./i18n.js";
import { $, currentId, editingAllowedModels, selectedWorkspaceFile, setSelectedWorkspaceFile, setWorkspaceFiles, workspaceFiles } from "./state.js";

$("prov-save")?.addEventListener("click", async () => {
  addAllowedModelsFromInput();
  const id = $("prov-id").value.trim(); if (!id) return;
  const api_key = $("prov-key").value;
  const base_url = $("prov-url").value.trim();
  const default_model = $("prov-model").value.trim();
  const region = ($("prov-region")?.value || "").trim();
  const only_discovered = Boolean($("prov-only-discovered")?.checked);
  const res = await fetch("/api/providers/connect", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      id,
      api_key,
      base_url,
      default_model,
      region: region || undefined,
      allowed_models: editingAllowedModels,
      only_discovered,
      activate: true,
    }),
  });
  const d = await res.json().catch(() => ({}));
  $("prov-status").textContent = res.ok ? t("dyn_saved_provider", d.provider, d.model) : (d.error || t("dyn_failed_word"));
  if (res.ok) { $("prov-key").value = ""; $("prov-modal")?.classList.remove("open"); await loadProviders(); }
});
$("prov-fetch-models")?.addEventListener("click", async () => {
  const id = $("prov-id").value.trim(); if (!id) return;
  $("prov-status").textContent = t("dyn_fetching_models");
  const res = await fetch("/api/providers/" + encodeURIComponent(id) + "/models");
  const d = await res.json().catch(() => ({}));
  if (res.ok && (d.models || []).length) {
    $("prov-model").value = d.models[0];
    $("prov-status").textContent = t("dyn_found_models", d.models.length);
  } else {
    $("prov-status").textContent = d.error || t("dyn_no_models");
  }
});
$("cust-save")?.addEventListener("click", async () => {
  const id = $("cust-id").value.trim(); const base_url = $("cust-url").value.trim();
  if (!id || !base_url) return;
  const res = await fetch("/api/providers/custom", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      id, name: id, wire: $("cust-wire").value, base_url,
      api_key: $("cust-key").value, default_model: $("cust-model").value.trim() || "default",
    }),
  });
  if (!res.ok) { alert((await res.json().catch(() => ({}))).error || t("dyn_failed_word")); return; }
  $("cust-key").value = ""; $("custom-prov-modal")?.classList.remove("open"); await loadProviders();
});

async function loadWorkspaceFiles() {
  const listEl = $("files-list"); if (!listEl) return;
  const res = await fetch("/api/workspace/files"); if (!res.ok) return;
  const d = await res.json();
  setWorkspaceFiles(d.files || []);
  if ($("git-status-box")) $("git-status-box").textContent = d.git_status ? t("dyn_git_status", d.git_status) : t("dyn_git_clean");
  renderWorkspaceFiles();
}
function renderWorkspaceFiles() {
  const listEl = $("files-list"); if (!listEl) return;
  const q = ($("files-filter")?.value || "").trim().toLowerCase();
  listEl.innerHTML = "";
  for (const f of workspaceFiles) {
    if (q && !f.toLowerCase().includes(q)) continue;
    const row = document.createElement("div");
    row.className = "file-item" + (f === selectedWorkspaceFile ? " active" : "");
    row.textContent = f;
    row.onclick = async () => {
      setSelectedWorkspaceFile(f); renderWorkspaceFiles();
      const r = await fetch("/api/workspace/file?path=" + encodeURIComponent(f));
      if (r.ok) { const fd = await r.json(); $("file-preview-box").textContent = fd.content || ""; }
    };
    listEl.appendChild(row);
  }
}
$("files-filter")?.addEventListener("input", renderWorkspaceFiles);
$("files-refresh")?.addEventListener("click", loadWorkspaceFiles);
function renderColoredDiff(diffText) {
  if (!diffText || !diffText.trim()) return `<span class="hint">${t("dyn_diff_clean")}</span>`;
  return diffText.split("\n").map((line) => {
    const esc = escapeHtml(line);
    if (line.startsWith("+++") || line.startsWith("---") || line.startsWith("diff --git")) {
      return `<div style="color:var(--muted);font-weight:600;">${esc}</div>`;
    }
    if (line.startsWith("@@")) {
      return `<div style="color:var(--accent);font-weight:600;">${esc}</div>`;
    }
    if (line.startsWith("+")) {
      return `<div style="color:#4ade80;background:rgba(34,197,94,0.12);">${esc}</div>`;
    }
    if (line.startsWith("-")) {
      return `<div style="color:#f87171;background:rgba(248,113,113,0.12);">${esc}</div>`;
    }
    return `<div>${esc}</div>`;
  }).join("");
}

$("files-diff-btn")?.addEventListener("click", async () => {
  const r = await fetch("/api/workspace/diff");
  if (r.ok) {
    const d = await r.json();
    $("file-preview-box").innerHTML = renderColoredDiff(d.diff || "");
  }
});
$("compact-btn")?.addEventListener("click", async () => {
  if (!currentId) return;
  const r = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/compact", { method: "POST" });
  if (r.ok) {
    const d = await r.json();
    await openSession(currentId);
    addMsg("system", t("dyn_compacted", d.before_messages, d.after_messages, d.saved_tokens));
  }
});
export { loadWorkspaceFiles, renderColoredDiff, renderWorkspaceFiles };
