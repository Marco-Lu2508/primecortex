// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { connectSplitBrowserWs } from "./split-browser-b.js";
import { openSplitPane } from "./split-pane.js";
import { $, activeSplitTab, currentLang, setSplitBannerHideTimer, setSplitBrowserId, setSplitCursorHideTimer, setSplitNaturalH, setSplitNaturalW, setSplitResizeDebounce, setSplitWsAutoRetryTimer, splitBannerHideTimer, splitBrowserId, splitBrowserWs, splitCursorHideTimer, splitNaturalH, splitNaturalW, splitResizeDebounce, splitWsAutoRetryTimer } from "./state.js";

// Animated Agent Mouse Cursor inside Shared Browser
function activeSplitBrowserSurface() {
  const cv = $("split-browser-canvas");
  if (cv && cv.style.display !== "none") return cv;
  const img = $("split-browser-img");
  if (img && img.style.display !== "none") return img;
  return null;
}
function setSplitAgentBanner(mode, text) {
  const b = $("split-agent-banner");
  const t = $("split-agent-banner-text");
  const stage = $("split-browser-stage");
  if (!b || !t) return;
  clearTimeout(splitBannerHideTimer);
  b.classList.remove("working", "done", "captcha", "visible");
  if (stage) stage.classList.toggle("agent-active", mode === "working");
  if (!mode) return;
  t.textContent = text;
  b.classList.add(mode, "visible");
  if (mode === "done") {
    setSplitBannerHideTimer(setTimeout(() => {
      b.classList.remove("visible");
    }, 6500));
  }
}

function ensureSplitBrowserStreamConnected(attempt = 0) {
  clearTimeout(splitWsAutoRetryTimer);
  if (splitBrowserWs && splitBrowserWs.readyState === WebSocket.OPEN) return;
  if (attempt > 18) return;
  if (typeof connectSplitBrowserWs === "function" && (!splitBrowserWs || splitBrowserWs.readyState === WebSocket.CLOSED)) {
    setSplitBrowserId("shared");
    connectSplitBrowserWs("shared");
  }
  setSplitWsAutoRetryTimer(setTimeout(() => ensureSplitBrowserStreamConnected(attempt + 1), 350));
}

function notifyBrowserAgentState(mode, toolName, args) {
  const de = (typeof currentLang !== "undefined" && currentLang === "de");
  if (mode === "working") {
    if (typeof openSplitPane === "function") openSplitPane("browser");
    if (!splitBrowserWs || splitBrowserWs.readyState !== WebSocket.OPEN) {
      // Retry connecting to the shared live browser stream until Chromium finishes booting
      // so the user watches EVERY single human Bezier mouse glide starting from click #1!
      ensureSplitBrowserStreamConnected(0);
    }
    const act = (args && args.action) ? args.action : String(toolName || "").replace("browser.", "");
    const tgt = (args && (args.target || args.url)) ? (" · " + String(args.target || args.url).slice(0, 28)) : "";
    setSplitAgentBanner("working", (de ? "Agent steuert · " : "Agent controlling · ") + act + tgt);
  } else if (mode === "done") {
    const b = $("split-agent-banner");
    if (b && !b.classList.contains("captcha")) {
      setSplitAgentBanner("", "");
    }
    const cur = $("split-agent-cursor");
    if (cur) {
      clearTimeout(splitCursorHideTimer);
      cur.classList.remove("visible", "moving", "clicking");
    }
  }
}

function showAgentCursor(ev) {
  const cur = $("split-agent-cursor");
  const surf = activeSplitBrowserSurface();
  if (!cur || !surf) return;
  if (ev.action === "captcha") {
    setSplitAgentBanner("captcha", "⚠ Abfrage / Captcha erkannt — bitte kurz im Browser lösen");
    return;
  }
  if (ev.action === "handoff") {
    setSplitAgentBanner("captcha", "🤝 Bitte übernehmen: " + (ev.label || "Im Live-Browser fortfahren"));
    return;
  }
  const r = surf.getBoundingClientRect();
  const stageR = $("split-browser-stage").getBoundingClientRect();
  if (!r.width || !r.height) return;
  const px = (r.left - stageR.left) + (ev.x / Math.max(1, splitNaturalW)) * r.width;
  const py = (r.top - stageR.top) + (ev.y / Math.max(1, splitNaturalH)) * r.height;
  cur.classList.toggle("moving", ev.action === "move");
  cur.style.transform = `translate3d(${Math.round(px)}px, ${Math.round(py)}px, 0)`;
  cur.classList.add("visible");
  const lbl = $("split-agent-cursor-label");
  if (lbl) {
    const short = (ev.label || ev.action || "Agent").slice(0, 24);
    lbl.textContent = `Agent · ${short}`;
  }
  if (ev.action === "click" || ev.action === "type") {
    cur.classList.remove("clicking");
    void cur.offsetWidth;
    cur.classList.add("clicking");
  }
  clearTimeout(splitCursorHideTimer);
  setSplitCursorHideTimer(setTimeout(() => cur.classList.remove("visible", "moving"), 5000));
}

function sendSplitBrowserWs(payload) {
  if (splitBrowserWs && splitBrowserWs.readyState === 1) {
    splitBrowserWs.send(JSON.stringify(payload));
    return true;
  }
  return false;
}
function scheduleSplitBrowserResize() {
  clearTimeout(splitResizeDebounce);
  setSplitResizeDebounce(setTimeout(() => {
    if (!splitBrowserId || activeSplitTab !== "browser") return;
    const stage = $("split-browser-stage");
    if (!stage) return;
    const r = stage.getBoundingClientRect();
    const w = Math.round(r.width), h = Math.round(r.height);
    const dpr = Math.min(2, Math.max(1, window.devicePixelRatio || 1));
    if (w >= 360 && h >= 260) {
      setSplitNaturalW(w);
      setSplitNaturalH(h);
      sendSplitBrowserWs({ type: "resize", width: w, height: h, dpr });
    }
  }, 120));
}
if (typeof ResizeObserver !== "undefined" && $("split-browser-stage")) {
  new ResizeObserver(scheduleSplitBrowserResize).observe($("split-browser-stage"));
}

export { activeSplitBrowserSurface, ensureSplitBrowserStreamConnected, notifyBrowserAgentState, scheduleSplitBrowserResize, sendSplitBrowserWs, setSplitAgentBanner, showAgentCursor };
