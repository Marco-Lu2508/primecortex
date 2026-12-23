// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activeSplitBrowserSurface, scheduleSplitBrowserResize, sendSplitBrowserWs, showAgentCursor } from "./split-browser-a.js";
import { ticketedWsUrl } from "./api.js";
import { t } from "./i18n.js";
import { nativeBrowser, sendNative } from "./native-browser.js";
import { $, activeSplitTab, currentId, getSyncSplitBrowserHook, setSplitBrowserId, setSplitBrowserLaunching, setSplitBrowserWs, setSplitCanvasDecoding, setSplitCanvasQueuedBuf, setSplitNaturalH, setSplitNaturalW, splitBrowserId, splitBrowserLaunching, splitBrowserWs, splitCanvasDecoding, splitCanvasQueuedBuf, splitNaturalH, splitNaturalW } from "./state.js";

// GPU-accelerated 60-FPS Binary JPEG Screencast renderer (drops stale frames during decode -> zero backlog!)
function renderSplitBinaryFrame(arrayBuf) {
  const cv = $("split-browser-canvas");
  if (!cv) return;
  if (splitCanvasDecoding) {
    setSplitCanvasQueuedBuf(arrayBuf);
    return;
  }
  setSplitCanvasDecoding(true);
  const blob = new Blob([arrayBuf], { type: "image/jpeg" });
  const drawBitmap = (bmp) => {
    try {
      if (cv.width !== bmp.width || cv.height !== bmp.height) {
        cv.width = bmp.width;
        cv.height = bmp.height;
      }
      const ctx = cv.getContext("2d", { alpha: false });
      if (ctx) ctx.drawImage(bmp, 0, 0);
      cv.style.display = "block";
      if ($("split-browser-img")) $("split-browser-img").style.display = "none";
      if ($("split-browser-empty")) $("split-browser-empty").style.display = "none";
      if ($("split-browser-dot")) $("split-browser-dot").classList.add("live");
    } finally {
      if (bmp && typeof bmp.close === "function") bmp.close();
      setSplitCanvasDecoding(false);
      if (splitCanvasQueuedBuf) {
        const next = splitCanvasQueuedBuf;
        setSplitCanvasQueuedBuf(null);
        renderSplitBinaryFrame(next);
      }
    }
  };
  if (typeof createImageBitmap === "function") {
    createImageBitmap(blob).then(drawBitmap).catch(() => { setSplitCanvasDecoding(false); });
  } else {
    const url = URL.createObjectURL(blob);
    const im = new Image();
    im.onload = () => { URL.revokeObjectURL(url); drawBitmap(im); };
    im.onerror = () => { URL.revokeObjectURL(url); setSplitCanvasDecoding(false); };
    im.src = url;
  }
}

function applySplitBrowserMeta(meta) {
  if (!meta) return;
  if (meta.width) setSplitNaturalW(meta.width);
  if (meta.height) setSplitNaturalH(meta.height);
  const urlInp = $("split-b-url");
  if (urlInp && meta.url && document.activeElement !== urlInp) {
    urlInp.value = meta.url;
  }
  if ($("split-browser-dot")) $("split-browser-dot").classList.add("live");
}

function applySplitBrowserFrame(frame) {
  if (!frame) return;
  applySplitBrowserMeta(frame);
  const img = $("split-browser-img");
  const cv = $("split-browser-canvas");
  const empty = $("split-browser-empty");
  if (img && frame.jpeg_base64 && (!cv || cv.style.display === "none")) {
    img.src = "data:image/jpeg;base64," + frame.jpeg_base64;
    img.style.display = "block";
    if (empty) empty.style.display = "none";
  }
}

// Session the frames come from; the tab strip and the address bar must
// never describe another one.
let streamId = null;
let splitSessions = [];

async function connectSplitBrowserWs(id) {
  streamId = id || null;
  window.__pcSplitBrowserId = id || null;
  if (splitBrowserWs) { try { splitBrowserWs.close(); } catch (e) {} setSplitBrowserWs(null); }
  if (!id) return;
  // Fresh single-use ticket per (re)connect (api.js helper).
  let url;
  try {
    url = await ticketedWsUrl("browser", `/api/browser/ws/${encodeURIComponent(id)}`);
  } catch (e) { return; }
  const ws = new WebSocket(url);
  ws.binaryType = "arraybuffer";
  setSplitBrowserWs(ws);
  ws.onopen = () => scheduleSplitBrowserResize();
  ws.onmessage = (ev) => {
    if (ev.data instanceof ArrayBuffer) {
      renderSplitBinaryFrame(ev.data);
      return;
    }
    try {
      const msg = JSON.parse(ev.data);
      if (msg.type === "meta" && msg.meta) applySplitBrowserMeta(msg.meta);
      else if (msg.type === "ui_cursor" && msg.cursor) {
        const cv = $("split-browser-canvas");
        if (cv) cv.style.cursor = msg.cursor;
      }
      else if (msg.type === "frame" && msg.frame) applySplitBrowserFrame(msg.frame);
      else if (msg.type === "cursor" && msg.cursor) showAgentCursor(msg.cursor);
    } catch (e) {}
  };
  ws.onclose = () => { if (splitBrowserWs === ws) setSplitBrowserWs(null); };
}

