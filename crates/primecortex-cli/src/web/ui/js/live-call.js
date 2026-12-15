// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { $, currentId, transcript } from "./state.js";

// ---- Gemini Live API Full-Duplex Audio/Video Call (AudioWorklet PCM16 16k In / 24k Out + Barge-In) ----
(function initGeminiLiveCallUi() {
  const callBtn = $("live-call-btn");
  const panel = $("live-call-panel");
  if (!callBtn || !panel) return;
  let liveWs = null;
  let audioCtx = null;
  let micStream = null;
  let videoStream = null;
  let videoTimer = null;
  let micMuted = false;
  let activeSources = [];
  let nextPlayTime = 0;

  const setStatus = (text, color) => {
    const t = $("live-status-text");
    const d = $("live-status-dot");
    if (t) t.textContent = text;
    if (d) d.style.background = color || "var(--text-3)";
  };
  const appendLiveLine = (who, text) => {
    const box = $("live-transcript-box");
    if (!box || !text) return;
    const row = document.createElement("div");
    row.innerHTML = `<strong>${escapeHtml(who)}:</strong> ${escapeHtml(text)}`;
    box.appendChild(row);
    box.scrollTop = box.scrollHeight;
  };
  const flushPlaybackBargeIn = () => {
    for (const src of activeSources) {
      try { src.stop(); } catch (_) {}
    }
    activeSources = [];
    if (audioCtx) nextPlayTime = audioCtx.currentTime;
  };
  const playPcm24kB64 = (b64) => {
    if (!audioCtx || !b64) return;
    try {
      const bin = atob(b64);
      const len = Math.floor(bin.length / 2);
      if (!len) return;
      const buf = audioCtx.createBuffer(1, len, 24000);
      const ch = buf.getChannelData(0);
      for (let i = 0; i < len; i++) {
        const lo = bin.charCodeAt(i * 2);
        const hi = bin.charCodeAt(i * 2 + 1);
        let s = (hi << 8) | lo;
        if (s >= 0x8000) s -= 0x10000;
        ch[i] = s / 32768;
      }
      const src = audioCtx.createBufferSource();
      src.buffer = buf;
      src.connect(audioCtx.destination);
      const now = audioCtx.currentTime;
      if (nextPlayTime < now) nextPlayTime = now + 0.02;
      src.start(nextPlayTime);
      nextPlayTime += buf.duration;
      activeSources.push(src);
      src.onended = () => {
        activeSources = activeSources.filter((x) => x !== src);
      };
    } catch (_) {}
  };
  const stopVideoShare = () => {
    if (videoTimer) { clearInterval(videoTimer); videoTimer = null; }
    if (videoStream) {
      videoStream.getTracks().forEach((t) => t.stop());
      videoStream = null;
    }
    if ($("live-video-preview-wrap")) $("live-video-preview-wrap").style.display = "none";
  };
  const stopLiveCall = () => {
    stopVideoShare();
    flushPlaybackBargeIn();
    if (liveWs) {
      try { liveWs.send(JSON.stringify({ type: "stop" })); } catch (_) {}
      try { liveWs.close(); } catch (_) {}
      liveWs = null;
    }
    if (micStream) {
      micStream.getTracks().forEach((t) => t.stop());
      micStream = null;
    }
    if (audioCtx) {
      try { audioCtx.close(); } catch (_) {}
      audioCtx = null;
    }
    micMuted = false;
    if ($("live-start-btn")) $("live-start-btn").style.display = "";
    if ($("live-mute-btn")) $("live-mute-btn").style.display = "none";
    if ($("live-cam-btn")) $("live-cam-btn").style.display = "none";
    if ($("live-screen-btn")) $("live-screen-btn").style.display = "none";
    if ($("live-hangup-btn")) $("live-hangup-btn").style.display = "none";
    setStatus("Beendet", "var(--text-3)");
  };

  const startVideoStream = async (useScreen) => {
    stopVideoShare();
    if (!liveWs || liveWs.readyState !== 1) return;
    try {
      videoStream = useScreen
        ? await navigator.mediaDevices.getDisplayMedia({ video: { width: 1024, height: 640 } })
        : await navigator.mediaDevices.getUserMedia({ video: { width: 640, height: 480 } });
      const vid = $("live-video-preview");
      if (vid) {
        vid.srcObject = videoStream;
        $("live-video-preview-wrap").style.display = "block";
      }
      const canvas = document.createElement("canvas");
      const ctx2d = canvas.getContext("2d");
      const fps = Math.max(0.2, Math.min(5, Number((window.pcAppSettings || {}).live_video_fps) || 1));
      const intervalMs = Math.round(1000 / fps);
      videoTimer = setInterval(() => {
        if (!liveWs || liveWs.readyState !== 1 || !vid || vid.videoWidth === 0) return;
        canvas.width = Math.min(vid.videoWidth, 768);
        canvas.height = Math.round((vid.videoHeight / vid.videoWidth) * canvas.width);
        ctx2d.drawImage(vid, 0, 0, canvas.width, canvas.height);
        const b64 = canvas.toDataURL("image/jpeg", 0.65).split(",")[1];
        if (b64) liveWs.send(JSON.stringify({ type: "video", data: b64 }));
      }, intervalMs);
    } catch (e) {
      appendLiveLine("System", "Video nicht verfügbar: " + e.message);
    }
  };

  let cachedLiveServerCfg = null;
  const ensureLiveServerCfg = async () => {
    try {
      const r = await apiFetch("/api/live/config");
      if (r.ok) cachedLiveServerCfg = await r.json();
    } catch (_) {}
    return cachedLiveServerCfg || {};
  };

  const resolveEffectiveLiveParams = async () => {
    const s = window.pcAppSettings || {};
    const srv = await ensureLiveServerCfg();
    const backend = (!s.live_backend || s.live_backend === "auto")
      ? (srv.default_backend || "vertex")
      : s.live_backend;
    const dynList = backend === "vertex" ? (srv.vertex_models || []) : (srv.gemini_api_models || []);
    const model = (s.live_model && s.live_model.trim())
      ? s.live_model.trim()
      : (dynList[0] || "gemini-live-2.5-flash-native-audio");
    const voice = s.live_voice || "Puck";
    const vadMap = {
      fast: ["high", "high", 450, "Schnell"],
      balanced: ["high", "high", 650, "Ausgewogen"],
      calm: ["low", "low", 800, "Ruhig"],
    };
    const [vadStart, vadEnd, sil, vadLabel] = vadMap[s.live_vad_profile || "fast"] || vadMap.fast;
    if ($("live-defaults-badge")) {
      $("live-defaults-badge").textContent = `${backend === "vertex" ? "Vertex" : "Gemini"} · ${voice} · ${vadLabel}`;
    }
    return { backend, model, voice, vadStart, vadEnd, sil };
  };

  const launchLiveCallNow = async () => {
    stopLiveCall();
    setStatus("Verbinde…", "#eab308");
    try {
      const params = await resolveEffectiveLiveParams();
      const tr = await apiFetch("/api/live/ticket", { method: "POST" });
      const td = tr.ok ? await tr.json() : {};
      const proto = location.protocol === "https:" ? "wss:" : "ws:";
      const qs = new URLSearchParams();
      if (td.ticket) qs.set("ticket", td.ticket);
      if (currentId) qs.set("session_id", currentId);
      liveWs = new WebSocket(`${proto}//${location.host}/api/live/ws?${qs.toString()}`);

      audioCtx = new (window.AudioContext || window.webkitAudioContext)({ sampleRate: 24000 });
      micStream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true } });

      // Inline AudioWorklet processor downsampling mic Float32 -> 16 kHz PCM16 Mono
      const workletCode = `
        class Pcm16Downsampler extends AudioWorkletProcessor {
          constructor() { super(); this._buf = []; }
          process(inputs) {
            const inp = inputs[0]?.[0];
            if (!inp) return true;
            const ratio = sampleRate / 16000;
            for (let i = 0; i < inp.length; i += ratio) {
              const s = Math.max(-1, Math.min(1, inp[Math.floor(i)] || 0));
              this._buf.push(s < 0 ? s * 0x8000 : s * 0x7fff);
            }
            if (this._buf.length >= 1600) {
              const pcm = new Int16Array(this._buf.splice(0, 1600));
              this.port.postMessage(pcm.buffer, [pcm.buffer]);
            }
            return true;
          }
        }
        registerProcessor("pcm16-downsampler", Pcm16Downsampler);
      `;
      const blobUrl = URL.createObjectURL(new Blob([workletCode], { type: "application/javascript" }));
      await audioCtx.audioWorklet.addModule(blobUrl);
      URL.revokeObjectURL(blobUrl);
      const srcNode = audioCtx.createMediaStreamSource(micStream);
      const workletNode = new AudioWorkletNode(audioCtx, "pcm16-downsampler");
      workletNode.port.onmessage = (ev) => {
        if (micMuted || !liveWs || liveWs.readyState !== 1) return;
        const u8 = new Uint8Array(ev.data);
        let bin = "";
        for (let i = 0; i < u8.length; i++) bin += String.fromCharCode(u8[i]);
        liveWs.send(JSON.stringify({ type: "audio", data: btoa(bin) }));
      };
      srcNode.connect(workletNode);

      liveWs.onopen = () => {
        liveWs.send(JSON.stringify({
          type: "start",
          backend: params.backend,
          model: params.model,
          voice: params.voice,
          vad_start: params.vadStart,
          vad_end: params.vadEnd,
          silence_ms: params.sil,
          session_id: currentId || null,
        }));
      };
      liveWs.onmessage = (ev) => {
        let msg;
        try { msg = JSON.parse(ev.data); } catch (_) { return; }
        if (msg.type === "ready") {
          setStatus(`Aktiv (${msg.model} · ${msg.voice})`, "#22c55e");
          $("live-start-btn").style.display = "none";
          $("live-mute-btn").style.display = "";
          $("live-cam-btn").style.display = "";
          $("live-screen-btn").style.display = "";
          $("live-hangup-btn").style.display = "";
        } else if (msg.type === "audio") {
          playPcm24kB64(msg.data);
        } else if (msg.type === "interrupted") {
          flushPlaybackBargeIn();
        } else if (msg.type === "input_transcript") {
          appendLiveLine("Du", msg.text);
        } else if (msg.type === "output_transcript") {
          appendLiveLine("PrimeCortex", msg.text);
        } else if (msg.type === "task_status") {
          appendLiveLine(`Agent-Task ${msg.task_id} (${msg.status})`, msg.summary || msg.goal);
        } else if (msg.type === "error") {
          setStatus("Fehler: " + msg.message, "#ef4444");
          appendLiveLine("Fehler", msg.message);
        }
      };
      liveWs.onclose = () => {
        setStatus("Verbindung getrennt", "var(--text-3)");
      };
    } catch (e) {
      setStatus("Fehler: " + e.message, "#ef4444");
      stopLiveCall();
    }
  };

  callBtn.addEventListener("click", async () => {
    if (liveWs && liveWs.readyState <= 1) {
      panel.style.display = panel.style.display === "none" ? "block" : "none";
      return;
    }
    const show = panel.style.display === "none";
    panel.style.display = show ? "block" : "none";
    if (show) {
      await resolveEffectiveLiveParams();
      const oneClick = (window.pcAppSettings || {}).live_one_click_start !== false;
      if (oneClick) {
        void launchLiveCallNow();
      }
    }
  });
  $("live-start-btn")?.addEventListener("click", () => void launchLiveCallNow());
  $("live-open-settings-btn")?.addEventListener("click", () => {
    if (typeof activateView === "function") activateView("general-settings");
    if (typeof window.openSettingsTab === "function") window.openSettingsTab("live");
  });
  $("live-close-panel-btn")?.addEventListener("click", () => {
    stopLiveCall();
    panel.style.display = "none";
  });
  $("live-hangup-btn")?.addEventListener("click", stopLiveCall);
  $("live-mute-btn")?.addEventListener("click", () => {
    micMuted = !micMuted;
    $("live-mute-btn").textContent = micMuted ? "Stumm (an)" : "Stumm";
  });
  $("live-cam-btn")?.addEventListener("click", () => void startVideoStream(false));
  $("live-screen-btn")?.addEventListener("click", () => void startVideoStream(true));
})();

