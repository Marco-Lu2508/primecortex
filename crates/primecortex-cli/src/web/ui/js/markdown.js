// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml, safeUrl } from "./sanitize.js";
import { $, transcript } from "./state.js";

// escapeHtml and safeUrl live in ./sanitize.js (DOM-free, Node-testable)
// and are re-exported below so existing imports from markdown.js hold.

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

/** Emphasis and links of one line that is escaped already. */
function renderInline(line) {
  return line
    .replace(/\[([^\]\n]+)\]\(((?:https?:\/\/)[^\s()]*(?:\([^\s()]*\)[^\s()]*)*)\)/g, (all, label, url) => {
      const plain = url.replaceAll("&amp;", "&");
      return /@@CODE_|&(?!amp;)/.test(url) || safeUrl(plain) === "#" ? all
        : `<a href="${escapeHtml(plain).replaceAll("*", "%2A")}" target="_blank" rel="noopener noreferrer">${label}</a>`;
    })
    .replace(/\*\*(?!\s)(.+?)\*\*/g, "<strong>$1</strong>")
    .replace(/(^|[^\w*])\*(?![\s*])([^*]*[^\s*])\*(?![\w*])/g, "$1<em>$2</em>");
}

const LIST_ITEM = /^(\s*)([-*+•]|\d{1,9}[.)])\s+(.*)$/;
const TABLE_RULE = /^\s*\|?\s*:?-{2,}:?\s*(\|\s*:?-{2,}:?\s*)*\|?\s*$/;
const cells = (line) => line.trim().replace(/^\||\|$/g, "").split("|").map((c) => renderInline(c.trim()));

/** Items from `at` on that are indented at least as far as the first one. */
function renderList(lines, at) {
  const [, lead, mark] = LIST_ITEM.exec(lines[at]);
  const depth = lead.length;
  const numbered = /\d/.test(mark);
  const items = [];
  while (at < lines.length) {
    const m = LIST_ITEM.exec(lines[at]);
    // One empty line between two items does not end the list.
    if (!m && !lines[at].trim() && LIST_ITEM.exec(lines[at + 1] ?? "")?.[1].length >= depth) { at++; continue; }
    if (!m || m[1].length < depth) break;
    if (m[1].length > depth + 1) {
      const [html, next] = renderList(lines, at);
      items[items.length - 1] += html;
      at = next;
      continue;
    }
    if (/\d/.test(m[2]) !== numbered) break;
    items.push(renderInline(m[3]));
    at++;
  }
  const start = numbered && parseInt(mark, 10) !== 1 ? ` start="${parseInt(mark, 10)}"` : "";
  const tag = numbered ? "ol" : "ul";
  return [`<${tag}${start}>${items.map((i) => `<li>${i}</li>`).join("")}</${tag}>`, at];
}

/** Lists, headings and tables; every other line keeps its break. */
function renderBlocks(raw) {
  const lines = raw.split("\n");
  let out = "";
  let inText = false;
  for (let at = 0; at < lines.length;) {
    const line = lines[at];
    const heading = /^(#{1,6})\s+(.+?)\s*#*$/.exec(line);
    let block = "";
    if (LIST_ITEM.test(line)) [block, at] = renderList(lines, at);
    else if (heading) { block = `<div class="md-h md-h${Math.min(heading[1].length, 4)}" role="heading" aria-level="${heading[1].length}">${renderInline(heading[2])}</div>`; at++; }
    else if (line.includes("|") && TABLE_RULE.test(lines[at + 1] ?? "") && lines[at + 1].includes("|")) {
      const head = cells(line);
      const rows = [];
      for (at += 2; at < lines.length && lines[at].includes("|"); at++) rows.push(cells(lines[at]));
      block = `<table><thead><tr>${head.map((c) => `<th>${c}</th>`).join("")}</tr></thead><tbody>${rows.map((r) => `<tr>${r.map((c) => `<td>${c}</td>`).join("")}</tr>`).join("")}</tbody></table>`;
    }
    if (block) {
      out += block;
      inText = false;
      // The block brings its own distance.
      if (at < lines.length && !lines[at].trim()) at++;
      continue;
    }
    // A blank line right before a block is distance as well.
    const next = lines[at + 1] ?? "";
    if (!line.trim() && (LIST_ITEM.test(next) || /^#{1,6}\s/.test(next))) { at++; continue; }
    out += (inText ? "<br>" : "") + renderInline(line);
    inText = true;
    at++;
  }
  return out;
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
  // Inline code is parked as well: stars and links in it are just text.
  raw = raw.replace(/`([^`\n]+)`/g, (_, code) => `@@CODE_${blocks.push(`<code>${code}</code>`) - 1}@@`);
  raw = renderBlocks(raw);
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
