// Desktop shell bridge: Appshots, pop-out windows, notifications and
// window shortcuts. Only active inside the desktop app
// (`window.__pcDesktop`); in a normal browser every hook is inert.
import { t } from "./i18n.js";
import { activateView } from "./core-views.js";
import { newSession, openSession } from "./sessions.js";
import { currentId, pendingAttachments, setPendingAttachments, transcript, $ } from "./state.js";
import { renderAttachmentPreviewBar } from "./attachments.js";
import { addMsg } from "./markdown.js";
import { setNotifyHandler } from "./shell-notify.js";

const desktopApp = Boolean(window.__pcDesktop && window.ipc);

/** Last user interaction (Appshot destination "Automatic", 60 s). */
let lastTouchAt = 0;
let lastChatId = null;

function sendShell(msg) {
  if (desktopApp) window.ipc.postMessage(JSON.stringify(msg));
}

function touch() {
  lastTouchAt = Date.now();
  const id = currentId || lastChatId || "";
  if (id) lastChatId = id;
  sendShell({ type: "touch", chat_id: id });
}

function settingsMode() {
  const s = window.pcAppSettings || {};
  return s.notification_mode || "background";
}

function settingsDestination() {
  const s = window.pcAppSettings || {};
  return s.appshot_destination || "automatic";
}

/** Show a desktop notification when the setting allows it. */
function maybeNotify(kind, chatId, title, body) {
  const mode = settingsMode();
  if (mode === "never") return;
  const visible = !document.hidden;
  if (mode === "background" && visible) return;
  const safeBody = kind === "approval"
    ? String(body || "").slice(0, 120)
    : String(body || "").slice(0, 180);
  sendShell({
    type: "notify",
    kind,
    chat_id: chatId || "",
    title: title || "PrimeCortex",
    body: safeBody,
    visible,
  });
}

async function receiveAppshot(payload) {
  const atts = payload.attachments || [];
  if (!atts.length) return;
  const dest = payload.destination || settingsDestination();
  let targetId = payload.chat_id || null;
  if (dest === "new") targetId = null;
  if (dest === "automatic") {
    const recent = Date.now() - lastTouchAt <= 60_000;
    targetId = recent ? (lastChatId || targetId) : null;
  }
  if (dest === "current") {
    targetId = currentId || lastChatId || targetId;
  }
  if (!targetId) {
    await newSession();
    targetId = currentId;
  } else if (targetId !== currentId) {
    await openSession(targetId);
  }
  activateView("chat");
  for (const att of atts) pendingAttachments.push(att);
  setPendingAttachments(pendingAttachments);
  renderAttachmentPreviewBar();
  touch();
  const label = payload.title
    ? t("dyn_appshot_added", payload.title)
    : t("dyn_appshot_added", "");
  addMsg("system", label);
  $("prompt")?.focus();
}

function openChat(id) {
  if (!id) return;
  lastChatId = id;
  touch();
  void (async () => {
    activateView("chat");
    await openSession(id);
  })();
}

function testAppshot() {
  // Test hook for desktop/e2e (Windows run only): fires the same
  // capture the Alt hook triggers, without a physical key press.
  sendShell({ type: "test_appshot" });
}

function shellShortcut(action) {
  if (action === "open_settings") {
    activateView("general-settings");
  } else if (action === "toggle_sidebar") {
    const shell = $("app-shell");
    shell?.classList.toggle("drawer-collapsed");
    document.dispatchEvent(new CustomEvent("pc:sidebar-toggle"));
  }
}

function pageShortcut(ev) {
  const el = ev.target;
  const tag = el && el.tagName ? String(el.tagName) : "";
  const inText =
    tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" ||
    Boolean(el && el.isContentEditable);
  if (inText) return null;
  if (ev.key === "F11") return "toggle_fullscreen";
  switch (ev.key) {
    case "[": return "navigate_back";
    case "]": return "navigate_forward";
    case "+":
    case "=": return "zoom_in";
    case "-": return "zoom_out";
    case "0": return "zoom_reset";
    case "q":
    case "Q": return "quit";
    case ",": return "open_settings";
    case "b":
    case "B": return null; // sidebar toggle belongs to the design branch
    default: return null;
  }
}

