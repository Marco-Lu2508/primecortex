// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { startPluginOAuth } from "./plugins-a.js";
import { openSplitPane } from "./split-pane.js";
import { t } from "./i18n.js";
import { $, nativePluginFilterCat, nativePluginsCache, oauthFamiliesCache, setNativePluginFilterCat, setNativePluginsCache, setOauthFamiliesCache } from "./state.js";

const PLUGIN_BRAND_STYLE = {
  "google-gmail": ["#EA4335", "M"],
  "google-drive": ["#0F9D58", "▲"],
  "google-calendar": ["#4285F4", "31"],
  "google-docs": ["#4285F4", "D"],
  "google-sheets": ["#0F9D58", "⊞"],
  "google-youtube": ["#FF0000", "▶"],
  "github": ["#24292F", "GH"],
  "notion": ["#191919", "N"],
  "linear": ["#5E6AD2", "LN"],
  "slack": ["#4A154B", "#"],
  "discord": ["#5865F2", "DC"],
  "telegram": ["#229ED9", "TG"],
  "microsoft-outlook": ["#0078D4", "OL"],
  "microsoft-teams": ["#6264A7", "MT"],
  "microsoft-onedrive": ["#0078D4", "OD"],
  "microsoft-sharepoint": ["#038387", "SP"],
  "microsoft-azure": ["#0078D4", "AZ"],
  "atlassian-jira": ["#0052CC", "JR"],
  "atlassian-confluence": ["#172B4D", "CF"],
  "atlassian-bitbucket": ["#0052CC", "BB"],
  "figma": ["#A259FF", "FG"],
  "stripe": ["#635BFF", "S"],
  "shopify": ["#95BF47", "SH"],
  "dropbox": ["#0061FF", "DB"],
  "hubspot": ["#FF7A59", "HS"],
  "salesforce": ["#00A1E0", "SF"],
  "sentry": ["#362D59", "SE"],
  "vercel": ["#111111", "▲"],
  "gitlab": ["#FC6D26", "GL"],
  "asana": ["#F06A6A", "AS"],
  "intercom": ["#1F8DED", "IC"],
  "zoom": ["#2D8CFF", "ZM"],
  "cloudflare": ["#F38020", "CF"],
  "aws": ["#FF9900", "AWS"],
  "spotify": ["#1DB954", "♪"],
  "canva": ["#00C4CC", "C"],
};

function pluginBrandFor(p) {
  if (PLUGIN_BRAND_STYLE[p.id]) return PLUGIN_BRAND_STYLE[p.id];
  const palette = ["#3b82f6", "#8b5cf6", "#10b981", "#f59e0b", "#ec4899", "#06b6d4", "#6366f1", "#ef4444"];
  let h = 0;
  for (const ch of (p.id || p.name || "pc")) h = ((h << 5) - h + ch.charCodeAt(0)) | 0;
  const color = palette[Math.abs(h) % palette.length];
  const words = (p.name || p.id || "P").trim().split(/\s+/);
  const mono = words.length >= 2 ? (words[0][0] + words[1][0]).toUpperCase() : (words[0].slice(0, 2)).toUpperCase();
  return [color, mono];
}

let activeModalPluginId = null;

function closePluginConnectModal() {
  activeModalPluginId = null;
  $("plugin-connect-modal")?.classList.remove("open");
}

