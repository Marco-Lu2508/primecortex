// DOM-free sanitizers (finding C11): safe to import from Node tests.
// escapeHtml escapes the six HTML-significant characters (& < > " ' `).
export function escapeHtml(s) {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;")
    .replace(/`/g, "&#96;");
}

// Only http(s) or path-relative URLs may reach href/src attributes.
// Validation goes through the WHATWG URL parser (the same parser the
// browser uses for href assignment): it removes tab/newline anywhere
// and strips leading C0 controls/spaces before reading the scheme, so
// "java\tscript:..." or "\u0001javascript:..." parse as javascript:
// and are blocked. Relative inputs resolve against the base and parse
// as http(s), so they stay allowed with their original text preserved.
export function safeUrl(url) {
  const u = String(url ?? "");
  if (!u.trim()) return "#";
  const base = (typeof location !== "undefined" && location.href) || "http://localhost/";
  try {
    const parsed = new URL(u, base);
    if (parsed.protocol === "http:" || parsed.protocol === "https:") return u;
  } catch (_) {
    // Unparseable even with a base: block.
  }
  return "#";
}
