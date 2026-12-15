// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { loadNativePlugins } from "./plugins-b.js";
import { $ } from "./state.js";

window.addEventListener("message", async (ev) => {
  if (ev.origin !== window.location.origin) return;
  const data = ev.data;
  if (!data || data.type !== "primecortex-oauth-done") return;
  const toast = $("oauth-toast");
  if (data.ok) {
    if (toast) {
      toast.textContent = `✓ ${data.display_name} verbunden (${(data.connected_plugins || []).length} Apps)`;
      toast.style.color = "#3fb950";
    }
    await loadNativePlugins();
  } else if (toast) {
    toast.textContent = `OAuth Fehler: ${data.error || "abgebrochen"}`;
    toast.style.color = "#f87171";
  }
});

