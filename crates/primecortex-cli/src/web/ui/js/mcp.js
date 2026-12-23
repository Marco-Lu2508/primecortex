// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { autoSizePrompt } from "./inspector.js";
import { escapeHtml } from "./markdown.js";
import { loadSessions, openSession } from "./sessions.js";
import { t } from "./i18n.js";
import { $, currentId, mcpLastPresets, mcpLastServers, mcpPresetFilter, promptEl, selectedWorkspaceFile, setMcpLastPresets, setMcpLastServers, setMcpPresetFilter } from "./state.js";

const MCP_ICONS = {
  github: '<svg viewBox="0 0 24 24"><path d="M9 19c-5 1.5-5-2.5-7-3m14 6v-3.87a3.37 3.37 0 0 0-.94-2.61c3.14-.35 6.44-1.54 6.44-7A5.44 5.44 0 0 0 20 4.77 5.07 5.07 0 0 0 19.91 1S18.73.65 16 2.48a13.38 13.38 0 0 0-7 0C6.27.65 5.09 1 5.09 1A5.07 5.07 0 0 0 5 4.77a5.44 5.44 0 0 0-1.5 3.78c0 5.42 3.3 6.61 6.44 7A3.37 3.37 0 0 0 9 18.13V22"/></svg>',
  context7: '<svg viewBox="0 0 24 24"><path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z"/></svg>',
  deepwiki: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>',
  playwright: '<svg viewBox="0 0 24 24"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>',
  filesystem: '<svg viewBox="0 0 24 24"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>',
  postgres: '<svg viewBox="0 0 24 24"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>',
  sqlite: '<svg viewBox="0 0 24 24"><rect x="3" y="3" width="18" height="18" rx="2"/><line x1="3" y1="9" x2="21" y2="9"/><line x1="3" y1="15" x2="21" y2="15"/><line x1="9" y1="9" x2="9" y2="21"/></svg>',
  brave: '<svg viewBox="0 0 24 24"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>',
  memory: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M12 2v4"/><path d="M12 18v4"/><path d="m4.93 4.93 2.83 2.83"/><path d="m16.24 16.24 2.83 2.83"/><path d="M2 12h4"/><path d="M18 12h4"/></svg>',
  fetch: '<svg viewBox="0 0 24 24"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>',
  sentry: '<svg viewBox="0 0 24 24"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>',
  linear: '<svg viewBox="0 0 24 24"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>',
};
const MCP_DEFAULT_ICON = '<svg viewBox="0 0 24 24"><path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/><path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/></svg>';
for (const ft of document.querySelectorAll(".mcp-filter-tab")) {
  ft.addEventListener("click", () => {
    setMcpPresetFilter(ft.dataset.mcpFilter || "all");
    document.querySelectorAll(".mcp-filter-tab").forEach((b) => b.classList.toggle("active", b === ft));
    renderMcpPresetsList();
  });
}
$("mcp-preset-search")?.addEventListener("input", renderMcpPresetsList);
function renderMcpPresetsList() {
  const grid = $("mcp-presets-grid");
  if (!grid) return;
  const q = ($("mcp-preset-search")?.value || "").trim().toLowerCase();
  grid.innerHTML = "";
  const installed = new Set(mcpLastServers.map((s) => s.name));
  for (const p of mcpLastPresets) {
    if (mcpPresetFilter !== "all" && p.transport !== mcpPresetFilter) continue;
    if (q && !p.name.toLowerCase().includes(q) && !p.description.toLowerCase().includes(q) && !p.id.toLowerCase().includes(q)) continue;
    const row = document.createElement("div");
    const isInst = installed.has(p.id);
    row.className = "mcp-row";
    const iconSvg = MCP_ICONS[p.id] || MCP_DEFAULT_ICON;
    const trLabel = p.transport === "http" ? "remote" : "local";
    row.innerHTML =
      `<div class="mcp-row-left">` +
        `<span class="mcp-icon-badge ${isInst ? "on" : ""}">${iconSvg}</span>` +
        `<div class="mcp-row-text">` +
          `<span class="mcp-row-title">${escapeHtml(p.name)}</span>` +
          `<span class="mcp-row-desc">${escapeHtml(p.description)}</span>` +
        `</div>` +
      `</div>` +
      `<div class="mcp-row-right">` +
        `<span class="meta-pill">${escapeHtml(trLabel)}</span>` +
      `</div>`;
    const btn = document.createElement("button");
    btn.className = isInst ? "btn ghost" : "btn secondary";
    btn.style.height = "28px";
    btn.style.minWidth = "76px";
    btn.type = "button";
    btn.textContent = isInst ? t("dyn_update") : t("dyn_install");
    btn.onclick = async () => {
      let token = null;
      if (p.requires_token) {
        token = prompt(t("dyn_token_for", p.name, p.token_hint || t("dyn_api_token")));
        if (token === null) return;
      }
      const r = await fetch("/api/mcp/install", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ preset: p.id, token: token || undefined }),
      });
      if (!r.ok) alert((await r.json().catch(() => ({}))).error || t("dyn_mcp_add_failed"));
      loadMcpIntegrations();
    };
    row.querySelector(".mcp-row-right").appendChild(btn);
    grid.appendChild(row);
  }
}

