// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { $ } from "./state.js";

// Modal open/close helpers
function wireModal(id, openBtnId, closeIds) {
  const el = $(id); if (!el) return;
  if (openBtnId) $(openBtnId)?.addEventListener("click", () => el.classList.add("open"));
  for (const cid of closeIds) $(cid)?.addEventListener("click", () => el.classList.remove("open"));
  el.addEventListener("click", (e) => { if (e.target === el) el.classList.remove("open"); });
}
wireModal("prov-modal", null, ["prov-modal-close", "prov-modal-cancel"]);
wireModal("custom-prov-modal", "open-custom-prov-modal", ["cust-modal-close", "cust-modal-cancel"]);
wireModal("custom-mcp-modal", "open-custom-mcp-modal", ["mcp-modal-close", "mcp-modal-cancel"]);

export { wireModal };
