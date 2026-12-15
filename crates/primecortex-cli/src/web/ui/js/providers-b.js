// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { safeUrl } from "./sanitize.js";
import { modelSourceLabel, renderAllowedChips, switchModelQuick } from "./modelpicker.js";
import { PROV_CODES, filterModelsForTier, loadProviders } from "./providers-a.js";
import { t } from "./i18n.js";
import { $, modelTierMode, picker, provOnlyConfigured, providersCache, safeLocalSet, setEditingAllowedModels, setModelTierMode, setProvOnlyConfigured } from "./state.js";

function syncProviderFilterButtons() {
  const cfgBtn = $("prov-only-configured-btn");
  if (cfgBtn) {
    cfgBtn.classList.toggle("accent", provOnlyConfigured);
    cfgBtn.classList.toggle("secondary", !provOnlyConfigured);
  }
  const tierBtn = $("model-tier-toggle-btn");
  if (tierBtn) {
    tierBtn.textContent = modelTierMode === "all" ? t("dyn_models_all") : t("dyn_models_newest");
  }
}
$("prov-only-configured-btn")?.addEventListener("click", () => {
  setProvOnlyConfigured(!provOnlyConfigured);
  safeLocalSet("pc_prov_only_configured", provOnlyConfigured ? "1" : "0");
  syncProviderFilterButtons();
  renderProvidersGrid();
});
$("model-tier-toggle-btn")?.addEventListener("click", () => {
  setModelTierMode(modelTierMode === "all" ? "latest" : "all");
  safeLocalSet("pc_model_tier", modelTierMode);
  syncProviderFilterButtons();
  void loadProviders();
});
function openProviderConfigModal(p) {
  if (!p) return;
  if ($("prov-modal-title")) $("prov-modal-title").textContent = t("dyn_configure_n", p.name);
  $("prov-id").value = p.id;
  $("prov-url").value = p.base_url || "";
  $("prov-model").value = p.default_model || "";
  if ($("prov-region")) $("prov-region").value = p.region || "";
  $("prov-status").textContent = p.note || "";

  // Populate "Meine Modelle" chip editor & only_discovered toggle
  setEditingAllowedModels(Array.isArray(p.allowed_models) ? [...p.allowed_models] : []);
  renderAllowedChips();
  if ($("prov-only-discovered")) {
    $("prov-only-discovered").checked = Boolean(p.only_discovered || (p.discovered_count || 0) > 0);
  }
  if ($("prov-models-source-badge")) {
    $("prov-models-source-badge").textContent = modelSourceLabel(p);
  }
  if ($("prov-allowed-add-input")) $("prov-allowed-add-input").value = "";

  // Populate curated model picker with pretty names + reasoning indicators
  const mp = $("prov-model-picker");
  if (mp) {
    const baseInfos = Array.isArray(p.chat_models_info) && p.chat_models_info.length
      ? p.chat_models_info
      : (p.models_info || []);
    const infos = (p.models_source === "custom" || p.models_source === "discovered")
      ? baseInfos
      : filterModelsForTier(baseInfos);
    if (infos.length > 0) {
      mp.style.display = "block";
      mp.innerHTML = infos.map((m) => {
        const ctx = m.context_limit ? `, ${Math.round(m.context_limit / 1000)}k` : "";
        const reas = (m.reasoning_levels && m.reasoning_levels.length) ? t("dyn_reasoning_suffix") : "";
        return `<option value="${escapeHtml(m.id)}" ${m.id === p.default_model ? "selected" : ""}>${escapeHtml(m.name || m.id)}${ctx}${reas}</option>`;
      }).join("");
    } else {
      mp.style.display = "none";
    }
  }

  // Populate cloud endpoint/region presets (AWS Bedrock, Google Vertex, Azure, Cloudflare)
  const presets = p.endpoint_presets || [];
  const pwrap = $("prov-preset-wrap");
  const psel = $("prov-endpoint-preset");
  const rwrap = $("prov-region-wrap");
  if (pwrap && psel) {
    if (presets.length > 0) {
      pwrap.style.display = "flex";
      if (rwrap) rwrap.style.display = "flex";
      psel.innerHTML = `<option value="">${t("dyn_select_preset")}</option>` +
        presets.map((pr, i) => `<option value="${i}">${escapeHtml(pr.label)}</option>`).join("");
      psel.onchange = () => {
        const pr = presets[Number(psel.value)];
        if (!pr) return;
        $("prov-url").value = pr.base_url || "";
        if ($("prov-region") && pr.region) $("prov-region").value = pr.region;
      };
    } else {
      pwrap.style.display = "none";
      if (rwrap) rwrap.style.display = "none";
    }
  }

  // Populate OAuth subscription login section
  const obox = $("prov-oauth-box");
  if (obox) {
    if (p.oauth && p.oauth.supported) {
      obox.style.display = "flex";
      if ($("prov-oauth-note")) $("prov-oauth-note").textContent = p.oauth.note || "";
      if ($("prov-oauth-badge")) {
        $("prov-oauth-badge").textContent = p.oauth.connected ? t("dyn_connected_word") : t("not_connected");
        $("prov-oauth-badge").classList.toggle("ok", Boolean(p.oauth.connected));
      }
      if ($("prov-oauth-disconnect")) $("prov-oauth-disconnect").style.display = p.oauth.connected ? "inline-flex" : "none";
      if ($("prov-oauth-step2")) $("prov-oauth-step2").style.display = "none";
    } else {
      obox.style.display = "none";
    }
  }
  $("prov-modal")?.classList.add("open");
}

