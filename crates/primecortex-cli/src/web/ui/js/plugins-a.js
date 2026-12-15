// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { safeUrl } from "./sanitize.js";
import { $ } from "./state.js";

// ---- Native Pure-Rust Plugins UI (OAuth 2.0 + PKCE + 64 Native Plugins) ----
let ghDevicePollTimer = null;
let pendingOAuthModalCtx = null;

function openOAuthSetupModal(info, targetId, connectFamily) {
  pendingOAuthModalCtx = { info, targetId, connectFamily };
  if ($("oauth-modal-title")) $("oauth-modal-title").textContent = `${info.display_name} — OAuth einmalig verbinden`;
  if ($("oauth-modal-desc")) {
    const appsCnt = (info.plugin_ids || []).length;
    $("oauth-modal-desc").textContent = appsCnt > 1
      ? `Einmalige Einrichtung für ${info.display_name}: Deckt automatisch alle ${appsCnt} Apps dieser Familie ab (${info.plugin_ids.join(", ")}). Danach reicht immer 1 Klick auf „${info.button_label}“.`
      : `Einmalige OAuth-App-Verbindung für ${info.display_name}. Danach meldest du dich direkt mit 1 Klick per Browser-Login an.`;
  }
  if ($("oauth-modal-redirect")) $("oauth-modal-redirect").value = info.redirect_uri || (window.location.origin + "/api/plugins/oauth/callback");
  if ($("oauth-modal-console")) $("oauth-modal-console").href = safeUrl(info.console_url);
  if ($("oauth-modal-env-hint")) $("oauth-modal-env-hint").textContent = info.env_prefix ? `Oder als Docker-Env setzen: ${info.env_prefix}_CLIENT_ID & ${info.env_prefix}_CLIENT_SECRET` : "";
  if ($("oauth-modal-cid")) $("oauth-modal-cid").value = "";
  if ($("oauth-modal-csec")) $("oauth-modal-csec").value = "";
  if ($("oauth-modal-err")) $("oauth-modal-err").textContent = "";
  $("oauth-setup-modal")?.classList.add("open");
}

function closeOAuthSetupModal() {
  $("oauth-setup-modal")?.classList.remove("open");
  pendingOAuthModalCtx = null;
}
$("oauth-modal-close")?.addEventListener("click", closeOAuthSetupModal);
$("oauth-modal-cancel")?.addEventListener("click", closeOAuthSetupModal);
$("oauth-copy-redirect")?.addEventListener("click", async () => {
  const val = $("oauth-modal-redirect")?.value || "";
  try { await navigator.clipboard.writeText(val); $("oauth-copy-redirect").textContent = "Kopiert ✓"; setTimeout(() => { if ($("oauth-copy-redirect")) $("oauth-copy-redirect").textContent = "Kopieren"; }, 1400); } catch {}
});
$("oauth-modal-save-go")?.addEventListener("click", async () => {
  if (!pendingOAuthModalCtx) return;
  const { info, targetId, connectFamily } = pendingOAuthModalCtx;
  const cid = ($("oauth-modal-cid")?.value || "").trim();
  const csec = ($("oauth-modal-csec")?.value || "").trim();
  if (!cid) {
    if ($("oauth-modal-err")) $("oauth-modal-err").textContent = "Bitte Client ID eintragen.";
    return;
  }
  const r = await fetch("/api/plugins/oauth/app/" + encodeURIComponent(info.family), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ client_id: cid, client_secret: csec }),
  });
  const d = await r.json().catch(() => ({}));
  if (!r.ok) {
    if ($("oauth-modal-err")) $("oauth-modal-err").textContent = d.error || "Speichern fehlgeschlagen.";
    return;
  }
  closeOAuthSetupModal();
  await startPluginOAuth(targetId || info.family, connectFamily);
});

async function startPluginOAuth(idOrFamily, connectFamily = true) {
  const toast = $("oauth-toast");
  if (toast) { toast.textContent = "Starte OAuth-Login..."; toast.style.color = "var(--muted)"; }
  try {
    const r = await fetch("/api/plugins/oauth/" + encodeURIComponent(idOrFamily) + "/start", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ origin: window.location.origin, connect_family: connectFamily }),
    });
    const d = await r.json().catch(() => ({}));
    if (r.status === 409 && d.needs_app_config) {
      if (toast) toast.textContent = "";
      openOAuthSetupModal(d, idOrFamily, connectFamily);
      return;
    }
    if (!r.ok || !d.auth_url) {
      if (toast) { toast.textContent = d.error || "OAuth Start fehlgeschlagen"; toast.style.color = "#f87171"; }
      return;
    }
    const w = 560, h = 700;
    const left = Math.max(0, Math.round((window.screen.width - w) / 2));
    const top = Math.max(0, Math.round((window.screen.height - h) / 2));
    const pop = window.open(d.auth_url, "primecortex_oauth", `width=${w},height=${h},left=${left},top=${top},popup=yes`);
    if (!pop) {
      window.open(d.auth_url, "_blank", "noopener");
    }
    if (toast) { toast.textContent = `Warte auf ${d.display_name} Login...`; toast.style.color = "var(--accent)"; }
  } catch (e) {
    if (toast) { toast.textContent = "Netzwerkfehler beim OAuth-Start"; toast.style.color = "#f87171"; }
  }
}

export { closeOAuthSetupModal, ghDevicePollTimer, openOAuthSetupModal, pendingOAuthModalCtx, startPluginOAuth };
