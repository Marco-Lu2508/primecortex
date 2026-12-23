// Bridge to the desktop app: Appshots, chat windows, notifications,
// window shortcuts and the settings the app needs outside of this page.
// In a normal browser every function here does nothing.
import { addSteerCard } from "./approvals.js";
import { uploadBrowserFiles } from "./attachments.js";
import { apiFetch } from "./api.js";
import { activateView } from "./core-views.js";
import { t } from "./i18n.js";
import { newSession, openSession } from "./sessions.js";
import { setNotifyHandler } from "./shell-notify.js";
import { $, currentId, sessionsCache } from "./state.js";

const desktopApp = Boolean(window.__pcDesktop && window.ipc);
const popout = Boolean(window.__pcPopout);
/** An Appshot continues the last chat within this time. */
const RECENT_MS = 60_000;
let lastTouch = 0;
let downloads = { dir: "", ask: false };

function sendShell(msg) {
  if (desktopApp) window.ipc.postMessage(JSON.stringify(msg));
}

// ---- Messages that belong to no chat ----
function notice(text) {
  document.querySelector(".pc-toast")?.remove();
  const el = document.createElement("div");
  el.className = "pc-toast";
  el.setAttribute("role", "status");
  el.textContent = text;
  document.body.appendChild(el);
  setTimeout(() => el.remove(), 7000);
}

// ---- Settings and texts for the app ----
function barTexts() {
  const texts = {};
  for (const state of ["connecting", "watching", "acting", "user", "stopped"]) texts["state_" + state] = t(`dyn_sky_${state}`);
  for (const key of ["placeholder", "unmute", "stop", "resume", "end", "ask_app", "ask_app_hint", "always", "allow", "cancel", "continue", "runs_in", "sens_send", "sens_delete", "sens_buy", "sens_security"]) {
    texts[key] = t(`dyn_sky_${key}`);
  }
  texts.mute = t("stumm");
  return texts;
}

function pushSettings() {
  const s = window.pcAppSettings;
  if (!desktopApp || popout || !s) return;
  sendShell({
    type: "shell_settings",
    skydive_hotkey: s.skydive_hotkey || "",
    appshot_hotkey: s.appshot_hotkey || "alt_alt",
    popout_on_top: s.popout_always_on_top !== false,
    download_dir: downloads.dir,
    ask_download: downloads.ask,
    tray: { open: t("dyn_tray_open"), settings: t("dyn_tray_settings"), quit: t("dyn_tray_quit") },
    bar: barTexts(),
  });
}

async function readDownloads() {
  const res = await apiFetch("/api/browser/data").catch(() => null);
  const data = res?.ok ? await res.json().catch(() => null) : null;
  if (data) downloads = { dir: data.download_dir || "", ask: Boolean(data.ask_download_dir) };
  pushSettings();
}

// ---- Appshots ----
/** Chat an Appshot goes to; null means a new one. */
function appshotChat(destination, chat, sinceTouch) {
  if (destination === "new") return null;
  if (destination === "current") return chat || null;
  return sinceTouch <= RECENT_MS ? chat || null : null;
}

async function receiveAppshot(shot) {
  const settings = window.pcAppSettings || {};
  const chat = appshotChat(settings.appshot_destination, currentId, Date.now() - lastTouch);
  activateView("chat");
  if (!chat) await newSession();
  const name = (shot.title || "window").replace(/[^\p{L}\p{N} -]+/gu, " ").trim().slice(0, 60) || "window";
  const jpeg = Uint8Array.from(atob(shot.jpeg), (c) => c.charCodeAt(0));
  const files = [new File([jpeg], `Appshot ${name}.jpg`, { type: "image/jpeg" })];
  if (shot.text) files.push(new File([shot.text], `Appshot ${name}.txt`, { type: "text/plain" }));
  await uploadBrowserFiles(files);
  $("prompt")?.focus();
}

// ---- Chats ----
async function openChat(id) {
  if (!id) return;
  activateView("chat");
  if (id !== currentId) await openSession(id);
}

