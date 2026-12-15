// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { $, transcript } from "./state.js";

function escapeHtml(s) {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;")
    .replace(/`/g, "&#96;");
}

// Only http(s) or path-relative URLs may reach href/src attributes (C11).
function safeUrl(url) {
  const u = String(url ?? "").trim();
  if (!u) return "#";
  if (/^(?:https?:)?\/\//i.test(u)) return u; // absolute http(s) or protocol-relative
  if (u.startsWith("/") && !u.startsWith("//")) return u; // root-relative
  if (/^(?:\.\.?\/|#|\?)/.test(u)) return u; // relative / fragment / query
  if (/^[a-z][a-z0-9+.-]*:/i.test(u)) return "#"; // any other scheme
  return u; // plain relative path
}

function highlightCode(escaped) {
  return escaped.replace(
    /(&quot;(?:\\.|(?!&quot;).)*&quot;|\/\/[^\n]*|\b(?:fn|let|mut|pub|struct|enum|impl|use|mod|async|await|return|if|else|match|for|while|loop|def|class|import|from|const|function|export)\b)/g,
    (m) => {
      if (m.startsWith("&quot;")) return `<span class="tok-str">${m}</span>`;
      if (m.startsWith("//")) return `<span class="tok-cm">${m}</span>`;
      return `<span class="tok-kw">${m}</span>`;
    }
  );
}

function renderMarkdown(text) {
  const blocks = [];
  // escapeHtml now escapes backticks (C11); fence/inline-code matching
  // below needs literal backticks, so park them behind a private-use
  // sentinel across the escape step and restore right after.
  const BT = "\uE000";
  let raw = escapeHtml((text || "").replace(/`/g, BT)).replaceAll(BT, "`");
  raw = raw.replace(/```([\w-]*)\n([\s\S]*?)```\n?/g, (_, lang, code) => {
    const idx = blocks.length;
    const label = lang || "code";
    blocks.push(
      `<div class="code-block"><div class="code-head"><span>${label}</span><button type="button" class="copy-btn" data-copy-idx="${idx}">Copy</button></div><pre><code>${highlightCode(code.replace(/\n$/, ""))}</code></pre></div>`
    );
    return `@@CODE_${idx}@@`;
  });
  raw = raw.replace(/```([\w-]*)\n([\s\S]*)$/g, (_, lang, code) => {
    const idx = blocks.length;
    const label = lang || "code";
    blocks.push(
      `<div class="code-block"><div class="code-head"><span>${label}</span><button type="button" class="copy-btn" data-copy-idx="${idx}">Copy</button></div><pre><code>${highlightCode(code.replace(/\n$/, ""))}</code></pre></div>`
    );
    return `@@CODE_${idx}@@`;
  });
  raw = raw.replace(/`([^`\n]+)`/g, "<code>$1</code>");
  raw = raw.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  raw = raw.replace(/\n/g, "<br>");
  raw = raw.replace(/@@CODE_(\d+)@@/g, (_, i) => blocks[Number(i)]);
  return raw;
}

// Delegated copy handler (was a global copyCodeBlock + inline onclick).
transcript?.addEventListener("click", (ev) => {
  const btn = ev.target.closest?.(".copy-btn");
  if (!btn) return;
  const code = btn.closest(".code-block")?.querySelector("code")?.textContent || "";
  if (navigator.clipboard) navigator.clipboard.writeText(code).catch(() => {});
  btn.textContent = "Copied";
  setTimeout(() => { btn.textContent = "Copy"; }, 1200);
});

function hideHero() {
  const hero = $("empty-hero");
  if (hero) hero.style.display = "none";
  document.querySelectorAll(".empty-session-note").forEach((el) => el.remove());
}

function addMsg(role, text, extraClass) {
  if (!extraClass) hideHero();
  const d = document.createElement("div");
  d.className = "msg " + role + (extraClass ? " " + extraClass : "");
  if (role === "assistant") d.innerHTML = renderMarkdown(text);
  else d.textContent = text;
  if (role === "user") {
    const row = document.createElement("div");
    row.className = "msg-row";
    row.appendChild(d);
    transcript.appendChild(row);
  } else {
    transcript.appendChild(d);
  }
  transcript.scrollTop = transcript.scrollHeight;
  return d;
}

export { addMsg, escapeHtml, hideHero, highlightCode, renderMarkdown, safeUrl };
