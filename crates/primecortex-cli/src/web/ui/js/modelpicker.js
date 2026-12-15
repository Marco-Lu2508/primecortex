// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { filterModelsForTier, loadProviders } from "./providers-a.js";
import { openProviderConfigModal } from "./providers-b.js";
import { $, activeModelId, activeProviderId, currentLang, editingAllowedModels, mpSelectedIdx, picker, promptEl, providersCache, setEditingAllowedModels, setMpSelectedIdx } from "./state.js";


function isNonChatModelJs(id) {
  const s = String(id || "").trim().toLowerCase();
  const tail = s.split("/").pop() || s;
  return (
    tail.includes("embedding") ||
    tail.startsWith("embed-") ||
    tail.includes("-embed-") ||
    tail.endsWith("-embed") ||
    tail.startsWith("text-embedding") ||
    tail.startsWith("bge-") ||
    tail.startsWith("e5-") ||
    tail.startsWith("voyage-") ||
    tail.startsWith("rerank") ||
    tail.includes("-rerank") ||
    tail.startsWith("tts-") ||
    tail.endsWith("-tts") ||
    tail.includes("-tts-") ||
    tail.startsWith("whisper") ||
    tail.includes("-transcribe") ||
    tail.startsWith("dall-e") ||
    tail.startsWith("gpt-image") ||
    tail.startsWith("imagen") ||
    tail.startsWith("veo-") ||
    tail.startsWith("veo@") ||
    tail.startsWith("sora-") ||
    tail.startsWith("flux-") ||
    tail.startsWith("stable-diffusion") ||
    tail.startsWith("sdxl") ||
    tail.includes("moderation") ||
    tail.startsWith("chirp") ||
    tail.startsWith("lyria")
  );
}

function modelSourceLabel(p) {
  if (p.models_source === "custom" && Array.isArray(p.allowed_models) && p.allowed_models.length) {
    return `Meine Modelle (${p.allowed_models.length})`;
  }
  if (p.models_source === "discovered" && (p.discovered_count || 0) > 0) {
    return `Account Live (${p.discovered_count})`;
  }
  if (p.is_custom) return "Custom";
  return "Katalog";
}

function renderAllowedChips() {
  const box = $("prov-allowed-chips");
  if (!box) return;
  box.innerHTML = "";
  if (!editingAllowedModels.length) {
    box.innerHTML = `<span class="helper" style="font-size:11.5px;">Noch keine eigenen Modelle eingetragen — nutzt entdeckte Account-Modelle oder Standard-Modell.</span>`;
    return;
  }
  for (const mid of editingAllowedModels) {
    const chip = document.createElement("span");
    chip.style.cssText = "display:inline-flex;align-items:center;gap:5px;padding:3px 8px;border-radius:999px;background:var(--bg-2);border:1px solid var(--border);font-size:11.5px;";
    chip.innerHTML = `<span class="mono">${escapeHtml(mid)}</span><button type="button" aria-label="Entfernen" style="border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:13px;line-height:1;padding:0 2px;">×</button>`;
    chip.querySelector("button").onclick = () => {
      setEditingAllowedModels(editingAllowedModels.filter((x) => x !== mid));
      renderAllowedChips();
    };
    box.appendChild(chip);
  }
}

function addAllowedModelsFromInput() {
  const inp = $("prov-allowed-add-input");
  if (!inp) return;
  const parts = inp.value.split(/[,\n]+/).map((s) => s.trim()).filter(Boolean);
  if (!parts.length) return;
  for (const id of parts) {
    if (!editingAllowedModels.includes(id)) editingAllowedModels.push(id);
  }
  if (!$("prov-model")?.value.trim() && editingAllowedModels.length) {
    $("prov-model").value = editingAllowedModels[0];
  }
  inp.value = "";
  renderAllowedChips();
}
$("prov-allowed-add-btn")?.addEventListener("click", addAllowedModelsFromInput);
$("prov-allowed-add-input")?.addEventListener("keydown", (ev) => {
  if (ev.key === "Enter") {
    ev.preventDefault();
    addAllowedModelsFromInput();
  }
});

function closeModelPicker() {
  $("model-picker-popover")?.classList.remove("open");
  $("provider-pill")?.setAttribute("aria-expanded", "false");
  setMpSelectedIdx(-1);
}

async function switchModelQuick(provider, model) {
  if (!model) return;
  const pillTxt = $("provider-pill-text");
  const prevTxt = pillTxt ? pillTxt.textContent : "";
  if (pillTxt) pillTxt.textContent = `${model} …`;
  closeModelPicker();
  try {
    const res = await fetch("/api/providers/use", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ provider: provider || activeProviderId || undefined, model }),
    });
    if (!res.ok) {
      if (pillTxt) pillTxt.textContent = prevTxt;
      return;
    }
    await loadProviders();
  } catch (_) {
    if (pillTxt) pillTxt.textContent = prevTxt;
  }
}

