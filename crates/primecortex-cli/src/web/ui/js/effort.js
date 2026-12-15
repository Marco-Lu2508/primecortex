// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $, activeReasoningLevels, currentLang, currentReasoningLevel, setCurrentReasoningLevel } from "./state.js";

const EFFORT_LABELS = {
  en: { off: "Off", none: "Off", on: "On", minimal: "Minimal", low: "Low", medium: "Medium", high: "High", xhigh: "xHigh", max: "Max" },
  de: { off: "Aus", none: "Aus", on: "An", minimal: "Minimal", low: "Niedrig", medium: "Mittel", high: "Hoch", xhigh: "Sehr hoch", max: "Max" },
  fr: { off: "Aucun", none: "Aucun", on: "Activé", minimal: "Minimal", low: "Faible", medium: "Moyen", high: "Élevé", xhigh: "Très élevé", max: "Max" },
  es: { off: "Apagado", none: "Apagado", on: "Activado", minimal: "Mínimo", low: "Bajo", medium: "Medio", high: "Alto", xhigh: "Muy alto", max: "Max" },
  ja: { off: "オフ", none: "オフ", on: "オン", minimal: "最小", low: "低", medium: "中", high: "高", xhigh: "特高", max: "最大" },
  zh: { off: "关闭", none: "关闭", on: "开启", minimal: "最小", low: "低", medium: "中", high: "高", xhigh: "超高", max: "最大" },
};
function formatEffortLabel(lvl) {
  const m = EFFORT_LABELS[currentLang] || EFFORT_LABELS.en;
  return m[(lvl || "").toLowerCase()] || lvl;
}
function closeEffortPopover() {
  const pop = $("effort-popover");
  if (!pop) return;
  pop.classList.remove("open");
  $("effort-cycle")?.setAttribute("aria-expanded", "false");
}
function renderEffortPopover() {
  const pop = $("effort-popover");
  if (!pop) return;
  pop.innerHTML = activeReasoningLevels.map((lvl) => {
    const active = lvl === currentReasoningLevel;
    return `<button type="button" class="effort-opt ${active ? "active" : ""}" data-effort="${escapeHtml(lvl)}" role="option" aria-selected="${active}">` +
      `<span>${escapeHtml(formatEffortLabel(lvl))}</span>` +
      `<span class="chk">✓</span>` +
      `</button>`;
  }).join("");
  pop.querySelectorAll("[data-effort]").forEach((opt) => {
    opt.onclick = async (ev) => {
      ev.stopPropagation();
      setCurrentReasoningLevel(opt.dataset.effort);
      closeEffortPopover();
      syncEffortUi();
      await fetch("/api/providers/use", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ reasoning_effort: currentReasoningLevel }),
      }).catch(() => {});
    };
  });
}
function syncEffortUi() {
  const wrap = $("effort-wrap");
  const btn = $("effort-cycle");
  if (!btn) return;
  // The chip label follows the language even before a provider load
  // fills activeReasoningLevels, so update it before the early return.
  if ($("effort-label")) $("effort-label").textContent = formatEffortLabel(currentReasoningLevel);
  if (!activeReasoningLevels || activeReasoningLevels.length === 0) {
    if (wrap) wrap.style.display = "none";
    btn.style.display = "none";
    return;
  }
  if (wrap) wrap.style.display = "inline-flex";
  btn.style.display = "inline-flex";
  if (!activeReasoningLevels.includes(currentReasoningLevel)) {
    setCurrentReasoningLevel(activeReasoningLevels[Math.min(activeReasoningLevels.length - 1, Math.floor(activeReasoningLevels.length / 2))]);
    if ($("effort-label")) $("effort-label").textContent = formatEffortLabel(currentReasoningLevel);
  }
  renderEffortPopover();
}
$("effort-cycle")?.addEventListener("click", (ev) => {
  ev.stopPropagation();
  if (!activeReasoningLevels.length) return;
  const pop = $("effort-popover");
  if (!pop) return;
  renderEffortPopover();
  const open = !pop.classList.contains("open");
  pop.classList.toggle("open", open);
  $("effort-cycle")?.setAttribute("aria-expanded", open ? "true" : "false");
  if (open) {
    (pop.querySelector(".effort-opt.active") || pop.querySelector(".effort-opt"))?.focus();
  }
});
$("effort-popover")?.addEventListener("keydown", (ev) => {
  const pop = $("effort-popover");
  if (!pop || !pop.classList.contains("open")) return;
  const opts = Array.from(pop.querySelectorAll(".effort-opt"));
  const idx = opts.indexOf(document.activeElement);
  if (ev.key === "Escape") {
    ev.preventDefault();
    closeEffortPopover();
    $("effort-cycle")?.focus();
  } else if (ev.key === "ArrowDown") {
    ev.preventDefault();
    opts[(idx + 1 + opts.length) % opts.length]?.focus();
  } else if (ev.key === "ArrowUp") {
    ev.preventDefault();
    opts[(idx - 1 + opts.length) % opts.length]?.focus();
  }
});
document.addEventListener("click", (ev) => {
  const wrap = $("effort-wrap");
  const pop = $("effort-popover");
  if (pop && pop.classList.contains("open") && wrap && !wrap.contains(ev.target)) {
    closeEffortPopover();
  }
});
$("gh-eye-btn")?.addEventListener("click", () => {
  const inp = $("gh-token-input");
  if (!inp) return;
  inp.type = inp.type === "password" ? "text" : "password";
});

export { closeEffortPopover, formatEffortLabel, renderEffortPopover, syncEffortUi };
export { EFFORT_LABELS };
