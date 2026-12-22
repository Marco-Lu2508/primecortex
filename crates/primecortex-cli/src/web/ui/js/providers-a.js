// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { syncEffortUi } from "./effort.js";
import { escapeHtml } from "./markdown.js";
import { renderProvidersGrid } from "./providers-b.js";
import { t } from "./i18n.js";
import { $, modelTierMode, picker, providersCache, safeLocalGet, setActiveModelId, setActiveProviderId, setActiveReasoningLevels, setActiveReasoningVisibility, setActiveReasoningWireMap, setCurrentReasoningLevel, setProvOnlyConfigured } from "./state.js";

async function loadProviders() {
  try {
    const res = await fetch("/api/providers");
    if (!res.ok) {
      if ($("provider-pill-text")) $("provider-pill-text").textContent = res.status === 401 ? t("dyn_signin_required") : `HTTP ${res.status}`;
      if ($("providers-grid")) {
        $("providers-grid").innerHTML = `<div class="card" style="padding:14px;display:flex;align-items:center;justify-content:space-between;gap:10px;">
          <span style="font-size:13px;color:var(--text-2);">${res.status === 401 ? t("dyn_signin_first") : t("dyn_providers_load_failed", res.status)}</span>
          <button class="btn secondary" type="button" data-prov-retry="1">${res.status === 401 ? t("dyn_signin") : t("dyn_retry")}</button>
        </div>`;
      $("providers-grid")?.querySelector("[data-prov-retry]")?.addEventListener("click", () => {
        if (res.status === 401) window.pcShowLoginModal?.();
        else void loadProviders();
      });
      }
      return;
    }
    const data = await res.json();
    providersCache.length = 0; providersCache.push(...(data.providers || []));
    setActiveProviderId(data.active_provider || "");
    setActiveModelId(data.active_model || "");
    // Auto-enable "Nur konfigurierte" when at least one provider is configured and user has not explicitly turned it off
    const anyConfigured = providersCache.some((p) => p.active || p.status === "saved" || p.status === "env" || p.status === "local" || p.status === "oauth");
    if (anyConfigured && safeLocalGet("pc_prov_only_configured") === null) {
      setProvOnlyConfigured(true);
    }
    // Theme state is owned by /api/settings (js/themes.js); the legacy
    // providers-config theme field no longer hydrates the UI.
    const mi = data.active_model_info || null;
    const rawProv = String(data.active_provider || "").toLowerCase();
    const rawModel = String(data.active_model || "").toLowerCase();
    const isUnconfigured = !rawProv || rawProv === "fake" || rawProv === "none" || rawModel === "fake-model";
    const prettyName = (mi && mi.name) ? mi.name : (data.active_model || "");
    const pillLabel = isUnconfigured
      ? t("dyn_connect_provider")
      : ((prettyName && data.active_model !== "-") ? prettyName : (data.active_provider || t("dyn_connect_provider")));
    if ($("provider-pill-text")) $("provider-pill-text").textContent = pillLabel;
    // Prefer the explicit effort list (`reasoning_efforts`);
    // fall back to the older derived levels for old payloads.
    const reasLevels = (mi && Array.isArray(mi.reasoning_efforts) && mi.reasoning_efforts.length)
      ? mi.reasoning_efforts
      : ((mi && Array.isArray(mi.reasoning_levels)) ? mi.reasoning_levels : []);
    setActiveReasoningLevels(reasLevels);
    setActiveReasoningVisibility((mi && mi.reasoning_visibility) || "");
    setActiveReasoningWireMap((mi && mi.reasoning_wire_map) || {});
    if (data.reasoning_effort) setCurrentReasoningLevel(data.reasoning_effort);
    syncEffortUi();
    if ($("models-dev-meta")) {
      if (data.models_dev_provider_count > 0) {
        $("models-dev-meta").style.display = "block";
        $("models-dev-meta").textContent = t("dyn_catalog_synced", data.models_dev_provider_count, data.models_dev_model_count);
      } else {
        $("models-dev-meta").style.display = "none";
      }
    }
    const sel = $("model-select");
    if (sel) {
      sel.innerHTML = "";
      const seen = new Set();
      const appendOpt = (parent, mId, mName, provId, ctx, hasReas) => {
        const key = `${provId}::${mId}`;
        if (!mId || seen.has(key)) return;
        seen.add(key);
        const opt = document.createElement("option");
        opt.value = `${provId}||${mId}`;
        const ctxTag = ctx ? `, ${Math.round(ctx / 1000)}k` : "";
        const rTag = hasReas ? t("dyn_reasoning_suffix") : "";
        opt.textContent = `${mName || mId}${ctxTag}${rTag}`;
        if (mId === data.active_model && provId === data.active_provider) opt.selected = true;
        parent.appendChild(opt);
      };
      // Active model first
      const activeGrp = document.createElement("optgroup");
      activeGrp.label = t("dyn_active_n", data.active_provider || "default");
      appendOpt(
        activeGrp,
        data.active_model,
        prettyName || data.active_model,
        data.active_provider || "default",
        mi?.context_limit,
        Array.isArray(mi?.reasoning_levels) && mi.reasoning_levels.length > 0
      );
      if (activeGrp.children.length) sel.appendChild(activeGrp);
      for (const p of providersCache) {
        if (p.active || p.status === "saved" || p.status === "env" || p.status === "local" || p.status === "oauth") {
          const grp = document.createElement("optgroup");
          grp.label = p.name;
          const infos = (Array.isArray(p.chat_models_info) && p.chat_models_info.length)
            ? p.chat_models_info
            : (p.models_info || []);
          if (infos.length) {
            for (const m of infos) {
              appendOpt(grp, m.id, m.name, p.id, m.context_limit, Array.isArray(m.reasoning_levels) && m.reasoning_levels.length > 0);
            }
          } else {
            for (const m of (p.models || [p.default_model])) appendOpt(grp, m, m, p.id, null, false);
          }
          if (grp.children.length) sel.appendChild(grp);
        }
      }
    }
    renderProvidersGrid();
  } catch (e) {}
}
const PROV_CODES = {
  anthropic: "AN", openai: "OA", openrouter: "OR", google: "GG", xai: "xA",
  deepseek: "DS", groq: "GQ", mistral: "MI", together: "TG", fireworks: "FW",
  cerebras: "CB", perplexity: "PX", cohere: "CO", deepinfra: "DI", bedrock: "BR",
  vertex: "VX", azure: "AZ", ollama: "OL", lmstudio: "LM", vllm: "VL",
  github: "GH", huggingface: "HF", sambanova: "SN", hyperbolic: "HY",
  nebius: "NB", novita: "NV", venice: "VN", moonshot: "MS"
};
function isLegacyCatalogModel(id) {
  const s = String(id || "").toLowerCase();
  // Generic version / snapshot heuristics over dynamic models.dev + live-discovered catalogs
  return (
    /(?:^|[\/-])(?:gpt-3\.5|gpt-4o-2024|gpt-4-0|gpt-4-turbo|gemini-1\.|gemini-2\.0|claude-2|claude-3-(?:opus|sonnet|haiku)|grok-2|llama-3\.0|llama-3\.1|mistral-7b|embedding-001)/.test(s) ||
    /-2023\d{4}|-2024\d{4}|@2024\d{4}/.test(s) ||
    /\bpreview-0[0-9]-\d{2}\b|\blegacy\b|\bdeprecated\b/.test(s)
  );
}
function filterModelsForTier(list) {
  if (modelTierMode === "all" || !Array.isArray(list)) return list || [];
  const kept = list.filter((item) => !isLegacyCatalogModel(typeof item === "string" ? item : item.id));
  return kept.length ? kept : list;
}
$("prov-discover-live-btn")?.addEventListener("click", async () => {
  const pid = ($("prov-id")?.value || "").trim();
  if (!pid) return;
  const btn = $("prov-discover-live-btn");
  if (btn) btn.disabled = true;
  if ($("prov-status")) $("prov-status").textContent = t("dyn_fetching_live");
  try {
    const res = await apiFetch(`/api/providers/${encodeURIComponent(pid)}/discover`, { method: "POST" });
    const data = await res.json();
    if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
    if ($("prov-status")) $("prov-status").textContent = t("dyn_live_loaded", data.count || 0);
    const mp = $("prov-model-picker");
    const infos = filterModelsForTier(data.models_info || []);
    if (mp && infos.length > 0) {
      mp.style.display = "block";
      mp.innerHTML = infos.map((m) => `<option value="${escapeHtml(m.id)}">${escapeHtml(m.name || m.id)}</option>`).join("");
    }
    void loadProviders();
  } catch (e) {
    if ($("prov-status")) $("prov-status").textContent = t("dyn_live_discovery", e.message);
  } finally {
    if (btn) btn.disabled = false;
  }
});
export { PROV_CODES, filterModelsForTier, isLegacyCatalogModel, loadProviders };