function openPluginConnectModal(pluginId) {
  const p = nativePluginsCache.find((x) => x.id === pluginId);
  if (!p) return;
  activeModalPluginId = pluginId;
  const fam = p.oauth_family ? oauthFamiliesCache.find((f) => f.family === p.oauth_family) : null;
  const [bg, mono] = pluginBrandFor(p);
  const modal = $("plugin-connect-modal");
  if (!modal) return;
  const iconEl = $("pcm-icon");
  if (iconEl) { iconEl.style.background = bg; iconEl.textContent = mono; }
  if ($("pcm-title")) $("pcm-title").textContent = p.name;
  if ($("pcm-desc")) $("pcm-desc").textContent = p.description || "";
  if ($("pcm-feedback")) { $("pcm-feedback").textContent = ""; $("pcm-feedback").style.color = "var(--muted)"; }
  const manualBox = $("pcm-manual-box");
  if (manualBox) { manualBox.style.display = "none"; manualBox.innerHTML = ""; }

  const statusRow = $("pcm-status-row");
  if (statusRow) {
    if (p.connected) {
      statusRow.innerHTML = `<span style="color:#3fb950;font-weight:600;">● Verbunden</span> <span style="color:var(--muted);">· ${escapeHtml(p.status_label || "")}</span>`;
    } else if (fam?.dcr_zero_config) {
      statusRow.innerHTML = `<span class="plugin-zcfg-pill">${t("dyn_one_click_oauth")}</span>`;
    } else if (fam) {
      statusRow.innerHTML = `<span style="color:var(--muted);">OAuth 2.0 Login im Browser</span>`;
    } else {
      statusRow.innerHTML = `<span style="color:var(--muted);">${escapeHtml(p.category || "Plugin")}</span>`;
    }
  }

  const body = $("pcm-body");
  if (body) {
    const toolCount = (p.tools || []).length;
    const toolsPreview = (p.tools || []).slice(0, 6).join(", ") + (toolCount > 6 ? ` +${toolCount - 6}` : "");
    if (p.connected) {
      body.innerHTML = `
        <div class="plugin-info-list">
          <div class="plugin-info-row"><span>${t("dyn_category_word")}</span><span>${escapeHtml(p.category || "—")}</span></div>
          <div class="plugin-info-row"><span>${t("dyn_signin_method")}</span><span>${fam ? t("dyn_oauth_auto_refresh") : t("dyn_connected_word")}</span></div>
          <div class="plugin-info-row"><span>${t("dyn_tools_word", toolCount)}</span><span style="max-width:250px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">${escapeHtml(toolsPreview || "—")}</span></div>
        </div>`;
    } else {
      body.innerHTML = `
        <div style="font-size:12.5px;color:var(--muted);line-height:1.55;text-align:center;">
          ${t("dyn_plugin_connects", escapeHtml(p.name), toolCount)}
          ${fam?.dcr_zero_config ? "<br><span style='color:var(--accent);'>" + t("dyn_plugin_dcr") + "</span>" : ""}
        </div>`;
    }
  }

  const buildManualForm = () => {
    if (!manualBox) return;
    const fields = p.fields || [];
    if (fields.length === 0) {
      manualBox.innerHTML = `<div class="hint">${t("dyn_plugin_no_manual")}</div>`;
    } else {
      manualBox.innerHTML = fields.map((f) => {
        const hasVal = (p.configured_keys || []).includes(f.key);
        const val = f.secret ? "" : (p.public_settings?.[f.key] || "");
        const ph = f.secret && hasVal ? t("dyn_saved_mask") : (f.placeholder || "");
        return `
          <label style="display:flex;flex-direction:column;gap:4px;font-size:12px;color:var(--muted);margin-bottom:8px;">
            <span>${escapeHtml(f.label)}</span>
            <input class="input mono" data-pcm-field="${escapeHtml(f.key)}" type="${f.secret ? "password" : "text"}" value="${escapeHtml(val)}" placeholder="${escapeHtml(ph)}">
          </label>`;
      }).join("") + `<button id="pcm-manual-save" class="plugin-pill-btn primary" style="height:38px;font-size:13px;margin-top:4px;" type="button">${t("dyn_save_connect")}</button>`;
      $("pcm-manual-save")?.addEventListener("click", async () => {
        const settings = {};
        manualBox.querySelectorAll("[data-pcm-field]").forEach((inp) => {
          if (inp.value.trim()) settings[inp.dataset.pcmField] = inp.value.trim();
        });
        const r = await fetch("/api/plugins/native/" + encodeURIComponent(p.id), {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ enabled: true, settings }),
        });
        if (r.ok) {
          await loadNativePlugins();
          openPluginConnectModal(p.id);
        } else if ($("pcm-feedback")) {
          $("pcm-feedback").textContent = t("dyn_save_failed");
          $("pcm-feedback").style.color = "#f87171";
        }
      });
    }
    manualBox.style.display = "block";
  };

  const actions = $("pcm-actions");
  if (actions) {
    actions.innerHTML = "";
    const addBtn = (label, cls, onClick) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "plugin-pill-btn " + cls;
      b.textContent = label;
      b.addEventListener("click", onClick);
      actions.appendChild(b);
    };

    if (!p.connected) {
      if (p.oauth_family) {
        addBtn(t("dyn_connect_n", p.name), "primary", async () => {
          if ($("pcm-feedback")) {
            $("pcm-feedback").textContent = fam?.dcr_zero_config
              ? t("dyn_registering_oauth")
              : t("dyn_opening_login");
            $("pcm-feedback").style.color = "var(--accent)";
          }
          closePluginConnectModal();
          await startPluginOAuth(p.id, true);
        });
        if ((p.fields || []).length > 0) {
          addBtn(t("dyn_connect_token"), "secondary", buildManualForm);
        }
      } else if ((p.fields || []).length > 0) {
        addBtn(t("dyn_connect_n", p.name), "primary", buildManualForm);
      } else {
        addBtn(p.enabled ? t("dyn_already_active") : t("dyn_activate_n", p.name), "primary", async () => {
          await fetch("/api/plugins/native/" + encodeURIComponent(p.id), {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ enabled: true }),
          });
          await loadNativePlugins();
          closePluginConnectModal();
        });
      }
      addBtn(t("abbrechen"), "secondary", closePluginConnectModal);
    } else {
      addBtn(t("dyn_test_connection"), "primary", async () => {
        if ($("pcm-feedback")) { $("pcm-feedback").textContent = t("dyn_testing_connection"); $("pcm-feedback").style.color = "var(--muted)"; }
        const r = await fetch("/api/plugins/native/" + encodeURIComponent(p.id) + "/test", { method: "POST" });
        const d = await r.json().catch(() => ({}));
        if ($("pcm-feedback")) {
          if (r.ok && d.ok) {
            $("pcm-feedback").textContent = "✓ " + t("dyn_connection_active", d.status || 200);
            $("pcm-feedback").style.color = "#3fb950";
          } else {
            $("pcm-feedback").textContent = d.error || `HTTP ${d.status || r.status}`;
            $("pcm-feedback").style.color = "#f87171";
          }
        }
      });
      if (p.oauth_family) {
        addBtn(t("dyn_relogin_oauth"), "secondary", async () => {
          closePluginConnectModal();
          await startPluginOAuth(p.id, true);
        });
      } else if ((p.fields || []).length > 0) {
        addBtn(t("dyn_edit_credentials"), "secondary", buildManualForm);
      }
      addBtn(t("dyn_disconnect_word"), "danger", async () => {
        await fetch("/api/plugins/native/" + encodeURIComponent(p.id), {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ disconnect: true }),
        });
        await loadNativePlugins();
        closePluginConnectModal();
      });
    }
  }
  modal.classList.add("open");
}

