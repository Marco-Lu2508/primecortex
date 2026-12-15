// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { openSession } from "./sessions.js";
import { t } from "./i18n.js";
import { $, inboxItemsCache, setInboxItemsCache } from "./state.js";

// ---------------------------------------------------------------------------
// Proactive "Dot"-Style Inbox (Live SSE + Desktop Notifications + 1-Click Run)
// ---------------------------------------------------------------------------
function renderInbox() {
  const list = $("inbox-list");
  const badge = $("inbox-badge");
  const unread = inboxItemsCache.filter((m) => !m.read).length;
  if (badge) {
    badge.style.display = unread > 0 ? "inline-block" : "none";
    badge.textContent = unread > 99 ? "99+" : String(unread);
  }
  if (!list) return;
  if (!inboxItemsCache.length) {
    list.innerHTML = `<div class="hint" style="padding:18px;text-align:center;">${t("noch_keine_proaktiven_nachrichten")}</div>`;
    return;
  }
  list.innerHTML = inboxItemsCache.map((m) => {
    const color = m.priority === "urgent" ? "#ef4444" : m.priority === "warn" ? "#f59e0b" : "#3fb950";
    const ts = m.created_at_unix ? new Date(m.created_at_unix * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : "";
    const hasMore = typeof m.preview === "string" && typeof m.body === "string" && m.preview.length < m.body.length;
    return `
      <div style="padding:10px 12px;border-radius:10px;border:1px solid var(--border);background:${m.read ? "transparent" : "rgba(255,255,255,0.04)"};display:flex;flex-direction:column;gap:5px;">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;">
          <div style="display:flex;align-items:center;gap:6px;font-size:12.5px;font-weight:600;color:var(--text);">
            <span style="width:7px;height:7px;border-radius:999px;background:${color};flex:0 0 auto;"></span>
            <span>${escapeHtml(m.title)}</span>
          </div>
          <span class="hint mono" style="font-size:10.5px;">${escapeHtml(m.source || "agent")}, ${escapeHtml(ts)}</span>
        </div>
        <div style="font-size:12px;color:var(--muted);line-height:1.45;white-space:pre-wrap;overflow-wrap:anywhere;">${escapeHtml(m.preview ?? m.body ?? "")}</div>
        ${hasMore ? `<div data-inbox-full="${escapeHtml(m.id)}" hidden style="font-size:12px;color:var(--muted);line-height:1.45;white-space:pre-wrap;overflow-wrap:anywhere;">${escapeHtml(m.body)}</div>
        <div><button class="btn ghost" style="height:24px;font-size:11px;padding:0 6px;" data-inbox-more="${escapeHtml(m.id)}" type="button" aria-expanded="false">${t("dyn_show_more")}</button></div>` : ""}
        <div style="display:flex;gap:6px;margin-top:2px;flex-wrap:wrap;">
          ${m.session_id ? `<button class="btn secondary" style="height:24px;font-size:11px;padding:0 8px;" data-inbox-open="${escapeHtml(m.session_id)}" data-inbox-id="${escapeHtml(m.id)}" type="button">${t("dyn_open_chat")}</button>` : ""}
          ${m.action_prompt ? `<button class="btn accent" style="height:24px;font-size:11px;padding:0 8px;" data-inbox-run="${escapeHtml(m.action_prompt)}" data-inbox-id="${escapeHtml(m.id)}" type="button">${t("run")}</button>` : ""}
          ${!m.read ? `<button class="btn ghost" style="height:24px;font-size:11px;padding:0 8px;" data-inbox-read="${escapeHtml(m.id)}" type="button">${t("dyn_mark_read")}</button>` : ""}
          <button class="btn ghost" style="height:24px;font-size:11px;padding:0 8px;margin-left:auto;color:var(--muted);" data-inbox-del="${escapeHtml(m.id)}" type="button">×</button>
        </div>
      </div>`;
  }).join("");
  list.querySelectorAll("[data-inbox-more]").forEach((b) => {
    b.onclick = () => {
      const full = list.querySelector(`[data-inbox-full="${b.dataset.inboxMore}"]`);
      if (!full) return;
      const open = full.hidden;
      full.hidden = !open;
      b.setAttribute("aria-expanded", open ? "true" : "false");
      b.textContent = open ? t("dyn_show_less") : t("dyn_show_more");
    };
  });
  list.querySelectorAll("[data-inbox-read]").forEach((b) => {
    b.onclick = async () => {
      await fetch("/api/inbox/" + encodeURIComponent(b.dataset.inboxRead) + "/read", { method: "POST" });
      await loadInbox();
    };
  });
  list.querySelectorAll("[data-inbox-del]").forEach((b) => {
    b.onclick = async () => {
      await fetch("/api/inbox/" + encodeURIComponent(b.dataset.inboxDel), { method: "DELETE" });
      await loadInbox();
    };
  });
  list.querySelectorAll("[data-inbox-open]").forEach((b) => {
    b.onclick = async () => {
      await fetch("/api/inbox/" + encodeURIComponent(b.dataset.inboxId) + "/read", { method: "POST" }).catch(() => {});
      $("inbox-drawer").style.display = "none";
      activateView("chat");
      await openSession(b.dataset.inboxOpen);
      await loadInbox();
    };
  });
  list.querySelectorAll("[data-inbox-run]").forEach((b) => {
    b.onclick = async () => {
      await fetch("/api/inbox/" + encodeURIComponent(b.dataset.inboxId) + "/read", { method: "POST" }).catch(() => {});
      $("inbox-drawer").style.display = "none";
      activateView("chat");
      $("prompt").value = b.dataset.inboxRun;
      $("chat-form").dispatchEvent(new Event("submit", { cancelable: true }));
      await loadInbox();
    };
  });
}
async function loadInbox() {
  try {
    const r = await fetch("/api/inbox");
    if (!r.ok) return;
    const d = await r.json();
    setInboxItemsCache(d.messages || []);
    renderInbox();
  } catch (e) {}
}
$("inbox-toggle")?.addEventListener("click", (ev) => {
  ev.stopPropagation();
  const dr = $("inbox-drawer");
  if (!dr) return;
  const open = dr.style.display !== "flex";
  dr.style.display = open ? "flex" : "none";
  if (open) loadInbox();
});
$("inbox-close")?.addEventListener("click", () => { if ($("inbox-drawer")) $("inbox-drawer").style.display = "none"; });
$("inbox-read-all")?.addEventListener("click", async () => {
  await fetch("/api/inbox/read-all", { method: "POST" });
  await loadInbox();
});
function startInboxStream() {
  try {
    const es = new EventSource("/api/inbox/stream");
    es.addEventListener("inbox", (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        setInboxItemsCache([msg, ...inboxItemsCache.filter((x) => x.id !== msg.id)].slice(0, 200));
        renderInbox();
        if (typeof Notification !== "undefined" && Notification.permission === "granted" && document.hidden) {
          new Notification("PrimeCortex: " + msg.title, { body: msg.preview ?? msg.body });
        }
      } catch {}
    });
  } catch (e) {}
}
loadInbox();
startInboxStream();

export { loadInbox, renderInbox, startInboxStream };
