// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { loadApprovalMode } from "./approval-mode.js";
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { sendNative } from "./native-browser.js";
import { $, transcript, userPickedTheme } from "./state.js";
import { applyThemeState, ownColours } from "./themes.js";

// ---------------------------------------------------------------------------
// Central Comprehensive Settings Page (#view-general-settings) + Live Apply
// ---------------------------------------------------------------------------
(function initGeneralSettingsUi() {
  let openTab = "ui";
  function openSettingsTab(tabName = openTab) {
    openTab = tabName;
    document.querySelectorAll(".settings-tab-btn").forEach((b) => {
      const on = b.dataset.stab === tabName;
      b.classList.toggle("active", on);
      if (on && $("settings-title")) {
        $("settings-title").dataset.i18n = b.dataset.i18n;
        $("settings-title").textContent = b.textContent;
      }
    });
    document.querySelectorAll(".settings-pane").forEach((p) => {
      p.style.display = p.dataset.spane === tabName ? "" : "none";
    });
  }
  window.openSettingsTab = openSettingsTab;

  document.querySelectorAll(".settings-tab-btn").forEach((b) => {
    b.addEventListener("click", () => openSettingsTab(b.dataset.stab));
  });

  function applySettingsLive(s) {
    window.pcAppSettings = s || {};
    const root = document.documentElement;
    // Theme (preset + mode + accent) is owned by js/themes.js and the
    // per-scheme CSS accent pairs; settings only delegates so both
    // controls always show the same persisted state (F1/F3). A theme
    // the user just picked wins over this hydration.
    if (!userPickedTheme) {
      applyThemeState(
        { mode: s.theme_mode || s.theme, preset: s.theme_preset, accent: s.accent_color, background: s.theme_background, foreground: s.theme_foreground },
        { persist: false },
      );
    }
    // Font scale
    const scaleMap = { compact: "13px", normal: "14px", comfortable: "15.5px" };
    root.style.fontSize = scaleMap[s.font_scale] || "14px";
    // Terminal font size
    if ($("term-output") && s.terminal_font_size) {
      $("term-output").style.fontSize = `${s.terminal_font_size}px`;
    }
    // Live call badge preview
    if ($("live-defaults-badge")) {
      const bLabel = t(`dyn_live_backend_${s.live_backend || "auto"}`);
      const vLabel = s.live_vad_profile === "calm" ? t("dyn_vad_calm") : (s.live_vad_profile === "balanced" ? t("dyn_vad_balanced") : t("dyn_vad_fast"));
      $("live-defaults-badge").textContent = `${bLabel}, ${s.live_voice || "Puck"}, ${vLabel}`;
    }
    // Sync approval mode pill in composer if function exists
    if (typeof loadApprovalMode === "function") void loadApprovalMode();
    document.dispatchEvent(new CustomEvent("pc:settings-applied"));
  }

  function populateSettingsForm(s) {
    const setVal = (id, v) => { if ($(id)) $(id).value = v ?? ""; };
    const setChk = (id, v) => { if ($(id)) $(id).checked = !!v; };

    setVal("set-theme", s.theme_mode || s.theme || "dark");
    setVal("set-theme-preset", s.theme_preset || "");
    setVal("set-accent", s.accent_color || "");
    setVal("set-font-scale", s.font_scale || "normal");
    setVal("set-ui-font", s.ui_font || "");
    setVal("set-code-font", s.code_font || "");
    setChk("set-show-thinking-collapsed", s.show_thinking_collapsed !== false);
    setChk("set-compact-tools", s.compact_tool_groups !== false);
    setChk("set-auto-scroll", s.auto_scroll_chat !== false);
    setChk("set-send-enter", s.send_on_enter !== false);
    setChk("set-auto-tts", !!s.auto_tts_replies);
    setChk("set-sound-notif", s.sound_notifications !== false);
    setVal("set-notify-mode", s.notification_mode || "background");
    setVal("set-appshot-hotkey", s.appshot_hotkey || "alt_alt");
    setVal("set-appshot-dest", s.appshot_destination || "automatic");
    setChk("set-popout-ontop", s.popout_always_on_top !== false);

    setChk("set-live-one-click", s.live_one_click_start !== false);
    setVal("set-live-backend", s.live_backend || "auto");
    setVal("set-live-model", s.live_model || "");
    setVal("set-live-voice", s.live_voice || "Puck");
    setVal("set-live-vad", s.live_vad_profile || "fast");
    setVal("set-live-fps", String(s.live_video_fps || 1));
    setVal("set-sky-pointer", String(s.skydive_pointer_ms ?? 140));
    setVal("set-sky-rules", s.skydive_instructions || "");
    setVal("set-sky-hotkey", s.skydive_hotkey || "ctrl+shift+space");
    setChk("set-sky-keep-focus", !!s.skydive_keep_focus);
    setChk("set-live-barge-in", s.live_barge_in !== false);
    setChk("set-live-transcript", s.live_auto_transcript_to_chat !== false);

    setVal("set-approval-mode", s.approval_mode || "ask");
    setVal("set-effort", s.default_reasoning_effort || "high");
    setVal("set-max-steps", String(s.max_steps_per_turn || 1000));
    setVal("set-system-append", s.system_prompt_append || "");
    setChk("set-share-web-term", s.share_web_terminal_with_agent !== false);
    setChk("set-learn-chats", s.learn_from_chats !== false);

    setVal("set-m-video", s.video_model || "");
    setVal("set-m-veo", s.veo_model || "");
    setVal("set-m-image", s.image_model || "");
    setVal("set-m-az-image", s.azure_image_model || "");
    setVal("set-m-music", s.music_model || "");
    setVal("set-m-tts", s.tts_model || "");
    setVal("set-m-az-tts", s.azure_tts_model || "");
    setVal("set-m-tts-voice", s.tts_voice || "Puck");
    setVal("set-m-stt", s.stt_model || "");
    setVal("set-m-az-stt", s.azure_stt_model || "");
    setVal("set-m-live-v", s.live_vertex_model || "");
    setVal("set-m-live-g", s.live_gemini_model || "");

    setVal("set-br-jpeg", String(s.browser_jpeg_quality || 65));
    if ($("set-br-jpeg-val")) $("set-br-jpeg-val").textContent = String(s.browser_jpeg_quality || 65);
    setVal("set-br-settle", String(s.browser_smart_wait_settle_ms || 220));
    setChk("set-br-diff", s.browser_visual_diff_skip !== false);
    // Built-in browser parity settings live in /api/browser/data.
    void loadBrowserSettings();

    setVal("set-term-font", String(s.terminal_font_size || 12.5));
    if ($("set-term-font-val")) $("set-term-font-val").textContent = String(s.terminal_font_size || 12.5);
    setVal("set-term-sb", String(s.terminal_scrollback_kb || 64));
    setVal("set-term-shell", s.terminal_preferred_shell || "");

    setChk("set-proactive-enabled", !!s.proactive_enabled);
    setVal("set-proactive-iv", String(s.proactive_interval_secs || 900));
    setVal("set-proactive-budget", String(s.proactive_daily_token_budget || 50000));
    setChk("set-auto-sync-mdev", s.auto_sync_models_dev !== false);
  }

  async function loadBrowserSettings() {
    const data = await fetch("/api/browser/data").then((r) => (r.ok ? r.json() : null)).catch(() => null);
    if (!data || !data.available) return;
    const perms = data.permissions || {};
    const setSel = (id, v) => { const el = $(id); if (el) el.value = v || "ask"; };
    setSel("set-br-perm-browse", perms.browse);
    setSel("set-br-perm-download", perms.download);
    setSel("set-br-perm-upload", perms.upload);
    if ($("set-br-download-dir")) $("set-br-download-dir").value = data.download_dir || "";
    if ($("set-br-download-dir")) $("set-br-download-dir").placeholder = data.system_downloads_dir || "";
    if ($("set-br-ask-download")) $("set-br-ask-download").checked = !!data.ask_download_dir;
    if ($("set-br-devmode")) $("set-br-devmode").checked = !!data.developer_mode;
    renderSitePerms(perms.sites || []);
  }

  function renderSitePerms(sites) {
    const wrap = $("pc-br-sites");
    if (!wrap) return;
    wrap.innerHTML = "";
    for (const site of sites) {
      const row = document.createElement("div");
      row.className = "pc-settings-row";
      const label = document.createElement("label");
      label.textContent = site.host + (site.cdp ? " · CDP" : "");
      const sel = document.createElement("select");
      sel.className = "input";
      sel.setAttribute("aria-label", site.host);
      for (const [v, lbl] of [["", t("dyn_browser_perm_opt_ask") + " (site)"], ["always", t("dyn_browser_perm_opt_always")], ["block", t("dyn_browser_perm_opt_block")]]) {
        const o = document.createElement("option"); o.value = v; o.textContent = lbl; sel.appendChild(o);
      }
      sel.value = site.browse || site.download || site.upload || "";
      sel.addEventListener("change", async () => {
        await fetch("/api/browser/permissions/site", {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ host: site.host, browse: sel.value }),
        }).then((r) => { if (!r.ok) loadBrowserSettings(); });
      });
      const rm = document.createElement("button");
      rm.type = "button"; rm.className = "btn ghost"; rm.textContent = t("dyn_browser_site_remove");
      rm.addEventListener("click", async () => {
        await fetch("/api/browser/permissions/site", {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ host: site.host, remove: true }),
        });
        loadBrowserSettings();
      });
      row.append(label, sel, rm);
      wrap.appendChild(row);
    }
  }

  async function saveBrowserSettings() {
    const body = {
      browse: $("set-br-perm-browse")?.value,
      download: $("set-br-perm-download")?.value,
      upload: $("set-br-perm-upload")?.value,
      download_dir: $("set-br-download-dir")?.value ?? "",
      ask_download_dir: $("set-br-ask-download")?.checked ?? false,
      developer_mode: $("set-br-devmode")?.checked ?? false,
    };
    const res = await fetch("/api/browser/settings", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    }).catch(() => null);
    if (!res || !res.ok) {
      const why = res ? await res.json().catch(() => ({})) : {};
      alert(why.error?.message || why.error || t("dyn_browser_failed", ""));
      loadBrowserSettings();
    }
    document.dispatchEvent(new CustomEvent("pc:browser-settings"));
  }

  async function searchBrowserHistory() {
    const q = $("set-br-history-q")?.value || "";
    const data = await fetch("/api/browser/history?q=" + encodeURIComponent(q) + "&limit=50").then((r) => (r.ok ? r.json() : null)).catch(() => null);
    const wrap = $("pc-br-history");
    if (!wrap) return;
    wrap.innerHTML = "";
    for (const e of data?.entries || []) {
      const row = document.createElement("div");
      row.className = "pc-history-row";
      const title = document.createElement("span"); title.className = "pc-history-title"; title.textContent = e.title || e.url;
      const url = document.createElement("span"); url.className = "pc-history-url"; url.textContent = e.url;
      const open = document.createElement("button"); open.type = "button"; open.className = "btn secondary"; open.textContent = t("dyn_browser_history_open");
      open.addEventListener("click", () => { window.dispatchEvent(new CustomEvent("pc:open-browser-url", { detail: e.url })); });
      const del = document.createElement("button"); del.type = "button"; del.className = "btn ghost"; del.textContent = t("dyn_browser_history_delete");
      del.addEventListener("click", async () => {
        await fetch("/api/browser/history/delete", {
          method: "POST", headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ url: e.url }),
        });
        searchBrowserHistory();
      });
      row.append(title, url, open, del);
      wrap.appendChild(row);
    }
  }

  function collectSettingsForm() {
    const val = (id, fb = "") => ($(id) ? $(id).value : fb);
    const chk = (id, fb = false) => ($(id) ? !!$(id).checked : fb);
    return {
      theme: val("set-theme", "dark"),
      theme_mode: val("set-theme", "dark"),
      theme_preset: val("set-theme-preset", ""),
      accent_color: val("set-accent", ""),
      ...ownColours(),
      font_scale: val("set-font-scale", "normal"),
      ui_font: val("set-ui-font", ""),
      code_font: val("set-code-font", ""),
      show_thinking_collapsed: chk("set-show-thinking-collapsed", true),
      compact_tool_groups: chk("set-compact-tools", true),
      auto_scroll_chat: chk("set-auto-scroll", true),
      send_on_enter: chk("set-send-enter", true),
      auto_tts_replies: chk("set-auto-tts", false),
      sound_notifications: chk("set-sound-notif", true),
      notification_mode: val("set-notify-mode", "background"),
      appshot_hotkey: val("set-appshot-hotkey", "alt_alt"),
      appshot_destination: val("set-appshot-dest", "automatic"),
      popout_always_on_top: chk("set-popout-ontop", true),

      live_one_click_start: chk("set-live-one-click", true),
      live_backend: val("set-live-backend", "auto"),
      live_model: val("set-live-model", "").trim(),
      live_voice: val("set-live-voice", "Puck"),
      live_vad_profile: val("set-live-vad", "fast"),
      live_barge_in: chk("set-live-barge-in", true),
      live_auto_transcript_to_chat: chk("set-live-transcript", true),
      live_video_fps: Number(val("set-live-fps", "1")) || 1,
      skydive_pointer_ms: parseInt(val("set-sky-pointer", "140"), 10) || 140,
      skydive_instructions: val("set-sky-rules", "").trim(),
      skydive_hotkey: val("set-sky-hotkey", "ctrl+shift+space").trim() || "ctrl+shift+space",
      skydive_keep_focus: chk("set-sky-keep-focus", false),
      skydive_memory: (window.pcAppSettings || {}).skydive_memory || "",

      approval_mode: val("set-approval-mode", "ask"),
      default_reasoning_effort: val("set-effort", "high"),
      max_steps_per_turn: parseInt(val("set-max-steps", "1000"), 10) || 1000,
      system_prompt_append: val("set-system-append", ""),
      share_web_terminal_with_agent: chk("set-share-web-term", true),
      learn_from_chats: chk("set-learn-chats", true),

      browser_jpeg_quality: parseInt(val("set-br-jpeg", "65"), 10) || 65,
      browser_visual_diff_skip: chk("set-br-diff", true),
      browser_smart_wait_settle_ms: parseInt(val("set-br-settle", "220"), 10) || 220,

      video_model: val("set-m-video", "").trim(),
      veo_model: val("set-m-veo", "").trim(),
      image_model: val("set-m-image", "").trim(),
      azure_image_model: val("set-m-az-image", "").trim(),
      music_model: val("set-m-music", "").trim(),
      tts_model: val("set-m-tts", "").trim(),
      azure_tts_model: val("set-m-az-tts", "").trim(),
      tts_voice: val("set-m-tts-voice", "Puck").trim() || "Puck",
      stt_model: val("set-m-stt", "").trim(),
      azure_stt_model: val("set-m-az-stt", "").trim(),
      live_vertex_model: val("set-m-live-v", "").trim(),
      live_gemini_model: val("set-m-live-g", "").trim(),

      terminal_font_size: parseFloat(val("set-term-font", "12.5")) || 12.5,
      terminal_scrollback_kb: parseInt(val("set-term-sb", "64"), 10) || 64,
      terminal_preferred_shell: val("set-term-shell", "").trim(),

      proactive_enabled: chk("set-proactive-enabled", false),
      proactive_interval_secs: parseInt(val("set-proactive-iv", "900"), 10) || 900,
      proactive_daily_token_budget: parseInt(val("set-proactive-budget", "50000"), 10) || 50000,
      auto_sync_models_dev: chk("set-auto-sync-mdev", true),
    };
  }

  async function refreshLiveModelPicker() {
    const picker = $("set-live-model-picker");
    if (!picker) return;
    try {
      const r = await apiFetch("/api/live/config");
      if (!r.ok) return;
      const cfg = await r.json();
      const all = Array.from(new Set([...(cfg.vertex_models || []), ...(cfg.gemini_api_models || []), ...(cfg.openai_models || []), ...(cfg.standard_model ? [cfg.standard_model] : [])]));
      picker.innerHTML = `<option value="" data-i18n="dyn_live_auto_model">${t("dyn_live_auto_model")}</option>` +
        all.map((m) => `<option value="${escapeHtml(m)}">${escapeHtml(m)}</option>`).join("");
      const chosen = $("set-live-model")?.value.trim() || "";
      if (all.includes(chosen)) picker.value = chosen;
      picker.onchange = () => {
        if ($("set-live-model")) $("set-live-model").value = picker.value;
      };
    } catch (_) {}
  }

  async function loadAllSettings() {
    try {
      const r = await apiFetch("/api/settings");
      if (!r.ok) return;
      const d = await r.json();
      const s = d.settings || {};
      populateSettingsForm(s);
      applySettingsLive(s);
      void refreshLiveModelPicker();
      void refreshAllowedApps();
    } catch (_) {}
  }

  // Always-allowed apps (Computer Use): list with remove, and the
  // reset-memory button.
  async function refreshAllowedApps() {
    const box = $("set-sky-apps");
    if (!box) return;
    try {
      const r = await apiFetch("/api/settings/computer-use/apps");
      if (!r.ok) return;
      const d = await r.json();
      const apps = d.apps || [];
      if (!apps.length) {
        box.textContent = t("sky_always_allowed_none");
        return;
      }
      box.innerHTML = apps.map((a) =>
        `<div style="display:flex;align-items:center;gap:8px;margin:4px 0;"><span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">${escapeHtml(a)}</span><button type="button" class="btn secondary" data-sky-remove="${escapeHtml(a)}">${escapeHtml(t("sky_remove"))}</button></div>`
      ).join("");
      box.querySelectorAll("[data-sky-remove]").forEach((b) => {
        b.addEventListener("click", async () => {
          await apiFetch("/api/settings/computer-use/apps", {
            method: "DELETE",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ app_id: b.dataset.skyRemove }),
          });
          void refreshAllowedApps();
        });
      });
    } catch (_) {}
  }
  window.__pcRefreshAllowedApps = refreshAllowedApps;
  $("set-sky-reset-memory")?.addEventListener("click", async () => {
    try {
      await apiFetch("/api/settings/skydive/reset-memory", { method: "POST" });
      if (window.pcAppSettings) window.pcAppSettings.skydive_memory = "";
      const status = $("settings-save-status");
      if (status) status.textContent = "✓ " + t("dyn_saved");
    } catch (_) {}
  });

  async function saveAllSettings(explicitObj) {
    const status = $("settings-save-status");
    if (status) status.textContent = t("dyn_saving");
    try {
      const payload = explicitObj || collectSettingsForm();
      const r = await apiFetch("/api/settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      const d = await r.json();
      if (!r.ok) throw new Error(d.error || `HTTP ${r.status}`);
      populateSettingsForm(d.settings);
      applySettingsLive(d.settings);
      if (status) status.textContent = "✓ " + t("dyn_saved");
      setTimeout(() => { if (status && status.textContent === "✓ " + t("dyn_saved")) status.textContent = ""; }, 2500);
    } catch (e) {
      if (status) status.textContent = t("dyn_error", e.message);
    }
  }

  $("settings-save-btn")?.addEventListener("click", () => void saveAllSettings());
  // Every change saves itself. The browser section stores its own fields.
  let saveTimer = 0;
  $("view-general-settings")?.addEventListener("change", (e) => {
    if (e.target.closest("#pc-browser-settings") || e.target.id === "set-import-file") return;
    clearTimeout(saveTimer);
    saveTimer = setTimeout(() => void saveAllSettings(), 250);
  });
  for (const id of ["set-br-perm-browse", "set-br-perm-download", "set-br-perm-upload", "set-br-ask-download", "set-br-devmode"]) {
    $(id)?.addEventListener("change", () => void saveBrowserSettings());
  }
  $("set-br-download-dir")?.addEventListener("change", () => void saveBrowserSettings());
  $("set-br-download-reset")?.addEventListener("click", () => {
    if ($("set-br-download-dir")) $("set-br-download-dir").value = "";
    void saveBrowserSettings();
  });
  $("set-br-history-search")?.addEventListener("click", () => void searchBrowserHistory());
  $("set-br-clear")?.addEventListener("click", async () => {
    const range = $("set-br-clear-range")?.value || "all";
    const kinds = ["history", "cookies", "cache"].filter((k) => $("set-br-clear-" + k)?.checked);
    if (kinds.includes("history")) {
      await fetch("/api/browser/history/clear", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ range, kinds: ["history"] }),
      });
    }
    const spans = { hour: 3_600_000, day: 86_400_000, week: 604_800_000, month: 2_592_000_000 };
    sendNative({ type: "browser_clear_data", kinds, since_ms: spans[range] ? Date.now() - spans[range] : 0 });
    void searchBrowserHistory();
  });
  $("set-br-jpeg")?.addEventListener("input", () => {
    if ($("set-br-jpeg-val")) $("set-br-jpeg-val").textContent = $("set-br-jpeg").value;
  });
  $("set-term-font")?.addEventListener("input", () => {
    if ($("set-term-font-val")) $("set-term-font-val").textContent = $("set-term-font").value;
  });
  // Live preview of font on dropdown change (theme controls apply and
  // persist in js/themes.js so both pickers stay in sync).
  ["set-font-scale", "set-term-font"].forEach((id) => {
    $(id)?.addEventListener("change", () => applySettingsLive(collectSettingsForm()));
  });

  $("set-sync-mdev-now")?.addEventListener("click", async () => {
    const st = $("settings-save-status");
    if (st) st.textContent = t("dyn_syncing");
    try {
      const r = await apiFetch("/api/providers/sync", { method: "POST" });
      if (st) st.textContent = r.ok ? "✓ " + t("dyn_sync_ok") : t("dyn_sync_fail");
      void refreshLiveModelPicker();
    } catch (e) {
      if (st) st.textContent = t("dyn_error", e.message);
    }
  });
  $("set-export-btn")?.addEventListener("click", () => {
    const data = JSON.stringify(collectSettingsForm(), null, 2);
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([data], { type: "application/json" }));
    a.download = "primecortex-settings.json";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1500);
  });
  $("set-import-btn")?.addEventListener("click", () => $("set-import-file")?.click());
  $("set-import-file")?.addEventListener("change", async (ev) => {
    const f = ev.target.files?.[0];
    if (!f) return;
    try {
      const parsed = JSON.parse(await f.text());
      await saveAllSettings(parsed);
    } catch (e) {
      if ($("settings-save-status")) $("settings-save-status").textContent = t("dyn_invalid_json", e.message);
    }
    ev.target.value = "";
  });
  $("set-reset-btn")?.addEventListener("click", async () => {
    if (!window.confirm(t("dyn_reset_confirm"))) return;
    const r = await apiFetch("/api/settings/reset", { method: "POST" });
    if (r.ok) {
      const d = await r.json();
      populateSettingsForm(d.settings);
      applySettingsLive(d.settings);
      if ($("settings-save-status")) $("settings-save-status").textContent = "✓ " + t("dyn_reset_done");
    }
  });

  void loadAllSettings();
})();