$("pcm-close")?.addEventListener("click", closePluginConnectModal);
$("plugin-connect-modal")?.addEventListener("click", (ev) => {
  if (ev.target === $("plugin-connect-modal")) closePluginConnectModal();
});

function renderOAuthQuickGrid() {
  // Integrated directly into the clean 2-column Plugins directory + modal.
}

async function loadNativePlugins() {
  try {
    const res = await fetch("/api/plugins/native");
    if (!res.ok) return;
    const d = await res.json();
    setNativePluginsCache(d.plugins || []);
    setOauthFamiliesCache(d.oauth_families || []);
    const connectedCount = nativePluginsCache.filter((p) => p.connected).length;
    if ($("sidebar-plugins-badge")) $("sidebar-plugins-badge").textContent = String(connectedCount || d.enabled_count || nativePluginsCache.length);
    if ($("native-plugins-count")) $("native-plugins-count").textContent = t("dyn_connected_apps", connectedCount, nativePluginsCache.length);

    const catsBox = $("native-plugin-cats");
    if (catsBox && nativePluginsCache.length) {
      const counts = new Map();
      for (const p of nativePluginsCache) {
        counts.set(p.category, (counts.get(p.category) || 0) + 1);
      }
      const cats = ["__all__", ...(connectedCount > 0 ? ["__connected__"] : []), ...Array.from(counts.keys()).sort()];
      if (!cats.includes(nativePluginFilterCat)) setNativePluginFilterCat("__all__");
      catsBox.innerHTML = cats.map((c) => {
        const label = c === "__all__" ? t("all") : (c === "__connected__" ? t("dyn_connected_word") : c);
        const n = c === "__all__" ? nativePluginsCache.length : (c === "__connected__" ? connectedCount : counts.get(c));
        return `<button class="mcp-filter-tab ${nativePluginFilterCat === c ? "active" : ""}" data-pcat="${escapeHtml(c)}" type="button">${escapeHtml(label)} <span style="opacity:0.6;font-size:10.5px;">${n}</span></button>`;
      }).join("");
      catsBox.querySelectorAll("[data-pcat]").forEach((b) => {
        b.onclick = () => {
          setNativePluginFilterCat(b.dataset.pcat);
          catsBox.querySelectorAll("[data-pcat]").forEach((x) => x.classList.toggle("active", x === b));
          renderNativePluginsGrid();
        };
      });
    }
    renderNativePluginsGrid();
  } catch (e) {}
}

