// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { pollBackground } from "./audit.js";
import { MIC_SVG, STOP_SVG } from "./core-head.js";
import { autoSizePrompt } from "./inspector.js";
import { addMsg } from "./markdown.js";
import { loadMentions } from "./mentions.js";
import { loadModelsHeader, loadSessions } from "./sessions.js";
import { $, promptEl } from "./state.js";

// --- Voice dictation (Web Speech API, feature-detected) ---
const micBtn = $("mic");
const SpeechRecognitionCtor =
  window.SpeechRecognition || window.webkitSpeechRecognition || null;
let dictation = null; let dictating = false;

function setMicIdle(title) {
  dictating = false; micBtn.classList.remove("recording"); micBtn.innerHTML = MIC_SVG; micBtn.disabled = false; micBtn.title = title;
}

function initDictation() {
  if (!window.isSecureContext) {
    micBtn.disabled = true;
    micBtn.title = "Dictation unavailable: needs a secure context — open this page via localhost or HTTPS (put a reverse proxy with TLS in front of the binary; the binary itself serves plain HTTP)";
    return;
  }
  if (!SpeechRecognitionCtor) {
    micBtn.disabled = true;
    micBtn.title = "Dictation unavailable: this browser has no Web Speech API (SpeechRecognition). Try a Chromium-based browser.";
    return;
  }
  setMicIdle("Dictate into the composer (Web Speech API)");
}

function startDictation() {
  const rec = new SpeechRecognitionCtor();
  rec.continuous = false; rec.interimResults = false; rec.lang = document.documentElement.lang || "en";
  rec.onresult = (ev) => {
    let finalText = "";
    for (let i = 0; i < ev.results.length; i++) { const r = ev.results[i]; if (r.isFinal) finalText += r[0].transcript; }
    finalText = finalText.trim();
    if (finalText) {
      const sep = promptEl.value && !promptEl.value.endsWith(" ") ? " " : "";
      promptEl.value += sep + finalText; autoSizePrompt(); promptEl.focus();
    }
  };
  rec.onerror = (ev) => { addMsg("system", "Dictation error: " + (ev.error || "unknown")); setMicIdle("Dictate into the composer (Web Speech API)"); };
  rec.onend = () => { if (dictation === rec) dictation = null; setMicIdle("Dictate into the composer (Web Speech API)"); };
  dictation = rec; dictating = true; micBtn.classList.add("recording"); micBtn.innerHTML = STOP_SVG; micBtn.title = "Recording — click to stop dictation";
  try { rec.start(); } catch (e) { dictation = null; setMicIdle("Dictate into the composer (Web Speech API)"); }
}

micBtn.addEventListener("click", () => {
  if (micBtn.disabled) return;
  if (dictating && dictation) { dictation.stop(); setMicIdle("Dictate into the composer (Web Speech API)"); return; }
  startDictation();
});

$("refresh-all").addEventListener("click", () => { loadSessions(); loadModelsHeader(); loadMentions(); pollBackground(); });

export { SpeechRecognitionCtor, dictation, initDictation, micBtn, setMicIdle, startDictation };
