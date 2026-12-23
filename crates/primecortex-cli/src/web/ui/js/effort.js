// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { nearestEffort } from "./ui-helpers.js";
import { $, activeReasoningLevels, activeReasoningVisibility, activeReasoningWireMap, currentReasoningLevel, setCurrentReasoningLevel } from "./state.js";

function formatEffortLabel(lvl) {
  const key = "dyn_effort_" + (lvl || "").toLowerCase();
  const label = t(key);
  return label === key ? lvl : label;
}
function closeEffortPopover() {
  const pop = $("effort-popover");
  if (!pop) return;
  pop.classList.remove("open");
  $("effort-cycle")?.setAttribute("aria-expanded", "false");
}
function renderEffortPopover() {
  const pop = $("effort-popover");
  const inline = $("effort-popover-inline");
  if (!pop && !inline) return;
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
  if (inline && inline !== pop) {
    inline.innerHTML = pop.innerHTML;
    inline.querySelectorAll("[data-effort]").forEach((opt) => {
      opt.onclick = pop.querySelector(`[data-effort="${opt.dataset.effort}"]`)?.onclick || null;
    });
  }
}
function syncEffortUi() {
  const wrap = $("effort-wrap");
  const btn = $("effort-cycle");
  if (!btn) return;
  // The chip label follows the language even before a provider load
  // fills activeReasoningLevels, so update it before the early return.
  if ($("effort-label")) $("effort-label").textContent = formatEffortLabel(currentReasoningLevel);
  const hint = $("effort-hint");
  const setHint = (txt) => { if (hint) { hint.textContent = txt; hint.style.display = txt ? "inline" : "none"; } };
  if (!activeReasoningLevels || activeReasoningLevels.length === 0) {
    // No reasoning control for this model: hide the chip, keep a
    // short honest note where the control would be.
    setHint(t("dyn_reasoning_not_supported"));
    if (wrap) wrap.style.display = "none";
    btn.style.display = "none";
    return;
  }
  setHint(activeReasoningVisibility === "encrypted_only" ? t("dyn_reasoning_no_text") : "");
  if (wrap) wrap.style.display = "inline-flex";
  btn.style.display = "inline-flex";
  if (!activeReasoningLevels.includes(currentReasoningLevel)) {
    setCurrentReasoningLevel(nearestEffort(activeReasoningLevels, currentReasoningLevel));
    if ($("effort-label")) $("effort-label").textContent = formatEffortLabel(currentReasoningLevel);
  }
  // No silent downgrade: when this wire caps the chosen level
  // (max -> xhigh / max -> high), show the mapping on the chip.
  const mapped = activeReasoningWireMap ? activeReasoningWireMap[String(currentReasoningLevel).toLowerCase()] : null;
  if (mapped && mapped !== currentReasoningLevel) {
    setHint(activeReasoningVisibility === "encrypted_only"
      ? `${t("dyn_reasoning_mapped", currentReasoningLevel, mapped)} \u00b7 ${t("dyn_reasoning_no_text")}`
      : t("dyn_reasoning_mapped", currentReasoningLevel, mapped));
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
