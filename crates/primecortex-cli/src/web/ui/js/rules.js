// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { t } from "./i18n.js";
import { $ } from "./state.js";

// --- Policy Rules ---
async function loadRules() {
  const el = $("rules-toml"); if (!el) return;
  try {
    const res = await fetch("/api/rules"); if (!res.ok) return;
    const data = await res.json(); el.value = data.raw_toml || "";
  } catch (e) {}
}
$("rules-save").addEventListener("click", async () => {
  const raw_toml = $("rules-toml").value;
  const st = $("rules-status");
  const res = await fetch("/api/rules", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ raw_toml }),
  });
  st.textContent = res.ok ? t("dyn_rules_saved") : t("dyn_rules_save_failed");
});

export { loadRules };
