// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { loadNativePlugins } from "./plugins-b.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

window.addEventListener("message", async (ev) => {
  if (ev.origin !== window.location.origin) return;
  const data = ev.data;
  if (!data || data.type !== "primecortex-oauth-done") return;
  const toast = $("oauth-toast");
  if (data.ok) {
    if (toast) {
      toast.textContent = "✓ " + t("dyn_oauth_done_n", data.display_name, (data.connected_plugins || []).length);
      toast.style.color = "#3fb950";
    }
    await loadNativePlugins();
  } else if (toast) {
    toast.textContent = t("dyn_oauth_error", data.error || t("dyn_aborted"));
    toast.style.color = "#f87171";
  }
});

