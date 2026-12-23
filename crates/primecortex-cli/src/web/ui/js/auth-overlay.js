// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { t } from "./i18n.js";
import { $ } from "./state.js";

// ---------------------------------------------------------------------------
// Enterprise Auth: HttpOnly Session Cookie Login Overlay + Native OIDC SSO
// + Global 401 Interceptor (never hang on "Loading...")
// ---------------------------------------------------------------------------
(function initWebAuthOverlay() {
  const overlay = document.createElement("div");
  overlay.id = "auth-login-overlay";
  overlay.style.cssText = "display:none;position:fixed;inset:0;z-index:9999;background:rgba(12,12,14,0.82);backdrop-filter:blur(8px);align-items:center;justify-content:center;padding:20px;";
  overlay.innerHTML = `
    <div style="width:100%;max-width:410px;background:var(--bg-2,#1a1917);border:1px solid var(--border,rgba(255,255,255,0.12));border-radius:16px;padding:24px;box-shadow:0 24px 60px rgba(0,0,0,0.45);display:flex;flex-direction:column;gap:14px;">
      <div>
        <h2 style="margin:0 0 4px 0;font-size:19px;">${t("dyn_signin_title")}</h2>
        <p style="margin:0;font-size:12.5px;color:var(--text-2,#a8a29e);">${t("dyn_signin_sub")}</p>
      </div>
      <div id="auth-error-banner" style="display:none;padding:9px 12px;border-radius:8px;background:rgba(239,68,68,0.14);border:1px solid rgba(239,68,68,0.4);color:#fca5a5;font-size:12.5px;"></div>
      <div id="auth-oidc-section" style="display:none;">
        <a id="auth-oidc-btn" href="/api/auth/oidc/start" class="btn accent" style="width:100%;justify-content:center;height:38px;font-size:13.5px;text-decoration:none;display:flex;align-items:center;gap:8px;">${t("dyn_signin_sso")}</a>
      </div>
      <form id="auth-password-form" style="display:none;flex-direction:column;gap:10px;">
        <div class="field"><label for="auth-username">${t("dyn_username")}</label><input id="auth-username" class="input" autocomplete="username" placeholder="admin"></div>
        <div class="field"><label for="auth-password">${t("dyn_password")}</label><input id="auth-password" class="input" type="password" autocomplete="current-password" placeholder="••••••••"></div>
        <button class="btn accent" type="submit" style="height:36px;width:100%;justify-content:center;">${t("dyn_signin")}</button>
      </form>
      <form id="auth-token-form" style="display:none;flex-direction:column;gap:10px;">
        <div class="field"><label for="auth-token-input">${t("dyn_web_token")}</label><input id="auth-token-input" class="input mono" type="password" placeholder="PRIMECORTEX_WEB_TOKEN"></div>
        <button class="btn secondary" type="submit" style="height:36px;width:100%;justify-content:center;">${t("dyn_signin_token")}</button>
      </form>
    </div>
  `;
  document.body.appendChild(overlay);

  let authMeta = null;
  function showAuthError(msg) {
    const b = $("auth-error-banner");
    if (!b) return;
    if (msg) {
      b.textContent = msg;
      b.style.display = "block";
    } else {
      b.style.display = "none";
    }
  }

  function applyAuthMeta(meta) {
    authMeta = meta || {};
    const m = authMeta.methods || {};
    if ($("auth-oidc-section")) {
      $("auth-oidc-section").style.display = m.oidc ? "block" : "none";
      if ($("auth-oidc-btn")) {
        $("auth-oidc-btn").textContent = t("dyn_signin_with", m.oidc_provider_name || "SSO");
      }
    }
    if ($("auth-password-form")) $("auth-password-form").style.display = m.password ? "flex" : "none";
    if ($("auth-token-form")) $("auth-token-form").style.display = (m.token || (!m.password && !m.oidc)) ? "flex" : "none";

    const pill = $("auth-user-pill");
    if (pill) {
      if (authMeta.auth_required && authMeta.authenticated && authMeta.user) {
        pill.style.display = "flex";
        if ($("auth-user-name")) {
          $("auth-user-name").textContent = authMeta.user.email || authMeta.user.name || authMeta.user.id;
        }
      } else {
        pill.style.display = "none";
      }
    }
    if (authMeta.auth_required && !authMeta.authenticated) {
      overlay.style.display = "flex";
    } else {
      overlay.style.display = "none";
    }
  }

  async function refreshAuthStatus(errMsg) {
    try {
      const r = await rawFetch("/api/auth/me", { credentials: "same-origin" });
      if (r.ok) {
        applyAuthMeta(await r.json());
      }
    } catch (_) {}
    if (errMsg) showAuthError(errMsg);
  }
  window.pcShowLoginModal = (msg) => {
    overlay.style.display = "flex";
    void refreshAuthStatus(msg);
  };

  /** Ask for the password or token again; null when cancelled. */
  function askCredential(kind) {
    return new Promise((resolve) => {
      const back = document.createElement("div");
      back.id = "step-up-overlay";
      back.style.cssText = overlay.style.cssText.replace("display: none", "display: flex");
      back.innerHTML = `
        <form style="width:100%;max-width:380px;background:var(--bg-menu,#1a1917);border:1px solid var(--border);border-radius:14px;padding:20px;display:flex;flex-direction:column;gap:12px;">
          <h2 style="margin:0;font-size:16px;">${t("dyn_step_up_title")}</h2>
          <p style="margin:0;font-size:12.5px;color:var(--muted);line-height:1.45;">${t("dyn_step_up_text")}</p>
          <div class="field"><label for="step-up-input">${t(kind === "password" ? "dyn_password" : "dyn_web_token")}</label><input id="step-up-input" class="input" type="password" autocomplete="${kind === "password" ? "current-password" : "off"}"></div>
          <div style="display:flex;justify-content:flex-end;gap:8px;"><button class="btn ghost" type="button">${t("dyn_step_up_cancel")}</button><button class="btn accent" type="submit">${t("dyn_step_up_ok")}</button></div>
        </form>`;
      const done = (value) => { back.remove(); resolve(value); };
      back.querySelector("form").addEventListener("submit", (ev) => {
        ev.preventDefault();
        done({ [kind]: back.querySelector("input").value });
      });
      back.querySelector("button[type=button]").addEventListener("click", () => done(null));
      back.addEventListener("keydown", (ev) => { if (ev.key === "Escape") done(null); });
      document.body.appendChild(back);
      back.querySelector("input").focus();
    });
  }

  /** The server wants proof that this is the user. Returns the text to
   * show, or "" when the request can be repeated. */
  async function stepUp() {
    const m = authMeta?.methods || {};
    const kind = m.password ? "password" : m.token ? "token" : "";
    if (!kind) return t("dyn_step_up_unavailable");
    const credential = await askCredential(kind);
    if (!credential) return t("dyn_step_up_cancelled");
    const r = await rawFetch("/api/auth/step-up", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(credential),
    });
    return r.ok ? "" : t(r.status === 429 ? "dyn_step_up_locked" : "dyn_step_up_wrong");
  }

  // Set by the desktop app for its own window only.
  const ownerKey = window.__pcOwnerKey || "";

  // Wrap global fetch to send HttpOnly cookies on same-origin calls and pop login modal on 401
  const rawFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : (input && input.url) || "";
    const isApi = url.startsWith("/api/") || url.startsWith("/v1/");
    const opts = isApi ? Object.assign({ credentials: "same-origin" }, init || {}) : init;
    if (isApi && ownerKey) {
      opts.headers = new Headers(opts.headers);
      opts.headers.set("X-PrimeCortex-Owner", ownerKey);
    }
    let resp = await rawFetch(input, opts);
    if (isApi && resp.status === 403) {
      const body = await resp.clone().json().catch(() => ({}));
      if (body.code === "step_up_required") {
        const error = await stepUp();
        resp = error
          ? new Response(JSON.stringify({ ...body, error }), { status: 403, headers: { "Content-Type": "application/json" } })
          : await rawFetch(input, opts);
      }
    }
    if (isApi && resp.status === 401 && !url.startsWith("/api/auth/")) {
      window.pcShowLoginModal(t("dyn_session_expired"));
    }
    return resp;
  };

  async function submitLogin(body) {
    showAuthError("");
    try {
      const r = await rawFetch("/api/auth/login", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      });
      const d = await r.json().catch(() => ({}));
      if (!r.ok || !d.ok) {
        showAuthError(d.error || t("dyn_signin_failed", r.status));
        return;
      }
      overlay.style.display = "none";
      location.reload();
    } catch (e) {
      showAuthError(t("dyn_network_error", e.message));
    }
  }

  $("auth-password-form")?.addEventListener("submit", (ev) => {
    ev.preventDefault();
    void submitLogin({
      username: $("auth-username")?.value || "",
      password: $("auth-password")?.value || "",
    });
  });
  $("auth-token-form")?.addEventListener("submit", (ev) => {
    ev.preventDefault();
    void submitLogin({ token: $("auth-token-input")?.value || "" });
  });
  $("auth-logout-btn")?.addEventListener("click", async () => {
    try {
      await rawFetch("/api/auth/logout", { method: "POST", credentials: "same-origin" });
    } catch (_) {}
    location.reload();
  });

  // Surface ?auth_error=... from OIDC callback cleanly
  const qs = new URLSearchParams(location.search);
  const urlErr = qs.get("auth_error");
  if (urlErr) {
    showAuthError(t("dyn_sso_error", urlErr));
    qs.delete("auth_error");
    const cleanUrl = location.pathname + (qs.toString() ? `?${qs.toString()}` : "");
    history.replaceState(null, "", cleanUrl);
  }
  void refreshAuthStatus(urlErr ? t("dyn_sso_error", urlErr) : "");
})();
