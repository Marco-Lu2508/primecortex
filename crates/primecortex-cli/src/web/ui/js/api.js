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