function showSplitBrowserSession(id) {
  if (streamId === id && splitBrowserWs && splitBrowserWs.readyState <= 1) return;
  if (streamId !== id) {
    // Do not leave the picture of the previous session standing.
    for (const el of ["split-browser-canvas", "split-browser-img"]) {
      if ($(el)) $(el).style.display = "none";
    }
    if ($("split-b-url")) $("split-b-url").value = "";
  }
  setSplitBrowserId(id);
  void connectSplitBrowserWs(id);
}

/** Show the session this chat's agent works in. Returns whether it is
 * on screen now. */
async function followAgentBrowser() {
  if (nativeBrowser || !currentId) return nativeBrowser;
  try {
    const res = await fetch("/api/browser/sessions?chat=" + encodeURIComponent(currentId));
    if (!res.ok) return false;
    const d = await res.json();
    splitSessions = d.sessions || [];
    if (!d.current) return false;
    showSplitBrowserSession(d.current);
    return true;
  } catch (e) { return false; }
}

async function syncSplitBrowserSessions(autoLaunch = true) {
  if (nativeBrowser) { sendNative({ type: "browser_show" }); return; }
  try {
    const res = await fetch("/api/browser/sessions?chat=" + encodeURIComponent(currentId || ""));
    if (!res.ok) return;
    const d = await res.json();
    const list = d.sessions || [];
    splitSessions = list;
    const alive = (id) => list.some((s) => s.id === id);
    const pick = [splitBrowserId, d.current, "shared", list[0]?.id].find((id) => id && alive(id));
    setSplitBrowserId(pick || null);
    const running = Boolean(splitBrowserId);
    for (const bid of ["split-b-back", "split-b-fwd", "split-b-reload"]) {
      if ($(bid)) $(bid).disabled = !running;
    }
    if ($("split-b-launch")) $("split-b-launch").style.display = "none";
    if ($("split-b-close")) $("split-b-close").style.display = running ? "inline-flex" : "none";
    if ($("split-browser-dot")) $("split-browser-dot").classList.toggle("live", running);
    if (!d.available && $("split-browser-hint")) {
      $("split-browser-hint").textContent = t("dyn_no_chromium_found");
    }
    if (running) {
      showSplitBrowserSession(splitBrowserId);
    } else if (autoLaunch && d.available && !splitBrowserLaunching && activeSplitTab === "browser" && $("codeg-inspector")?.classList.contains("open")) {
      setSplitBrowserLaunching(true);
      try {
        await launchSplitBrowser("https://www.google.com");
      } finally {
        setSplitBrowserLaunching(false);
      }
    } else {
      if (splitBrowserWs) { try { splitBrowserWs.close(); } catch (e) {} setSplitBrowserWs(null); }
      if ($("split-browser-canvas")) $("split-browser-canvas").style.display = "none";
      if ($("split-browser-img")) $("split-browser-img").style.display = "none";
      if ($("split-browser-empty")) $("split-browser-empty").style.display = "block";
    }
  } catch (e) {}
  const _syncHook = getSyncSplitBrowserHook();
  if (_syncHook) { try { await _syncHook(); } catch (e) {} }
}

