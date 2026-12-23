// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch, ticketedWsUrl } from "./api.js";
import { askApproval } from "./approvals.js";
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { nativeBrowser, sendNative } from "./native-browser.js";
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
  // Desktop control ("Skydive"): off, or the state shown in the bar.
  let control = "off";
  let spoken = "";
  // A pending gate question (app permission or review) in the bar.
  let question = null;

  const setControl = (state, text = "") => {
    if (state === "off" && control === "off" && !question) return;
    control = state;
    const active = state !== "off" && state !== "error";
    $("skydive-btn")?.classList.toggle("active", active);
    if ($("live-control-row")) $("live-control-row").style.display = active ? "flex" : "none";
    if ($("live-control-state")) $("live-control-state").textContent = active ? t(`dyn_sky_${state}`) : "";
    if ($("live-control-toggle")) $("live-control-toggle").textContent = t(state === "stopped" ? "dyn_sky_resume" : "dyn_sky_stop");
    const s = window.pcAppSettings || {};
    sendNative({
      type: "skydive_state", state, text, muted: micMuted,
      listening: !micMuted && control !== "off",
      keep_focus: Boolean(s.skydive_keep_focus),
      label: active ? t(`dyn_sky_${state}`) : "",
      question: question ? {
        id: question.id, kind: question.kind, app: question.app,
        app_id: question.app_id, sensitive: question.sensitive,
        description: question.description, seconds: question.seconds,
      } : null,
      titles: {
        placeholder: t("dyn_sky_placeholder"), mute: t("stumm"), unmute: t("dyn_sky_unmute"),
        stop: t("dyn_sky_stop"), resume: t("dyn_sky_resume"), end: t("dyn_sky_end"),
        ask_app: t("dyn_sky_ask_app"), ask_app_hint: t("dyn_sky_ask_app_hint"),
        always: t("dyn_sky_always"), allow: t("dyn_sky_allow"),
        cancel: t("dyn_sky_cancel"), continue: t("dyn_sky_continue"),
        sens_send: t("dyn_sky_sens_send"), sens_delete: t("dyn_sky_sens_delete"),
        sens_buy: t("dyn_sky_sens_buy"), sens_security: t("dyn_sky_sens_security"),
      },
    });
    if (!active) { control = "off"; question = null; }
  };
  // A gate question from the server: show it in the bar (the main
  // window may be minimized) and answer back over the live socket.
  const onQuestion = (msg) => {
    question = msg;
    window.__pcLastQuestion = question;
    if (control !== "off") setControl(control, spoken);
  };
  const answerQuestion = (approved, always) => {
    if (!question) return;
    const id = question.id;
    question = null;
    window.__pcLastQuestion = null;
    sendLive({ type: "gate_answer", id, approved, always: Boolean(always) });
    if (control !== "off") setControl(control, spoken);
  };
  const sendLive = (msg) => {
    if (liveWs && liveWs.readyState === 1) liveWs.send(JSON.stringify(msg));
  };
  const toggleMute = () => {
    micMuted = !micMuted;
    $("live-mute-btn").textContent = micMuted ? t("dyn_muted_on") : t("stumm");
    // Unmuting without a stream retries the microphone, so typing
    // and talking can switch in the same call.
    if (!micMuted && !micStream && liveWs && liveWs.readyState === 1) {
      navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true } })
        .then(async (stream) => {
          micStream = stream;
          if (!audioCtx) return;
          await audioCtx.audioWorklet.addModule("/ui/js/pcm-worklet.js");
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
        })
        .catch(() => { micMuted = true; });
    }
    if (control !== "off") setControl(control);
  };
  const sendLiveText = (text) => {
    if (!text) return;
    appendLiveLine(t("dyn_you"), text);
    sendLive({ type: "text", text });
  };

  const setStatus = (text, color) => {
    const t = $("live-status-text");
    const d = $("live-status-dot");
    if (t) t.textContent = text;
    if (d) d.style.background = color || "var(--text-3)";
  };
  // Speech arrives in fragments: `open` keeps adding to the same line.
  let openLine = null;
  const appendLiveLine = (who, text, open = false) => {
    const box = $("live-transcript-box");
    if (!box || !text) return;
    if (open && openLine) {
      openLine.append(text);
    } else {
      const row = document.createElement("div");
      row.innerHTML = `<strong>${escapeHtml(who)}:</strong> ${escapeHtml(text)}`;
      box.appendChild(row);
      openLine = open ? row : null;
    }
    box.scrollTop = box.scrollHeight;
  };
  // Chat models answer with text; read it aloud sentence by sentence.
  const synth = window.speechSynthesis;
  let speakReplies = false;
  let unspoken = "";
  const speak = (delta, done = false) => {
    if (!speakReplies || !synth) return;
    unspoken += delta;
    const end = done ? unspoken.length : Math.max(...[". ", "! ", "? ", "\n"].map((e) => unspoken.lastIndexOf(e))) + 1;
    const say = unspoken.slice(0, end).trim();
    if (!say) return;
    unspoken = unspoken.slice(end);
    const u = new SpeechSynthesisUtterance(say);
    u.lang = document.documentElement.lang || navigator.language;
    synth.speak(u);
  };
  const stopSpeaking = () => {
    unspoken = "";
    synth?.cancel();
  };
  const flushPlaybackBargeIn = () => {
    for (const src of activeSources) {
      try { src.stop(); } catch (_) {}
    }
    activeSources = [];
    stopSpeaking();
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
    setControl("off");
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
    speakReplies = false;
    if ($("live-start-btn")) $("live-start-btn").style.display = "";
    if ($("live-mute-btn")) $("live-mute-btn").style.display = "none";
    if ($("live-cam-btn")) $("live-cam-btn").style.display = "none";
    if ($("live-screen-btn")) $("live-screen-btn").style.display = "none";
    if ($("live-hangup-btn")) $("live-hangup-btn").style.display = "none";
    if ($("live-text-input")) $("live-text-input").style.display = "none";
    setStatus(t("dyn_live_ended"), "var(--text-3)");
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
      appendLiveLine("System", t("dyn_video_unavailable", e.message));
    }
  };

  const resolveEffectiveLiveParams = async () => {
    const s = window.pcAppSettings || {};
    // The server picks the best connected model for "auto" and falls
    // back when it does not work.
    const backend = s.live_backend || "auto";
    const model = (s.live_model || "").trim();
    const voice = s.live_voice || "Puck";
    const vadMap = {
      fast: ["high", "high", 450, "dyn_vad_fast"],
      balanced: ["high", "high", 650, "dyn_vad_balanced"],
      calm: ["low", "low", 800, "dyn_vad_calm"],
    };
    const [vadStart, vadEnd, sil, vadLabel] = vadMap[s.live_vad_profile || "fast"] || vadMap.fast;
    if ($("live-defaults-badge")) {
      $("live-defaults-badge").textContent = `${t(`dyn_live_backend_${backend}`)}, ${voice}, ${t(vadLabel)}`;
    }
    return { backend, model, voice, vadStart, vadEnd, sil };
  };

  const launchLiveCallNow = async (skydive = false, task = "") => {
    stopLiveCall();
    spoken = "";
    if (skydive) setControl("connecting");
    setStatus(t("dyn_live_connecting"), "#eab308");
    try {
      const params = await resolveEffectiveLiveParams();
      // Fresh single-use live ticket per connect (api.js helper,
      // via POST /api/live/ticket).
      const wsUrl = await ticketedWsUrl("live", "/api/live/ws");
      const socket = new WebSocket(
        currentId ? `${wsUrl}&session_id=${encodeURIComponent(currentId)}` : wsUrl,
      );

      liveWs = socket;
      audioCtx = new (window.AudioContext || window.webkitAudioContext)({ sampleRate: 24000 });
      void audioCtx.resume().catch(() => {}); // Started by the agent, not by a click.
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
          skydive,
        }));
      };
      liveWs.onmessage = (ev) => {
        let msg;
        try { msg = JSON.parse(ev.data); } catch (_) { return; }
        if (msg.type === "ready") {
          speakReplies = Boolean(msg.speak);
          setStatus(t("dyn_live_active", msg.model, msg.voice || t("dyn_live_system_voice")), "#22c55e");
          $("live-start-btn").style.display = "none";
          $("live-mute-btn").style.display = "";
          $("live-cam-btn").style.display = "";
          $("live-screen-btn").style.display = "";
          $("live-hangup-btn").style.display = "";
          if ($("live-text-input")) $("live-text-input").style.display = "";
          if (skydive) setControl("watching");
          // After the first picture, so the model knows what it acts on.
          if (task) setTimeout(() => { if (liveWs === socket) sendLiveText(task); }, 1000);
        } else if (msg.type === "audio") {
          playPcm24kB64(msg.data);
        } else if (msg.type === "interrupted") {
          flushPlaybackBargeIn();
        } else if (msg.type === "input_transcript") {
          appendLiveLine(t("dyn_you"), msg.text);
        } else if (msg.type === "output_transcript" || msg.type === "text") {
          appendLiveLine("PrimeCortex", msg.text, true);
          if (msg.type === "text") speak(msg.text);
          spoken = (spoken + msg.text).slice(-160);
          if (control !== "off") setControl(control, spoken);
        } else if (msg.type === "turn_complete") {
          speak("", true);
          openLine = null;
          spoken = "";
        } else if (msg.type === "notice") {
          appendLiveLine(t("dyn_live_notice"), msg.message);
        } else if (msg.type === "control_question") {
          onQuestion(msg);
        } else if (msg.type === "control") {
          setControl(msg.state, spoken);
        } else if (msg.type === "task_status") {
          appendLiveLine(t("dyn_agent_task", msg.task_id, msg.status), msg.summary || msg.goal);
        } else if (msg.type === "approval") {
          panel.style.display = "block";
          sendNative({ type: "focus_app" });
          void askApproval(msg, $("live-transcript-box"), msg.session_id);
        } else if (msg.type === "error") {
          if (control !== "off") setControl("error");
          setStatus(t("dyn_error", msg.message), "#ef4444");
          appendLiveLine(t("dyn_error_word"), msg.message);
        }
      };
      liveWs.onclose = () => {
        if (liveWs !== socket) return; // Replaced or ended by the user.
        setControl("off");
        setStatus(t("dyn_disconnected"), "var(--text-3)");
      };
      try {
        // Voice is optional: a call can start by typing alone, and
        // the microphone can join (or leave) mid-call via mute.
        micStream = await navigator.mediaDevices.getUserMedia({ audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true } });

        // AudioWorklet processor (pcm16-downsampler) downsamples mic
        // Float32 -> 16 kHz PCM16 Mono; served as a same-origin asset so
        // script-src 'self' suffices (no blob: script source needed).
        await audioCtx.audioWorklet.addModule("/ui/js/pcm-worklet.js");
        const srcNode = audioCtx.createMediaStreamSource(micStream);
        const workletNode = new AudioWorkletNode(audioCtx, "pcm16-downsampler");
        workletNode.port.onmessage = (ev) => {
          // The system voice is not covered by echo cancellation.
          if (micMuted || (speakReplies && synth?.speaking) || !liveWs || liveWs.readyState !== 1) return;
          const u8 = new Uint8Array(ev.data);
          let bin = "";
          for (let i = 0; i < u8.length; i++) bin += String.fromCharCode(u8[i]);
          liveWs.send(JSON.stringify({ type: "audio", data: btoa(bin) }));
        };
        srcNode.connect(workletNode);
      } catch (e) {
        // No microphone (denied, missing, or no permission yet):
        // the call continues by typing; unmuting retries the mic.
        micMuted = true;
        appendLiveLine("System", t("dyn_sky_no_mic", e.message));
        if (control !== "off") setControl(control, spoken);
      }
    } catch (e) {
      if (control !== "off") setControl("error");
      stopLiveCall();
      setStatus(t("dyn_error", e.message), "#ef4444");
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
  $("live-mute-btn")?.addEventListener("click", toggleMute);
  $("live-text-input")?.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter") return;
    ev.preventDefault();
    sendLiveText(ev.target.value.trim());
    ev.target.value = "";
  });

  // Test-only hook (set by the desktop e2e driver): approve reviews
  // automatically so sequences that save their text can finish.
  // The dedicated C3 check cancels one on purpose instead.
  const autoAnswer = setInterval(() => {
    if (window.__pcAutoApproveReviews && question && question.kind === "review") {
      answerQuestion(true, false);
    }
  }, 400);

  // Desktop control exists only inside the Windows app.
  const skydiveCommand = (cmd) => {
    const off = control === "off";
    if (cmd.action === "toggle" && !off) stopLiveCall();
    else if (off && (cmd.action === "toggle" || cmd.action === "start")) {
      panel.style.display = "block";
      void launchLiveCallNow(true, String(cmd.text || "").trim());
    } else if (cmd.action === "start") {
      if (control === "stopped") sendLive({ type: "control", action: "resume" });
      sendLiveText(String(cmd.text || "").trim());
    } else if (off) return;
    else if (cmd.action === "text") sendLiveText(String(cmd.text || "").trim());
    else if (cmd.action === "answer") answerQuestion(Boolean(cmd.approved), Boolean(cmd.always));
    else if (cmd.action === "stop" || cmd.action === "resume") sendLive({ type: "control", action: cmd.action });
    else if (cmd.action === "mute") toggleMute();
    else if (cmd.action === "end") stopLiveCall();
  };
  if (nativeBrowser) {
    window.__pcSkydive = skydiveCommand;
    if ($("skydive-btn")) $("skydive-btn").style.display = "";
    $("skydive-btn")?.addEventListener("click", () => skydiveCommand({ action: "toggle" }));
    $("live-control-toggle")?.addEventListener("click", () => skydiveCommand({ action: control === "stopped" ? "resume" : "stop" }));
  }
  $("live-cam-btn")?.addEventListener("click", () => void startVideoStream(false));
  $("live-screen-btn")?.addEventListener("click", () => void startVideoStream(true));
})();

