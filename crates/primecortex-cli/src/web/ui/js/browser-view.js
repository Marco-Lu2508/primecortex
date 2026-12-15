// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { ticketedWsUrl } from "./api.js";
import { $, activeBrowserId, browserWs, setActiveBrowserId, setBrowserWs } from "./state.js";

// ---- Shared Human + Agent Live Browser Controller ----
let browserNaturalW = 1280, browserNaturalH = 800;

function stopBrowserWs() {
  if (browserWs) { try { browserWs.close(); } catch (e) {} setBrowserWs(null); }
}
function applyBrowserFrame(frame) {
  if (!frame) return;
  const img = $("browser-viewport");
  const empty = $("browser-empty");
  if (frame.width) browserNaturalW = frame.width;
  if (frame.height) browserNaturalH = frame.height;
  if (img && frame.jpeg_base64) {
    img.src = "data:image/jpeg;base64," + frame.jpeg_base64;
    img.style.display = "block";
    if (empty) empty.style.display = "none";
  }
  const urlInp = $("browser-url-input");
  if (urlInp && frame.url && document.activeElement !== urlInp) {
    urlInp.value = frame.url;
  }
  if ($("browser-status-badge")) {
    $("browser-status-badge").textContent = `shared · ${activeBrowserId || "live"}`;
  }
}
let browserBlobUrl = null;
async function connectBrowserWs(id) {
  stopBrowserWs();
  if (!id) return;
  try {
    // Fresh single-use ticket per (re)connect (api.js helper).
    const url = await ticketedWsUrl("browser", `/api/browser/ws/${encodeURIComponent(id)}`);
    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    setBrowserWs(ws);
    ws.onmessage = (ev) => {
      if (ev.data instanceof ArrayBuffer) {
        const img = $("browser-live-img");
        const empty = $("browser-empty-state");
        if (img) {
          const nextUrl = URL.createObjectURL(new Blob([ev.data], { type: "image/jpeg" }));
          if (browserBlobUrl) URL.revokeObjectURL(browserBlobUrl);
          browserBlobUrl = nextUrl;
          img.src = nextUrl;
          img.style.display = "block";
          if (empty) empty.style.display = "none";
        }
        return;
      }
      try {
        const msg = JSON.parse(ev.data);
        if (msg.type === "meta" && msg.meta) applyBrowserFrame(msg.meta);
        else if (msg.type === "frame" && msg.frame) applyBrowserFrame(msg.frame);
      } catch (e) {}
    };
    ws.onclose = () => { if (browserWs === ws) setBrowserWs(null); };
  } catch (e) {}
}
async function loadBrowserSessions() {
  try {
    const res = await fetch("/api/browser/sessions");
    if (!res.ok) return;
    const d = await res.json();
    const list = d.sessions || [];
    if (!d.available && $("browser-empty-hint")) {
      $("browser-empty-hint").innerHTML = "No Chromium binary detected on this host. Install <code>chromium</code> or set <code>PRIMECORTEX_CHROMIUM=/path/to/chromium</code> to enable the shared Human + Agent Live Browser.";
    }
    if (!activeBrowserId && list.length) setActiveBrowserId(list[0].id);
    if (activeBrowserId && !list.some((s) => s.id === activeBrowserId)) setActiveBrowserId(list[0]?.id || null);
    const bar = $("browser-sessions-bar");
    if (bar) {
      bar.innerHTML = list.map((s) => `
        <button class="btn ${s.id === activeBrowserId ? "accent" : "secondary"}" style="height:28px;font-size:12px;" type="button" data-browser-id="${escapeHtml(s.id)}">
          ${escapeHtml(s.id)} <span style="opacity:0.75;">(${escapeHtml(s.owner)}${s.persistent_profile ? " · saved profile" : ""})</span>
        </button>
      `).join("");
      bar.querySelectorAll("[data-browser-id]").forEach((b) => {
        b.onclick = () => {
          setActiveBrowserId(b.dataset.browserId);
          connectBrowserWs(activeBrowserId);
          loadBrowserSessions();
        };
      });
    }
    const hasActive = Boolean(activeBrowserId);
    for (const bid of ["browser-back-btn", "browser-fwd-btn", "browser-reload-btn", "browser-close-btn"]) {
      if ($(bid)) $(bid).disabled = !hasActive;
    }
    if ($("browser-go-btn")) $("browser-go-btn").disabled = !d.available;
    if ($("browser-launch-btn")) $("browser-launch-btn").disabled = !d.available;
    if (activeBrowserId) {
      if (!browserWs || browserWs.readyState > 1) connectBrowserWs(activeBrowserId);
      if ($("browser-status-badge")) {
        $("browser-status-badge").style.color = "";
        $("browser-status-badge").style.borderColor = "";
      }
    } else {
      stopBrowserWs();
      if ($("browser-viewport")) $("browser-viewport").style.display = "none";
      if ($("browser-empty")) $("browser-empty").style.display = "block";
      const badge = $("browser-status-badge");
      if (badge) {
        badge.textContent = d.available ? "ready" : "no chromium";
        badge.style.color = d.available ? "" : "#e5c07b";
        badge.style.borderColor = d.available ? "" : "rgba(229,192,123,0.4)";
      }
    }
  } catch (e) {}
}
function browserCoords(ev) {
  const img = $("browser-viewport");
  if (!img) return null;
  const r = img.getBoundingClientRect();
  if (!r.width || !r.height) return null;
  const x = Math.max(0, Math.min(browserNaturalW, ((ev.clientX - r.left) / r.width) * browserNaturalW));
  const y = Math.max(0, Math.min(browserNaturalH, ((ev.clientY - r.top) / r.height) * browserNaturalH));
  return { x: Math.round(x), y: Math.round(y) };
}
function sendBrowserWs(payload) {
  if (!activeBrowserId) return false;
  if (browserWs && browserWs.readyState === 1) {
    browserWs.send(JSON.stringify(payload));
    return true;
  }
  return false;
}
$("browser-launch-btn")?.addEventListener("click", async () => {
  if ($("browser-status-badge")) $("browser-status-badge").textContent = "launching...";
  const url = ($("browser-url-input")?.value || "").trim() || "https://www.google.com";
  const res = await fetch("/api/browser/open", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ id: "shared", url, width: 1280, height: 800 }),
  });
  const d = await res.json().catch(() => ({}));
  if (!res.ok) {
    if ($("browser-status-badge")) $("browser-status-badge").textContent = "error";
    if ($("browser-empty-hint")) $("browser-empty-hint").textContent = d.error || "Failed to launch browser";
    return;
  }
  setActiveBrowserId(d.session?.id || "shared");
  connectBrowserWs(activeBrowserId);
  await loadBrowserSessions();
});
$("browser-close-btn")?.addEventListener("click", async () => {
  if (!activeBrowserId) return;
  stopBrowserWs();
  await fetch("/api/browser/" + encodeURIComponent(activeBrowserId), { method: "DELETE" });
  setActiveBrowserId(null);
  await loadBrowserSessions();
});
$("browser-nav-form")?.addEventListener("submit", async (e) => {
  e.preventDefault();
  const url = ($("browser-url-input")?.value || "").trim();
  if (!url) return;
  if (!activeBrowserId) { $("browser-launch-btn")?.click(); return; }
  if (!sendBrowserWs({ type: "navigate", url })) {
    const res = await fetch("/api/browser/navigate", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: activeBrowserId, url }),
    });
    const d = await res.json().catch(() => ({}));
    if (d.frame) applyBrowserFrame(d.frame);
  }
});
for (const [btnId, act] of [["browser-back-btn", "back"], ["browser-fwd-btn", "forward"], ["browser-reload-btn", "reload"]]) {
  $(btnId)?.addEventListener("click", async () => {
    if (!activeBrowserId) return;
    if (!sendBrowserWs({ type: "action", action: act })) {
      const res = await fetch("/api/browser/action", {
        method: "POST", headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ id: activeBrowserId, action: act }),
      });
      const d = await res.json().catch(() => ({}));
      if (d.frame) applyBrowserFrame(d.frame);
    }
  });
}
$("browser-viewport")?.addEventListener("click", (e) => {
  const c = browserCoords(e);
  if (!c) return;
  $("browser-stage")?.focus();
  if (!sendBrowserWs({ type: "mouse", kind: "click", x: c.x, y: c.y, button: "left", click_count: e.detail || 1 })) {
    fetch("/api/browser/mouse", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: activeBrowserId, kind: "click", x: c.x, y: c.y, button: "left", click_count: e.detail || 1 }),
    });
  }
});
$("browser-viewport")?.addEventListener("wheel", (e) => {
  const c = browserCoords(e);
  if (!c) return;
  e.preventDefault();
  sendBrowserWs({ type: "mouse", kind: "mouseWheel", x: c.x, y: c.y, delta_x: e.deltaX, delta_y: e.deltaY });
}, { passive: false });
$("browser-stage")?.addEventListener("keydown", (e) => {
  if (!activeBrowserId) return;
  e.preventDefault();
  const mods = (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
  if (e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) {
    sendBrowserWs({ type: "key", kind: "text", text: e.key, modifiers: mods });
  } else {
    sendBrowserWs({ type: "key", kind: "keyDown", key: e.key, code: e.code, modifiers: mods });
    sendBrowserWs({ type: "key", kind: "keyUp", key: e.key, code: e.code, modifiers: mods });
  }
});
export { applyBrowserFrame, browserBlobUrl, browserCoords, browserNaturalW, connectBrowserWs, loadBrowserSessions, sendBrowserWs, stopBrowserWs };