async function launchSplitBrowser(customUrl) {
  if (nativeBrowser) {
    sendNative(customUrl ? { type: "browser_navigate", url: customUrl } : { type: "browser_show" });
    return;
  }
  const stage = $("split-browser-stage");
  const r = stage ? stage.getBoundingClientRect() : { width: 960, height: 720 };
  const w = Math.max(480, Math.round(r.width || 960));
  const h = Math.max(400, Math.round(r.height || 720));
  const url = (customUrl || $("split-b-url")?.value || "").trim() || "https://www.google.com";
  if ($("split-b-launch")) $("split-b-launch").textContent = "...";
  const res = await fetch("/api/browser/open", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id: "shared", url, width: w, height: h }),
  });
  if ($("split-b-launch")) $("split-b-launch").textContent = "Start";
  if (res.ok) {
    const d = await res.json();
    setSplitBrowserId(d.session?.id || "shared");
    connectSplitBrowserWs(splitBrowserId);
    await syncSplitBrowserSessions();
  } else {
    const err = await res.json().catch(() => ({}));
    const why = err.error?.message || err.error || err.message || `HTTP ${res.status}`;
    if ($("split-browser-hint")) $("split-browser-hint").textContent = t("dyn_browser_failed", String(why));
    if ($("split-browser-empty")) $("split-browser-empty").style.display = "block";
  }
}
async function navigateSplitBrowser(url) {
  if (nativeBrowser) { sendNative({ type: "browser_navigate", url }); return; }
  if (!splitBrowserId) { await launchSplitBrowser(url); return; }
  if (!sendSplitBrowserWs({ type: "navigate", url })) {
    const res = await fetch("/api/browser/navigate", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: splitBrowserId, url }),
    });
    const d = await res.json().catch(() => ({}));
    if (d.frame) applySplitBrowserFrame(d.frame);
  }
}
$("split-b-launch")?.addEventListener("click", () => launchSplitBrowser());
$("split-b-empty-launch")?.addEventListener("click", () => launchSplitBrowser());
$("split-b-close")?.addEventListener("click", async () => {
  if (!splitBrowserId) return;
  if (splitBrowserWs) { try { splitBrowserWs.close(); } catch (e) {} setSplitBrowserWs(null); }
  await fetch("/api/browser/" + encodeURIComponent(splitBrowserId), { method: "DELETE" });
  setSplitBrowserId(null);
  await syncSplitBrowserSessions();
});
$("split-browser-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  let u = ($("split-b-url")?.value || "").trim();
  if (!u) return;
  if (!/^https?:\/\//i.test(u)) {
    if (/\s/.test(u) || !u.includes(".")) {
      u = "https://www.google.com/search?q=" + encodeURIComponent(u);
    } else {
      u = "https://" + u;
    }
  }
  navigateSplitBrowser(u);
});
for (const [bid, act] of [["split-b-back", "back"], ["split-b-fwd", "forward"], ["split-b-reload", "reload"]]) {
  $(bid)?.addEventListener("click", () => {
    if (nativeBrowser) sendNative({ type: "browser_action", action: act });
    else if (splitBrowserId) sendSplitBrowserWs({ type: "action", action: act });
  });
}
function splitBrowserCoords(ev) {
  const surf = activeSplitBrowserSurface();
  if (!surf) return null;
  const r = surf.getBoundingClientRect();
  if (!r.width || !r.height) return null;
  return {
    x: Math.round(Math.max(0, Math.min(splitNaturalW, ((ev.clientX - r.left) / r.width) * splitNaturalW))),
    y: Math.round(Math.max(0, Math.min(splitNaturalH, ((ev.clientY - r.top) / r.height) * splitNaturalH))),
  };
}
function cdpButtonName(btn) {
  return btn === 2 ? "right" : btn === 1 ? "middle" : btn === 0 ? "left" : "none";
}
function cdpMods(e) {
  return (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
}
// Full native Chrome-like pointer, hover, drag/text-select, right-click, smooth wheel, keyboard & paste!
(() => {
  const cv = $("split-browser-canvas");
  const stage = $("split-browser-stage");
  if (!cv || !stage) return;

  let pendingMove = null;
  let moveRaf = 0;
  let wheelDx = 0, wheelDy = 0, wheelPos = null, wheelMods = 0, wheelRaf = 0;

  cv.addEventListener("pointerdown", (e) => {
    const c = splitBrowserCoords(e);
    if (!c || !splitBrowserId) return;
    e.preventDefault();
    stage.focus();
    try { cv.setPointerCapture(e.pointerId); } catch (_) {}
    sendSplitBrowserWs({
      type: "mouse", kind: "mousePressed",
      x: c.x, y: c.y, button: cdpButtonName(e.button), buttons: e.buttons,
      click_count: Math.max(1, e.detail || 1), modifiers: cdpMods(e),
    });
  });

  cv.addEventListener("pointermove", (e) => {
    if (!splitBrowserId) return;
    const c = splitBrowserCoords(e);
    if (!c) return;
    pendingMove = { x: c.x, y: c.y, buttons: e.buttons, modifiers: cdpMods(e) };
    if (!moveRaf) {
      moveRaf = requestAnimationFrame(() => {
        moveRaf = 0;
        if (!pendingMove) return;
        const m = pendingMove;
        pendingMove = null;
        sendSplitBrowserWs({
          type: "mouse", kind: "mouseMoved",
          x: m.x, y: m.y, button: "none", buttons: m.buttons, modifiers: m.modifiers,
        });
      });
    }
  });

  cv.addEventListener("pointerup", (e) => {
    const c = splitBrowserCoords(e);
    if (!c || !splitBrowserId) return;
    e.preventDefault();
    try { cv.releasePointerCapture(e.pointerId); } catch (_) {}
    sendSplitBrowserWs({
      type: "mouse", kind: "mouseReleased",
      x: c.x, y: c.y, button: cdpButtonName(e.button), buttons: e.buttons,
      click_count: Math.max(1, e.detail || 1), modifiers: cdpMods(e),
    });
  });

  cv.addEventListener("contextmenu", (e) => {
    if (splitBrowserId) e.preventDefault();
  });

  cv.addEventListener("wheel", (e) => {
    const c = splitBrowserCoords(e);
    if (!c || !splitBrowserId) return;
    e.preventDefault();
    wheelDx += e.deltaX;
    wheelDy += e.deltaY;
    wheelPos = c;
    wheelMods = cdpMods(e);
    if (!wheelRaf) {
      wheelRaf = requestAnimationFrame(() => {
        wheelRaf = 0;
        if (!wheelPos) return;
        sendSplitBrowserWs({
          type: "mouse", kind: "mouseWheel",
          x: wheelPos.x, y: wheelPos.y,
          delta_x: wheelDx, delta_y: wheelDy, modifiers: wheelMods,
        });
        wheelDx = 0; wheelDy = 0;
      });
    }
  }, { passive: false });

  stage.addEventListener("keydown", (e) => {
    if (!splitBrowserId) return;
    // Allow native paste event to fire for Ctrl/Cmd+V so clipboard text is forwarded via insert_text
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "v") return;
    e.preventDefault();
    const mods = cdpMods(e);
    const kc = e.keyCode || e.which || 0;
    const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey;
    sendSplitBrowserWs({
      type: "key",
      kind: printable ? "keyDown" : "rawKeyDown",
      key: e.key,
      code: e.code,
      text: printable ? e.key : (e.key === "Enter" ? "\r" : ""),
      key_code: kc,
      modifiers: mods,
    });
  });

  stage.addEventListener("keyup", (e) => {
    if (!splitBrowserId) return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "v") return;
    e.preventDefault();
    sendSplitBrowserWs({
      type: "key",
      kind: "keyUp",
      key: e.key,
      code: e.code,
      key_code: e.keyCode || e.which || 0,
      modifiers: cdpMods(e),
    });
  });

  stage.addEventListener("paste", (e) => {
    if (!splitBrowserId) return;
    const text = e.clipboardData?.getData("text");
    if (text) {
      e.preventDefault();
      sendSplitBrowserWs({ type: "insert_text", text });
    }
  });
})();