async function loadMcpIntegrations() {
  const r = await fetch("/api/mcp"); if (!r.ok) return;
  const d = await r.json();
  const gh = d.github || {};
  const servers = d.servers || [];
  const presets = d.presets || [];
  setMcpLastServers(servers);
  setMcpLastPresets(presets);
  if ($("mcp-count")) $("mcp-count").textContent = String(servers.length);
  const provName = $("provider-pill-text")?.textContent || "offline";
  const provOk = !provName.startsWith("fake");
  if ($("setup-checklist")) {
    $("setup-checklist").innerHTML =
      `<div class="setup-steps">` +
      `<span class="setup-step"><span class="step-dot ${provOk ? "done" : ""}"></span>${t("dyn_provider_word")}: <strong>${escapeHtml(provName)}</strong></span>` +
      `<span class="setup-step"><span class="step-dot ${gh.connected ? "done" : ""}"></span>GitHub: <strong>${gh.connected ? escapeHtml(gh.source) : t("dyn_not_connected")}</strong></span>` +
      `<span class="setup-step"><span class="step-dot ${servers.length ? "done" : ""}"></span>MCP: <strong>${t("dyn_mcp_active_n", servers.length)}</strong></span>` +
      `</div><span class="meta-pill mono">primecortex setup</span>`;
  }
  if ($("gh-badge")) {
    $("gh-badge").innerHTML = gh.connected
      ? `<span class="status-pill-dot on"></span>${t("dyn_connected_src", escapeHtml(gh.source))}`
      : `<span class="status-pill-dot"></span>${t("not_connected")}`;
    $("gh-badge").className = "meta-pill" + (gh.connected ? " ok" : "");
  }
  if ($("gh-disconnect-btn")) {
    $("gh-disconnect-btn").style.display = gh.connected ? "inline-flex" : "none";
  }
  if ($("gh-status-line")) {
    $("gh-status-line").innerHTML = gh.connected
      ? t("dyn_gh_token_line", `<code>${escapeHtml(gh.token_preview || t("dyn_saved_word"))}</code>`, `<code>${gh.mcp_enabled ? t("dyn_enabled_word") : t("dyn_disabled_word")}</code>`)
      : t("dyn_gh_detect", "<code>gh CLI</code>", gh.gh_cli_available ? t("dyn_installed") : t("dyn_not_installed"), "<code>GITHUB_TOKEN</code>");
  }
  const activeBox = $("mcp-active-list");
  if (activeBox) {
    if (!servers.length) {
      activeBox.innerHTML = t("dyn_no_mcp_servers");
    } else {
      activeBox.innerHTML = "";
      for (const s of servers) {
        const row = document.createElement("div");
        row.style.cssText = "display:flex;align-items:center;justify-content:space-between;gap:10px;padding:8px 0;border-bottom:1px solid var(--border);";
        const info = document.createElement("div");
        info.innerHTML = `<div style="display:flex;align-items:center;gap:8px;"><span class="mcp-icon-badge on">${MCP_ICONS[s.name] || MCP_DEFAULT_ICON}</span><strong>${escapeHtml(s.name)}</strong><span class="meta-pill">${escapeHtml(s.transport)}, ${escapeHtml(s.exposure)}</span></div><div class="hint mono" style="margin-top:3px;">${escapeHtml(s.target)}${s.args && s.args.length ? " " + escapeHtml(s.args.join(" ")) : ""}${s.auth_preview ? " · auth=" + escapeHtml(s.auth_preview) : ""}</div>`;
        const rm = document.createElement("button");
        rm.className = "btn ghost"; rm.type = "button"; rm.textContent = t("dyn_remove");
        rm.onclick = async () => {
          await fetch("/api/mcp/" + encodeURIComponent(s.name), { method: "DELETE" });
          loadMcpIntegrations();
        };
        row.append(info, rm);
        activeBox.appendChild(row);
      }
    }
  }
  renderMcpPresetsList();
}
$("gh-connect-btn")?.addEventListener("click", async () => {
  const token = $("gh-token-input")?.value || "";
  const r = await fetch("/api/github/connect", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ token }),
  });
  if (r.ok) {
    if ($("gh-token-input")) $("gh-token-input").value = "";
    loadMcpIntegrations();
  } else {
    const err = await r.json().catch(() => ({}));
    alert(err.error || t("dyn_github_connect_failed"));
  }
});
$("gh-disconnect-btn")?.addEventListener("click", async () => {
  await fetch("/api/github", { method: "DELETE" });
  loadMcpIntegrations();
});
$("mcp-add-btn")?.addEventListener("click", async () => {
  const name = ($("mcp-add-name")?.value || "").trim();
  const target = ($("mcp-add-target")?.value || "").trim();
  const auth_header = ($("mcp-add-auth")?.value || "").trim() || undefined;
  const deferred = Boolean($("mcp-add-deferred")?.checked);
  if (!name || !target) return;
  const r = await fetch("/api/mcp/add", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ name, target, auth_header, deferred }),
  });
  if (r.ok) {
    $("mcp-add-name").value = "";
    $("mcp-add-target").value = "";
    $("mcp-add-auth").value = "";
    $("custom-mcp-modal")?.classList.remove("open");
    loadMcpIntegrations();
  } else {
    const err = await r.json().catch(() => ({}));
    alert(err.error || t("dyn_mcp_add_failed"));
  }
});
$("fork-btn")?.addEventListener("click", async () => {
  if (!currentId) return;
  const r = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/fork", { method: "POST" });
  if (r.ok) {
    const d = await r.json();
    if (d.session && d.session.id) { await loadSessions(); await openSession(d.session.id); }
  }
});
$("file-insert-ref")?.addEventListener("click", () => {
  if (!selectedWorkspaceFile) return;
  promptEl.value = (promptEl.value ? promptEl.value + " " : "") + "@file:" + selectedWorkspaceFile + " ";
  autoSizePrompt();
  activateView("chat");
  promptEl.focus();
});

export { MCP_DEFAULT_ICON, MCP_ICONS, loadMcpIntegrations, renderMcpPresetsList };