function renderProvidersGrid() {
  syncProviderFilterButtons();
  const grid = $("providers-grid"); if (!grid) return;
  const q = ($("prov-filter")?.value || "").trim().toLowerCase();
  grid.innerHTML = "";
  for (const p of providersCache) {
    const isConnected = p.active || p.status === "saved" || p.status === "env" || p.status === "local" || p.status === "oauth";
    if (provOnlyConfigured && !isConnected) continue;
    if (q && !p.id.toLowerCase().includes(q) && !p.name.toLowerCase().includes(q)) continue;
    const row = document.createElement("div");
    const statusHtml = isConnected
      ? `<span style="display:inline-flex;align-items:center;gap:6px;justify-self:end;">
           ${!p.active ? `<button type="button" class="btn ghost prov-quick-use" style="height:24px;padding:0 8px;font-size:11px;">${t("dyn_activate_btn")}</button>` : ""}
           <span class="meta-pill ok"><span class="status-pill-dot on"></span>${escapeHtml(p.active ? t("dyn_active_word") : p.status)}</span>
         </span>`
      : `<span style="justify-self:end;"></span>`;
    const code = PROV_CODES[p.id] || (p.id || "??").slice(0, 2).toUpperCase();
    const firstInfo = (p.models_info || []).find((m) => m.id === p.default_model) || (p.models_info || [])[0];
    const shortModel = (firstInfo && firstInfo.name) ? firstInfo.name : (p.default_model || "").replace(/^accounts\/fireworks\/models\//, "");
    const srcHint = isConnected ? `, ${modelSourceLabel(p)}` : "";
    row.className = "prov-row" + (p.active ? " active" : "");
    row.innerHTML =
      `<span class="prov-name"><span class="prov-mono-badge ${isConnected ? "on" : ""}">${escapeHtml(code)}</span>${escapeHtml(p.name)}</span>` +
      `<span class="prov-model" style="${isConnected ? "" : "opacity:0.75;"}">${escapeHtml(shortModel + srcHint)}</span>` +
      statusHtml +
      `<span class="prov-chev">›</span>`;
    row.querySelector(".prov-quick-use")?.addEventListener("click", (ev) => {
      ev.stopPropagation();
      void switchModelQuick(p.id, p.default_model || (p.models && p.models[0]) || "");
    });
    row.onclick = () => openProviderConfigModal(p);
    grid.appendChild(row);
  }
}
$("prov-model-picker")?.addEventListener("change", () => {
  if ($("prov-model") && $("prov-model-picker").value) $("prov-model").value = $("prov-model-picker").value;
});
$("sync-models-dev-btn")?.addEventListener("click", async () => {
  const btn = $("sync-models-dev-btn");
  if (btn) { btn.disabled = true; btn.textContent = "Syncing..."; }
  try {
    const res = await fetch("/api/providers/sync", { method: "POST" });
    const d = await res.json().catch(() => ({}));
    if ($("models-dev-meta")) {
      $("models-dev-meta").style.display = "block";
      $("models-dev-meta").textContent = res.ok
        ? t("dyn_synced_n", d.providers, d.models)
        : t("dyn_sync_failed", d.error || "offline");
    }
    if (res.ok) await loadProviders();
  } finally {
    if (btn) { btn.disabled = false; btn.innerHTML = `<svg viewBox="0 0 24 24"><polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/></svg>${t("sync_models_dev")}`; }
  }
});
$("prov-oauth-start")?.addEventListener("click", async () => {
  const provider = $("prov-id").value.trim(); if (!provider) return;
  const res = await fetch("/api/providers/oauth/start", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ provider }),
  });
  const d = await res.json().catch(() => ({}));
  if (!res.ok) { $("prov-status").textContent = d.error || t("dyn_oauth_start_failed"); return; }
  if ($("prov-oauth-link")) { $("prov-oauth-link").href = safeUrl(d.authorize_url); $("prov-oauth-link").textContent = d.authorize_url; }
  if ($("prov-oauth-step2")) $("prov-oauth-step2").style.display = "flex";
  $("prov-status").textContent = t("dyn_oauth_paste_hint");
});
$("prov-oauth-complete")?.addEventListener("click", async () => {
  const provider = $("prov-id").value.trim();
  const code = ($("prov-oauth-code")?.value || "").trim();
  if (!provider || !code) return;
  const body = code.startsWith("sk-") || code.length > 80 ? { provider, access_token: code } : { provider, code };
  const res = await fetch("/api/providers/oauth/exchange", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  const d = await res.json().catch(() => ({}));
  $("prov-status").textContent = res.ok ? t("dyn_oauth_connected", d.provider) : (d.error || t("dyn_oauth_failed"));
  if (res.ok) { $("prov-oauth-code").value = ""; await loadProviders(); }
});
$("prov-oauth-disconnect")?.addEventListener("click", async () => {
  const provider = $("prov-id").value.trim(); if (!provider) return;
  await fetch("/api/providers/oauth/" + encodeURIComponent(provider), { method: "DELETE" });
  await loadProviders();
  $("prov-modal")?.classList.remove("open");
});
$("prov-filter")?.addEventListener("input", renderProvidersGrid);
$("model-select")?.addEventListener("change", async () => {
  const raw = $("model-select").value || "";
  const [provider, model] = raw.includes("||") ? raw.split("||", 2) : [undefined, raw];
  await fetch("/api/providers/use", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ provider, model }),
  });
  await loadProviders();
});

// ---- Pure-Rust Shared Vault & Git Sync ----
export { openProviderConfigModal, renderProvidersGrid, syncProviderFilterButtons };