const splitBrowserSessions = () => splitSessions;

export { applySplitBrowserFrame, applySplitBrowserMeta, cdpButtonName, cdpMods, connectSplitBrowserWs, followAgentBrowser, launchSplitBrowser, navigateSplitBrowser, renderSplitBinaryFrame, showSplitBrowserSession, splitBrowserCoords, splitBrowserSessions, syncSplitBrowserSessions };

// B13 shortcuts dispatched by browser-parity.js (web path; the
// native shell handles its own AcceleratorKeyPressed directly).
document.addEventListener("pc:browser-shortcut", (e) => {
  const name = e.detail?.name || "";
  const act = (a) => {
    if (nativeBrowser) sendNative({ type: "browser_action", action: a });
    else if (splitBrowserId) sendSplitBrowserWs({ type: "action", action: a });
  };
  if (name === "back") act("back");
  else if (name === "forward") act("forward");
  else if (name === "reload" || name === "reload_hard") act(name === "reload_hard" ? "reload_hard" : "reload");
  else if (name === "close_tab") {
    if (nativeBrowser) { /* shell closes its active tab on its own event */ }
    else $("split-b-close")?.click();
  } else if (name === "copy_url") {
    const u = $("split-b-url")?.value || "";
    void navigator.clipboard?.writeText(u).catch?.(() => {});
  }
});
// Settings history "Open" buttons land here.
window.addEventListener("pc:open-browser-url", (e) => {
  const url = String(e.detail || "");
  if (!url) return;
  if (nativeBrowser) sendNative({ type: "browser_navigate", url });
  else void navigateSplitBrowser(url);
});

