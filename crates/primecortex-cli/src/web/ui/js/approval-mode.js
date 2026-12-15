// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { $, currentApprovalMode, setCurrentApprovalMode } from "./state.js";

// ---- Approval Mode Selector (Composer Footer) ----
const APPROVAL_LABELS = {
  ask: "Genehmigung fragen",
  workspace: "Workspace Auto",
  full_auto: "Uneingeschränkter Zugriff",
};
function renderApprovalMode(mode) {
  setCurrentApprovalMode(APPROVAL_LABELS[mode] ? mode : "ask");
  const btn = $("approval-mode-btn");
  const lbl = $("approval-mode-label");
  if (lbl) lbl.textContent = APPROVAL_LABELS[currentApprovalMode];
  if (btn) {
    btn.classList.remove("mode-ask", "mode-workspace", "mode-full_auto");
    btn.classList.add("mode-" + currentApprovalMode);
  }
  document.querySelectorAll("[data-approval-mode]").forEach((el) => {
    el.classList.toggle("active", el.dataset.approvalMode === currentApprovalMode);
  });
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
    $("approval-popover")?.classList.remove("open");
    renderApprovalMode(mode);
    try {
      const res = await fetch("/api/approval-mode", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode }),
      });
      if (res.ok) {
        const d = await res.json();
        renderApprovalMode(d.mode || mode);
      }
    } catch (e) {}
  });
});
document.addEventListener("click", (e) => {
  if (!$("approval-popover")?.contains(e.target) && e.target !== $("approval-mode-btn")) {
    $("approval-popover")?.classList.remove("open");
  }
});

export { APPROVAL_LABELS, loadApprovalMode, renderApprovalMode };
