// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { pollBackground } from "./audit.js";
import { MIC_SVG, STOP_SVG } from "./core-head.js";
import { autoSizePrompt } from "./inspector.js";
import { addMsg } from "./markdown.js";
import { loadMentions } from "./mentions.js";
import { loadModelsHeader, loadSessions } from "./sessions.js";
import { t } from "./i18n.js";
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
    micBtn.title = t("dyn_dict_unavailable_secure");
    return;
  }
  if (!SpeechRecognitionCtor) {
    micBtn.disabled = true;
    micBtn.title = t("dyn_dict_unavailable_api");
    return;
  }
  setMicIdle(t("dyn_dictate_idle"));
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
  rec.onerror = (ev) => { addMsg("system", t("dyn_dict_error", ev.error || "unknown")); setMicIdle(t("dyn_dictate_idle")); };
  rec.onend = () => { if (dictation === rec) dictation = null; setMicIdle(t("dyn_dictate_idle")); };
  dictation = rec; dictating = true; micBtn.classList.add("recording"); micBtn.innerHTML = STOP_SVG; micBtn.title = t("dyn_recording_title");
  try { rec.start(); } catch (e) { dictation = null; setMicIdle(t("dyn_dictate_idle")); }
}

micBtn.addEventListener("click", () => {
  if (micBtn.disabled) return;
  if (dictating && dictation) { dictation.stop(); setMicIdle(t("dyn_dictate_idle")); return; }
  startDictation();
});

$("refresh-all").addEventListener("click", () => { loadSessions(); loadModelsHeader(); loadMentions(); pollBackground(); });

export { SpeechRecognitionCtor, dictation, initDictation, micBtn, setMicIdle, startDictation };