function updateMpKeyboardHighlight() {
  const items = Array.from(document.querySelectorAll("#mp-list .mp-item"));
  items.forEach((el, i) => {
    el.style.outline = i === mpSelectedIdx ? "1.5px solid var(--accent)" : "";
    if (i === mpSelectedIdx) el.scrollIntoView({ block: "nearest" });
  });
}

function renderModelPickerList() {
  const listEl = $("mp-list");
  if (!listEl) return;
  setMpSelectedIdx(-1);
  const q = ($("mp-search-input")?.value || "").trim().toLowerCase();
  const configured = (providersCache || []).filter(
    (p) => p.active || p.status === "saved" || p.status === "env" || p.status === "local" || p.status === "oauth"
  );
  // Active provider first, then alphabetically
  configured.sort((a, b) => ((b.active ? 1 : 0) - (a.active ? 1 : 0)) || (a.name || a.id).localeCompare(b.name || b.id));

  listEl.innerHTML = "";
  let totalShown = 0;

  for (const p of configured) {
    // Prefer backend-curated `chat_models_info` (already respects allowed_models / discovered-only & excludes embeddings/TTS/image-only)
    const rawInfos = Array.isArray(p.chat_models_info) && p.chat_models_info.length
      ? p.chat_models_info
      : (Array.isArray(p.models_info) && p.models_info.length
          ? p.models_info
          : (p.models && p.models.length ? p.models : (p.default_model ? [p.default_model] : [])).map((id) => ({ id, name: id })));

    const isExclusive = p.models_source === "custom" || p.models_source === "discovered";
    const candidateList = isExclusive ? rawInfos : filterModelsForTier(rawInfos);

    const seen = new Set();
    const items = [];
    if (p.id === activeProviderId && activeModelId) {
      const match = rawInfos.find((m) => m.id === activeModelId);
      items.push(match || { id: activeModelId, name: activeModelId });
      seen.add(activeModelId);
    }
    for (const m of candidateList) {
      if (!m || !m.id || seen.has(m.id)) continue;
      if (isNonChatModelJs(m.id) && m.id !== activeModelId && m.id !== p.default_model) continue;
      seen.add(m.id);
      items.push(m);
    }

    const filtered = q
      ? items.filter((m) =>
          (m.id || "").toLowerCase().includes(q) ||
          (m.name || "").toLowerCase().includes(q) ||
          (p.name || "").toLowerCase().includes(q) ||
          (p.id || "").toLowerCase().includes(q)
        )
      : items;
    if (!filtered.length) continue;

    const hdr = document.createElement("div");
    hdr.className = "mp-group-hdr";
    const srcLabel = modelSourceLabel(p);
    hdr.innerHTML = `
      <span style="display:inline-flex;align-items:center;gap:6px;">
        <span>${escapeHtml(p.name || p.id)}</span>
        <span style="font-weight:500;opacity:0.75;text-transform:none;">${escapeHtml(srcLabel)}</span>
      </span>
      <button type="button" class="mp-edit-prov" title="Meine Modelle für ${escapeHtml(p.name || p.id)} bearbeiten" style="border:0;background:transparent;color:var(--muted);cursor:pointer;font-size:11px;padding:1px 5px;border-radius:5px;">Bearbeiten</button>
    `;
    hdr.querySelector(".mp-edit-prov").onclick = (ev) => {
      ev.stopPropagation();
      closeModelPicker();
      activateView("providers");
      setTimeout(() => openProviderConfigModal(p), 30);
    };
    listEl.appendChild(hdr);

    for (const m of filtered.slice(0, 50)) {
      const isCur = p.id === activeProviderId && m.id === activeModelId;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "mp-item" + (isCur ? " active" : "");
      btn.setAttribute("role", "option");
      btn.setAttribute("aria-selected", isCur ? "true" : "false");
      const ctxBadge = m.context_limit ? `${Math.round(m.context_limit / 1000)}k` : "";
      const reasBadge = Array.isArray(m.reasoning_levels) && m.reasoning_levels.length ? "Reasoning" : "";
      const visBadge = m.vision ? "Vision" : "";
      const showSubId = m.name && m.name !== m.id;
      btn.innerHTML = `
        <span class="mp-item-main">
          <span class="mp-item-name">${escapeHtml(m.name || m.id)}</span>
          ${showSubId ? `<span class="mp-item-id mono">${escapeHtml(m.id)}</span>` : ""}
        </span>
        <span class="mp-item-badges">
          ${ctxBadge ? `<span>${ctxBadge}</span>` : ""}
          ${visBadge ? `<span title="Vision">${visBadge}</span>` : ""}
          ${reasBadge ? `<span title="Reasoning">${reasBadge}</span>` : ""}
          ${isCur ? `<span style="color:var(--accent);font-weight:700;">✓</span>` : ""}
        </span>
      `;
      btn.addEventListener("click", () => void switchModelQuick(p.id, m.id));
      listEl.appendChild(btn);
      totalShown++;
    }
  }

  if (totalShown === 0) {
    const empty = document.createElement("div");
    empty.style.cssText = "padding:14px 10px;font-size:12px;color:var(--muted);text-align:center;";
    const mpEmpty = {
      de: "Noch kein Provider konfiguriert — unten „Provider & API-Keys verwalten“ öffnen.",
      fr: "Aucun fournisseur configuré — ouvrez « Gérer fournisseurs & clés API » ci-dessous.",
      es: "Aún no hay proveedores configurados — abre « Gestionar proveedores y claves API » abajo.",
      ja: "プロバイダーが未設定です。下の「プロバイダーとAPIキーを管理」を開いてください。",
      zh: "尚未配置提供商 — 请打开下方的“管理提供商与 API 密钥”。",
    }[currentLang] || "No provider configured yet — open “Manage providers & API keys” below.";
    const mpNoMatch = {
      de: `Kein Chat-Modell für „${q}“ gefunden — unten als Custom-ID eingeben.`,
      fr: `Aucun modèle de chat pour « ${q} » — saisissez un ID personnalisé ci-dessous.`,
      es: `Sin modelo de chat para «${q}» — ingresa un ID personalizado abajo.`,
      ja: `「${q}」のチャットモデルが見つかりません。下にカスタムIDを入力してください。`,
      zh: `未找到“${q}”的聊天模型 — 请在下方输入自定义 ID。`,
    }[currentLang] || `No chat model for “${q}” — enter a custom ID below.`;
    empty.textContent = q ? mpNoMatch : mpEmpty;
    listEl.appendChild(empty);
  }
}