/** Stop or steer a chat from the floating bar. */
async function chatControl(cmd) {
  const chat = "/api/sessions/" + encodeURIComponent(cmd.session_id);
  if (cmd.action === "stop" || cmd.action === "end") {
    await apiFetch(chat + "/cancel", { method: "POST" });
  } else if (cmd.action === "text") {
    const res = await apiFetch(chat + "/steer", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text: cmd.text }),
    });
    if (res.ok && cmd.session_id === currentId) addSteerCard({ from: t("dyn_you_live"), text: cmd.text });
  }
}

/** Called by the chat stream when a turn ends or needs an approval. */
function notifyTurn(chatId, kind) {
  const mode = window.pcAppSettings?.notification_mode || "background";
  if (mode === "never") return;
  sendShell({
    type: "notify",
    chat_id: chatId || "",
    title: sessionsCache.find((s) => s.id === chatId)?.title || "PrimeCortex",
    // What the approval is about stays in the app.
    body: t(kind === "approval" ? "dyn_approval_waiting" : "dyn_turn_finished"),
    always: mode === "always",
  });
}

// ---- Window shortcuts ----
function windowShortcut(ev) {
  if (ev.altKey || ev.metaKey || ev.repeat) return null;
  if (ev.key === "F11") return "toggle_fullscreen";
  if (!ev.ctrlKey) return null;
  switch (ev.key) {
    case "+": case "=": return "zoom_in";
    case "-": return "zoom_out";
    case "0": return "zoom_reset";
    case "q": return popout ? "close_window" : "quit";
    case "w": return popout ? "close_window" : null;
    default: return null;
  }
}

function iconButton(id, title, path) {
  const b = document.createElement("button");
  b.type = "button";
  b.id = id;
  b.className = "btn ghost icon-only";
  b.title = title;
  b.setAttribute("aria-label", title);
  b.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true">${path}</svg>`;
  return b;
}

function addWindowButton() {
  const bar = document.querySelector(".topbar-right");
  if (!bar) return;
  if (popout) {
    const pin = iconButton("pc-popout-ontop", t("dyn_popout_ontop_title"), '<path d="M9 4h6l-1 6 3 3H7l3-3z"/><path d="M12 13v7"/>');
    window.__pcOnTopChanged = (on) => pin.setAttribute("aria-pressed", String(Boolean(on)));
    window.__pcOnTopChanged(window.__pcOnTop);
    pin.addEventListener("click", () => sendShell({ type: "popout_on_top" }));
    bar.appendChild(pin);
    return;
  }
  const open = iconButton("pc-popout-btn", t("dyn_popout_title"), '<path d="M14 4h6v6"/><path d="M20 4l-8 8"/><path d="M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"/>');
  open.addEventListener("click", async () => {
    if (!currentId) await newSession();
    if (currentId) sendShell({ type: "popout_open", chat_id: currentId });
  });
  bar.prepend(open);
}

function install() {
  if (!desktopApp) return;
  addWindowButton();
  setNotifyHandler(notifyTurn);
  document.addEventListener("keydown", (ev) => {
    const action = windowShortcut(ev);
    if (!action) return;
    ev.preventDefault();
    sendShell({ type: "shell_shortcut", action });
  });
  window.__pcOpenChat = (id) => void openChat(id);
  if (popout) {
    document.body.classList.add("pc-popout");
    void openChat(new URLSearchParams(location.search).get("popout"));
    return;
  }
  for (const type of ["pointerdown", "keydown"]) {
    document.addEventListener(type, () => { lastTouch = Date.now(); }, { capture: true, passive: true });
  }
  window.__pcAppshot = (shot) => void receiveAppshot(shot);
  window.__pcChatControl = (cmd) => void chatControl(cmd);
  window.__pcOpenSettings = () => activateView("general-settings");
  window.__pcShellError = (message) => notice(t("dyn_shell_error", String(message)));
  window.__pcHotkeyTaken = (keys) => notice(t("dyn_hotkey_taken", String(keys)));
  document.addEventListener("pc:settings-applied", pushSettings);
  document.addEventListener("pc:language", pushSettings);
  document.addEventListener("pc:browser-settings", () => void readDownloads());
  void readDownloads();
}
install();

export { appshotChat, desktopApp, notice, sendShell, windowShortcut };