function renderPluginRowHtml(p) {
  const [bg, mono] = pluginBrandFor(p);
  const fam = p.oauth_family ? oauthFamiliesCache.find((f) => f.family === p.oauth_family) : null;
  const badge = p.connected
    ? `<span class="plugin-dot-live" title="${t("dyn_connected_word")}"></span>`
    : (fam?.dcr_zero_config ? `<span class="plugin-zcfg-pill">${t("dyn_one_click")}</span>` : "");
  return `
    <div class="plugin-row" data-popen="${escapeHtml(p.id)}" role="button" tabindex="0">
      <div class="plugin-icon-badge" style="background:${bg};">${escapeHtml(mono)}</div>
      <div class="plugin-row-body">
        <div class="plugin-row-name">${escapeHtml(p.name)} ${badge}</div>
        <div class="plugin-row-desc">${escapeHtml(p.description || "")}</div>
      </div>
      <button class="plugin-row-action" data-popen="${escapeHtml(p.id)}" type="button" title="${p.connected ? t("dyn_manage_word") : t("dyn_connect_word2")}">${p.connected ? "⋯" : "+"}</button>
    </div>`;
}

function renderNativePluginsGrid() {
  const grid = $("native-plugins-grid");
  if (!grid) return;
  const q = ($("native-plugin-search")?.value || "").trim().toLowerCase();
  const filtered = nativePluginsCache.filter((p) => {
    const catOk = nativePluginFilterCat === "__all__"
      || (nativePluginFilterCat === "__connected__" ? !!p.connected : p.category === nativePluginFilterCat);
    const qOk = !q
      || (p.name || "").toLowerCase().includes(q)
      || (p.id || "").toLowerCase().includes(q)
      || (p.description || "").toLowerCase().includes(q)
      || (p.category || "").toLowerCase().includes(q);
    return catOk && qOk;
  });

  if (filtered.length === 0) {
    grid.innerHTML = `<div class="hint" style="padding:24px;text-align:center;">${t("dyn_no_plugins_for", escapeHtml(q))}</div>`;
    return;
  }

  let html = "";
  if (!q && nativePluginFilterCat === "__all__") {
    const popularIds = ["google-gmail", "google-drive", "github", "notion", "linear", "slack", "atlassian-jira", "stripe", "microsoft-outlook", "microsoft-teams", "figma", "dropbox"];
    const popular = popularIds.map((id) => filtered.find((p) => p.id === id)).filter(Boolean);
    if (popular.length > 0) {
      html += `
        <div class="plugin-store-section">
          <div class="plugin-store-section-head"><h2 class="plugin-store-section-title">${t("dyn_popular_word")} <span style="color:var(--muted);">›</span></h2></div>
          <div class="plugin-store-grid">${popular.map(renderPluginRowHtml).join("")}</div>
        </div>`;
    }
    const groups = new Map();
    for (const p of filtered) {
      if (!groups.has(p.category)) groups.set(p.category, []);
      groups.get(p.category).push(p);
    }
    for (const [cat, list] of groups.entries()) {
      html += `
        <div class="plugin-store-section">
          <div class="plugin-store-section-head"><h2 class="plugin-store-section-title">${escapeHtml(cat)} <span style="color:var(--muted);font-size:12px;font-weight:500;">${list.length}</span></h2></div>
          <div class="plugin-store-grid">${list.map(renderPluginRowHtml).join("")}</div>
        </div>`;
    }
  } else {
    html = `<div class="plugin-store-grid">${filtered.map(renderPluginRowHtml).join("")}</div>`;
  }

  grid.innerHTML = html;
  grid.querySelectorAll(".plugin-row").forEach((row) => {
    row.onclick = () => openPluginConnectModal(row.dataset.popen);
    row.onkeydown = (ev) => {
      if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); openPluginConnectModal(row.dataset.popen); }
    };
  });
}

$("native-plugins-refresh")?.addEventListener("click", loadNativePlugins);

// Hook into Plugins view activation + open split-pane by default on wide desktop!
document.querySelectorAll('[data-view="plugins"]').forEach((el) => {
  el.addEventListener("click", () => loadNativePlugins());
});
if (window.innerWidth >= 1100) {
  openSplitPane("newtab");
}

export { PLUGIN_BRAND_STYLE, activeModalPluginId, closePluginConnectModal, loadNativePlugins, openPluginConnectModal, pluginBrandFor, renderNativePluginsGrid, renderOAuthQuickGrid, renderPluginRowHtml };
