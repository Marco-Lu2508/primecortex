import { t } from "./i18n.js";

// Shared authenticated API helper for the web UI.
// Behaves like the patched window.fetch in auth-overlay.js: same-origin
// /api/ and /v1/ calls carry credentials by default. Delegating through
// window.fetch at call time picks up the auth-overlay patch (401 login
// modal) when it is installed, and stays correct before it loads.
export async function apiFetch(input, init) {
  const url = typeof input === "string" ? input : (input && input.url) || "";
  const isApi = url.startsWith("/api/") || url.startsWith("/v1/");
  const opts = isApi && !(init && init.credentials)
    ? Object.assign({}, init || {}, { credentials: "same-origin" })
    : init;
  return window.fetch(input, opts);
}

// Mint a single-use scoped WebSocket ticket right before connecting
// (T8A removed the global `?token=` credential; `ticket=` tickets
// are bound to one surface and expire after 60s). `live` tickets
// come from their own endpoint with the same ticket shape.
// Returns the ticket string; throws when the mint fails so callers
// skip the connect instead of opening an unauthenticated socket.
export async function wsTicket(scope) {
  const res = scope === "live"
    ? await apiFetch("/api/live/ticket", { method: "POST" })
    : await apiFetch("/api/ws-ticket", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ scope }),
      });
  if (!res.ok) throw new Error(t("dyn_ws_ticket_failed", res.status));
  const d = await res.json();
  if (!d.ticket) throw new Error(t("dyn_ws_ticket_empty"));
  return d.ticket;
}

// Full ws(s) URL for an API path with a freshly minted ticket
// attached. Every (re)connect must call this again — tickets are
// single-use.
export async function ticketedWsUrl(scope, path) {
  const ticket = await wsTicket(scope);
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${location.host}${path}?ticket=${encodeURIComponent(ticket)}`;
}