function installShellBridge() {
  // The pop-out button only exists in the desktop app; in a plain
  // web browser the bridge stays inert (no button, no IPC).
  if (!desktopApp) {
    if (window.__pcPopout) document.body?.classList.add("pc-popout");
    return;
  }
  window.__pcAppshot = receiveAppshot;
  window.__pcOpenChat = openChat;
  window.__pcShellShortcut = shellShortcut;
  window.__pcTestAppshot = testAppshot;
  window.__pcShellError = (message) => {
    addMsg("system", t("dyn_shell_error", String(message)));
  };
  // Pop-out parameters: ?popout=<chat id>
  try {
    const id = new URLSearchParams(location.search).get("popout");
    if (id) {
      lastChatId = id;
      // openSession runs once the module graph is ready (see below).
      queueMicrotask(() => openChat(id));
      document.body?.classList.add("pc-popout");
    }
  } catch (_) {}
  // Interaction tracking for the 60-second Appshot rule.
  for (const ev of ["pointerdown", "keydown", "focusin"]) {
    document.addEventListener(ev, () => touch(), { passive: true });
  }
  // Window shortcuts (Windows column): the shell has no global key
  // hook for these, so the page forwards them. Browser-tab keys
  // (Ctrl+T/W/L/R, Alt+arrows) and Ctrl+K / Ctrl+/ stay untouched.
  document.addEventListener("keydown", (ev) => {
    if (ev.altKey || ev.metaKey) return;
    if (!ev.ctrlKey && ev.key !== "F11") return;
    const action = pageShortcut(ev);
    if (!action) return;
    ev.preventDefault();
    sendShell({ type: "shell_shortcut", action });
  });
  // Pop-out button (created here so no shared HTML file changes).
  const btn = document.createElement("button");
  btn.type = "button";
  btn.id = "pc-popout-btn";
  btn.className = "btn ghost";
  btn.title = t("dyn_popout_title");
  btn.textContent = "⧉";
  btn.addEventListener("click", () => {
    const id = currentId || lastChatId;
    sendShell({ type: "popout_open", chat_id: id || undefined });
  });
  const anchor = $("chat-topbar-actions");
  if (anchor) anchor.appendChild(btn);
  else document.body.appendChild(btn);
  // Always-on-top toggle inside the pop-out itself.
  const onTop = document.createElement("button");
  onTop.type = "button";
  onTop.id = "pc-popout-ontop";
  onTop.className = "btn ghost";
  onTop.title = t("dyn_popout_ontop_title");
  onTop.textContent = "📌";
  onTop.addEventListener("click", () => sendShell({ type: "popout_on_top" }));
  if (window.__pcPopout) {
    btn.style.display = "none";
    anchor?.appendChild(onTop);
  } else {
    onTop.style.display = "none";
  }
}

/** Called by the chat stream on done / approval events. */
function notifyTurn(chatId, kind) {
  const titleEl = document.querySelector(".session-row.active .stitle");
  const title = titleEl?.textContent || "PrimeCortex";
  if (kind === "approval") {
    maybeNotify("approval", chatId, title, t("dyn_approval_waiting"));
  } else {
    maybeNotify("done", chatId, title, t("dyn_turn_finished"));
  }
}

installShellBridge();
setNotifyHandler(notifyTurn);

export {
  desktopApp,
  installShellBridge,
  maybeNotify,
  notifyTurn,
  openChat,
  receiveAppshot,
  sendShell,
  testAppshot,
  settingsDestination,
  settingsMode,
  shellShortcut,
  touch,
};