$("provider-pill")?.addEventListener("click", async (ev) => {
  ev.stopPropagation();
  const pop = $("model-picker-popover");
  if (!pop) return;
  const willOpen = !pop.classList.contains("open");
  $("effort-popover")?.classList.remove("open");
  if (willOpen) {
    if (!providersCache || !providersCache.length) {
      await loadProviders();
    }
    if ($("mp-search-input")) $("mp-search-input").value = "";
    renderModelPickerList();
    pop.classList.add("open");
    $("provider-pill")?.setAttribute("aria-expanded", "true");
    setTimeout(() => $("mp-search-input")?.focus(), 20);
  } else {
    closeModelPicker();
  }
});
$("mp-search-input")?.addEventListener("input", renderModelPickerList);
$("mp-search-input")?.addEventListener("keydown", (ev) => {
  const items = Array.from(document.querySelectorAll("#mp-list .mp-item"));
  if (!items.length) return;
  if (ev.key === "ArrowDown") {
    ev.preventDefault();
    setMpSelectedIdx((mpSelectedIdx + 1) % items.length);
    updateMpKeyboardHighlight();
  } else if (ev.key === "ArrowUp") {
    ev.preventDefault();
    setMpSelectedIdx(mpSelectedIdx <= 0 ? items.length - 1 : mpSelectedIdx - 1);
    updateMpKeyboardHighlight();
  } else if (ev.key === "Enter" && mpSelectedIdx >= 0 && items[mpSelectedIdx]) {
    ev.preventDefault();
    items[mpSelectedIdx].click();
  }
});
$("mp-custom-form")?.addEventListener("submit", (ev) => {
  ev.preventDefault();
  const v = ($("mp-custom-input")?.value || "").trim();
  if (!v) return;
  if ($("mp-custom-input")) $("mp-custom-input").value = "";
  void switchModelQuick(activeProviderId, v);
});
$("mp-manage-providers-btn")?.addEventListener("click", () => {
  closeModelPicker();
  activateView("providers");
});
document.addEventListener("click", (ev) => {
  const wrap = $("model-picker-wrap");
  if (wrap && !wrap.contains(ev.target)) closeModelPicker();
});
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape") closeModelPicker();
});

// Send button quiet-until-typed affordance
promptEl?.addEventListener("input", () => {
  $("send")?.classList.toggle("ready", promptEl.value.trim().length > 0);
});

export { addAllowedModelsFromInput, closeModelPicker, isNonChatModelJs, modelSourceLabel, renderAllowedChips, renderModelPickerList, switchModelQuick, updateMpKeyboardHighlight };
