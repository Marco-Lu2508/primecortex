// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { approveOpenRequests } from "./approvals.js";
import { t } from "./i18n.js";
import { $, currentApprovalMode, setCurrentApprovalMode } from "./state.js";

// ---- Approval Mode Selector (Composer Footer) ----
const APPROVAL_MODES = ["ask", "workspace", "full_auto"];
function renderApprovalMode(mode) {
  setCurrentApprovalMode(APPROVAL_MODES.includes(mode) ? mode : "ask");
  const btn = $("approval-mode-btn");
  const lbl = $("approval-mode-label");
  if (lbl) {
    // The key goes along, so a language switch keeps the right label.
    lbl.dataset.i18n = currentApprovalMode;
    lbl.textContent = t(currentApprovalMode);
  }
  // The settings save the whole form: a stale value would undo the choice.
  if ($("set-approval-mode")) $("set-approval-mode").value = currentApprovalMode;
  if (btn) {
    btn.classList.remove("mode-ask", "mode-workspace", "mode-full_auto");
    btn.classList.add("mode-" + currentApprovalMode);
  }
  document.querySelectorAll("[data-approval-mode]").forEach((el) => {
    el.classList.toggle("active", el.dataset.approvalMode === currentApprovalMode);
  });
}
function showModeError(text) {
  const el = $("approval-mode-error");
  if (!el) return;
  el.textContent = text;
  el.style.display = text ? "" : "none";
}
async function loadApprovalMode() {
  try {
    const res = await fetch("/api/approval-mode");
    if (res.ok) {
      const d = await res.json();
      renderApprovalMode(d.mode || "ask");
    }
  } catch (e) {}
}
$("approval-mode-btn")?.addEventListener("click", (e) => {
  e.stopPropagation();
  $("approval-popover")?.classList.toggle("open");
});
document.querySelectorAll("[data-approval-mode]").forEach((opt) => {
  opt.addEventListener("click", async () => {
    const mode = opt.dataset.approvalMode;
    showModeError("");
    // The button shows what the server applies, never just the wish.
    try {
      const res = await fetch("/api/approval-mode", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode }),
      });
      const d = await res.json().catch(() => ({}));
      if (!res.ok) throw new Error(d.error || `HTTP ${res.status}`);
      renderApprovalMode(d.mode || mode);
      $("approval-popover")?.classList.remove("open");
      // "Without asking" also means the question on the screen.
      if (currentApprovalMode === "full_auto") {
        approveOpenRequests();
        document.dispatchEvent(new CustomEvent("pc:full-access"));
      }
    } catch (e) {
      showModeError(t("dyn_mode_not_changed", e.message));
    }
  });
});
document.addEventListener("click", (e) => {
  if (!$("approval-popover")?.contains(e.target) && e.target !== $("approval-mode-btn")) {
    $("approval-popover")?.classList.remove("open");
  }
});

export { loadApprovalMode, renderApprovalMode };
