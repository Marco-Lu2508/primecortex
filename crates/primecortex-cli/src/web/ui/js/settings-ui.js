// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { loadApprovalMode } from "./approval-mode.js";
import { escapeHtml } from "./markdown.js";
import { $, transcript, userPickedTheme } from "./state.js";

// ---------------------------------------------------------------------------
// Central Comprehensive Settings Page (#view-general-settings) + Live Apply
// ---------------------------------------------------------------------------
(function initGeneralSettingsUi() {
  const ACCENT_MAP = {
    amber:   { accent: "#a94f28", hover: "#9a4a24", onAccent: "#ffffff", soft: "rgba(169,79,40,0.14)" },
    emerald: { accent: "#047857", hover: "#065f46", onAccent: "#ffffff", soft: "rgba(4,120,87,0.14)" },
    cobalt:  { accent: "#2563eb", hover: "#1d4ed8", onAccent: "#ffffff", soft: "rgba(37,99,235,0.14)" },
    violet:  { accent: "#6d28d9", hover: "#5b21b6", onAccent: "#ffffff", soft: "rgba(109,40,217,0.14)" },
    rose:    { accent: "#be123c", hover: "#9f1239", onAccent: "#ffffff", soft: "rgba(190,18,60,0.14)" },
  };

  function openSettingsTab(tabName) {
    document.querySelectorAll(".settings-tab-btn").forEach((b) => {
      const on = b.dataset.stab === tabName;
      b.classList.toggle("accent", on);
      b.classList.toggle("secondary", !on);
    });
    document.querySelectorAll(".settings-pane").forEach((p) => {
      p.style.display = p.dataset.spane === tabName ? "flex" : "none";
    });
  }
  window.openSettingsTab = openSettingsTab;

  document.querySelectorAll(".settings-tab-btn").forEach((b) => {
    b.addEventListener("click", () => openSettingsTab(b.dataset.stab));
  });

  function applySettingsLive(s) {
    window.pcAppSettings = s || {};
    const root = document.documentElement;
    // Theme
    const effTheme = s.theme === "system"
      ? (window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark")
      : (s.theme || "dark");
    root.dataset.theme = effTheme;
    // Surface tokens come from css/theme.css via [data-theme]; clear any
    // stale inline surface overrides from older settings so the token
    // layer (and the theme picker in themes.js) governs both modes.
    // A theme the user just picked in the picker wins over this load.
    if (!userPickedTheme) {
      for (const prop of ["--bg", "--bg-2", "--bg-rail", "--text", "--text-2", "--border"]) {
        root.style.removeProperty(prop);
      }
    }
    // Accent color (every option darkened until white text passes AA)
    const ac = ACCENT_MAP[s.accent_color] || ACCENT_MAP.amber;
    root.style.setProperty("--accent", ac.accent);
    root.style.setProperty("--accent-hover", ac.hover);
    root.style.setProperty("--primary", ac.accent);
    root.style.setProperty("--primary-hover", ac.hover);
    root.style.setProperty("--accent-soft", ac.soft);
    root.style.setProperty("--primary-soft", ac.soft);
    root.style.setProperty("--on-accent", ac.onAccent);
    root.style.setProperty("--on-primary", ac.onAccent);
    // Font scale
    const scaleMap = { compact: "13px", normal: "14px", comfortable: "15.5px" };
    root.style.fontSize = scaleMap[s.font_scale] || "14px";
    // Terminal font size
    if ($("term-output") && s.terminal_font_size) {
      $("term-output").style.fontSize = `${s.terminal_font_size}px`;
    }
    // Live call badge preview
    if ($("live-defaults-badge")) {
      const bLabel = s.live_backend === "vertex" ? "Vertex" : (s.live_backend === "gemini_api" ? "Gemini" : "Auto");
      const vLabel = s.live_vad_profile === "calm" ? "Ruhig" : (s.live_vad_profile === "balanced" ? "Ausgewogen" : "Schnell");
      $("live-defaults-badge").textContent = `${bLabel}, ${s.live_voice || "Puck"}, ${vLabel}`;
    }
    // Sync approval mode pill in composer if function exists
    if (typeof loadApprovalMode === "function") void loadApprovalMode();
  }

  function populateSettingsForm(s) {
    const setVal = (id, v) => { if ($(id)) $(id).value = v ?? ""; };
    const setChk = (id, v) => { if ($(id)) $(id).checked = !!v; };

    setVal("set-theme", s.theme || "dark");
    setVal("set-accent", s.accent_color || "amber");
    setVal("set-font-scale", s.font_scale || "normal");
    setChk("set-show-thinking-collapsed", s.show_thinking_collapsed !== false);
    setChk("set-compact-tools", s.compact_tool_groups !== false);
    setChk("set-auto-scroll", s.auto_scroll_chat !== false);
    setChk("set-send-enter", s.send_on_enter !== false);
    setChk("set-auto-tts", !!s.auto_tts_replies);
    setChk("set-sound-notif", s.sound_notifications !== false);

    setChk("set-live-one-click", s.live_one_click_start !== false);
    setVal("set-live-backend", s.live_backend || "auto");
    setVal("set-live-model", s.live_model || "");
    setVal("set-live-voice", s.live_voice || "Puck");
    setVal("set-live-vad", s.live_vad_profile || "fast");
    setVal("set-live-fps", String(s.live_video_fps || 1));
    setChk("set-live-barge-in", s.live_barge_in !== false);
    setChk("set-live-transcript", s.live_auto_transcript_to_chat !== false);

    setVal("set-approval-mode", s.approval_mode || "ask");
    setVal("set-effort", s.default_reasoning_effort || "high");
    setVal("set-max-steps", String(s.max_steps_per_turn || 1000));
    setVal("set-system-append", s.system_prompt_append || "");
    setChk("set-share-web-term", s.share_web_terminal_with_agent !== false);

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

    setVal("set-term-font", String(s.terminal_font_size || 12.5));
    if ($("set-term-font-val")) $("set-term-font-val").textContent = String(s.terminal_font_size || 12.5);
    setVal("set-term-sb", String(s.terminal_scrollback_kb || 64));
    setVal("set-term-shell", s.terminal_preferred_shell || "");

    setChk("set-proactive-enabled", !!s.proactive_enabled);
    setVal("set-proactive-iv", String(s.proactive_interval_secs || 900));
    setVal("set-proactive-budget", String(s.proactive_daily_token_budget || 50000));
    setChk("set-auto-sync-mdev", s.auto_sync_models_dev !== false);
  }

  function collectSettingsForm() {
    const val = (id, fb = "") => ($(id) ? $(id).value : fb);
    const chk = (id, fb = false) => ($(id) ? !!$(id).checked : fb);
    return {
      theme: val("set-theme", "dark"),
      accent_color: val("set-accent", "amber"),
      font_scale: val("set-font-scale", "normal"),
      show_thinking_collapsed: chk("set-show-thinking-collapsed", true),
      compact_tool_groups: chk("set-compact-tools", true),
      auto_scroll_chat: chk("set-auto-scroll", true),
      send_on_enter: chk("set-send-enter", true),
      auto_tts_replies: chk("set-auto-tts", false),
      sound_notifications: chk("set-sound-notif", true),

      live_one_click_start: chk("set-live-one-click", true),
      live_backend: val("set-live-backend", "auto"),
      live_model: val("set-live-model", "").trim(),
      live_voice: val("set-live-voice", "Puck"),
      live_vad_profile: val("set-live-vad", "fast"),
      live_barge_in: chk("set-live-barge-in", true),
      live_auto_transcript_to_chat: chk("set-live-transcript", true),
      live_video_fps: Number(val("set-live-fps", "1")) || 1,

      approval_mode: val("set-approval-mode", "ask"),
      default_reasoning_effort: val("set-effort", "high"),
      max_steps_per_turn: parseInt(val("set-max-steps", "1000"), 10) || 1000,
      system_prompt_append: val("set-system-append", ""),
      share_web_terminal_with_agent: chk("set-share-web-term", true),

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
      const all = Array.from(new Set([...(cfg.vertex_models || []), ...(cfg.gemini_api_models || [])]));
      picker.innerHTML = `<option value="">Automatisch (neuestes dynamisches Live-Modell)</option>` +
        all.map((m) => `<option value="${escapeHtml(m)}">${escapeHtml(m)}</option>`).join("");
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
    } catch (_) {}
  }

  async function saveAllSettings(explicitObj) {
    const status = $("settings-save-status");
    if (status) status.textContent = "Speichere…";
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
      if (status) status.textContent = "✓ Gespeichert";
      setTimeout(() => { if (status && status.textContent === "✓ Gespeichert") status.textContent = ""; }, 2500);
    } catch (e) {
      if (status) status.textContent = `Fehler: ${e.message}`;
    }
  }

  $("settings-save-btn")?.addEventListener("click", () => void saveAllSettings());
  $("set-br-jpeg")?.addEventListener("input", () => {
    if ($("set-br-jpeg-val")) $("set-br-jpeg-val").textContent = $("set-br-jpeg").value;
  });
  $("set-term-font")?.addEventListener("input", () => {
    if ($("set-term-font-val")) $("set-term-font-val").textContent = $("set-term-font").value;
  });
  // Live preview of theme/accent/font immediately on dropdown change
  ["set-theme", "set-accent", "set-font-scale", "set-term-font"].forEach((id) => {
    $(id)?.addEventListener("change", () => applySettingsLive(collectSettingsForm()));
  });

  $("set-sync-mdev-now")?.addEventListener("click", async () => {
    const st = $("settings-save-status");
    if (st) st.textContent = "Synchronisiere models.dev…";
    try {
      const r = await apiFetch("/api/providers/sync", { method: "POST" });
      if (st) st.textContent = r.ok ? "✓ models.dev aktualisiert" : "Sync fehlgeschlagen";
      void refreshLiveModelPicker();
    } catch (e) {
      if (st) st.textContent = `Fehler: ${e.message}`;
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
      if ($("settings-save-status")) $("settings-save-status").textContent = `Ungültige JSON-Datei: ${e.message}`;
    }
    ev.target.value = "";
  });
  $("set-reset-btn")?.addEventListener("click", async () => {
    if (!window.confirm("Alle Einstellungen wirklich auf Werkseinstellungen zurücksetzen?")) return;
    const r = await apiFetch("/api/settings/reset", { method: "POST" });
    if (r.ok) {
      const d = await r.json();
      populateSettingsForm(d.settings);
      applySettingsLive(d.settings);
      if ($("settings-save-status")) $("settings-save-status").textContent = "✓ Zurückgesetzt";
    }
  });

  void loadAllSettings();
})();

