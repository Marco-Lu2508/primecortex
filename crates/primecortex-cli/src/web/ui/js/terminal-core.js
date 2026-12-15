// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $, activeTermId, runTermRenderHook } from "./state.js";
import { sendTermInput } from "./terminal-ws.js";

// ---- Persistent PTY Web Terminal (WebSocket Live Stream + ANSI Color Renderer) ----
const termBuffers = {};

const ANSI_COLORS = {
  30: "#55524d", 31: "#e06c75", 32: "#8cc265", 33: "#e5c07b",
  34: "#61afef", 35: "#c678dd", 36: "#56b6c2", 37: "#e6e2da",
  90: "#7f7a72", 91: "#ff7b86", 92: "#a6e27a", 93: "#ffd88a",
  94: "#7cc2ff", 95: "#dd92f5", 96: "#70d6e3", 97: "#ffffff",
};
function ansiToHtml(raw) {
  const clean = (raw || "")
    .replace(/\r\n/g, "\n")
    .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "")
    .replace(/\x1b[()*+][0-9A-Za-z]/g, "")
    .replace(/\x1b[=>]/g, "")
    .replace(/\x1b\[[0-9;?]*[A-LN-Za-ln-z]/g, "");
  let out = "", fg = null, bold = false, dim = false, underline = false;
  const re = /\x1b\[([0-9;]*)m/g;
  let last = 0, m;
  const emit = (txt) => {
    if (!txt) return;
    const esc = escapeHtml(txt);
    if (!fg && !bold && !dim && !underline) { out += esc; return; }
    const styles = [];
    if (fg) styles.push(`color:${fg}`);
    if (bold) styles.push("font-weight:600");
    if (dim) styles.push("opacity:0.65");
    if (underline) styles.push("text-decoration:underline");
    out += `<span style="${styles.join(";")}">${esc}</span>`;
  };
  while ((m = re.exec(clean)) !== null) {
    emit(clean.slice(last, m.index));
    last = re.lastIndex;
    const codes = (m[1] || "0").split(";").map((n) => parseInt(n, 10) || 0);
    for (const c of codes) {
      if (c === 0) { fg = null; bold = false; dim = false; underline = false; }
      else if (c === 1) bold = true;
      else if (c === 2) dim = true;
      else if (c === 4) underline = true;
      else if (c === 22) { bold = false; dim = false; }
      else if (c === 24) underline = false;
      else if (c === 39) fg = null;
      else if (ANSI_COLORS[c]) fg = ANSI_COLORS[c];
    }
  }
  emit(clean.slice(last));
  return out;
}
// ---- Fullscreen VT100 Alternate Screenbuffer (vim / htop / top / nano / less) + Raw Keys ----
class VT100Screen {
  constructor(cols = 120, rows = 30) {
    this.cols = cols; this.rows = rows;
    this.altActive = false;
    this.reset();
  }
  reset() {
    this.grid = Array.from({ length: this.rows }, () =>
      Array.from({ length: this.cols }, () => ({ ch: " ", fg: null, bg: null, bold: false, rev: false }))
    );
    this.cx = 0; this.cy = 0;
    this.fg = null; this.bg = null; this.bold = false; this.rev = false;
    this.esc = "";
  }
  scrollUp() {
    this.grid.shift();
    this.grid.push(Array.from({ length: this.cols }, () => ({ ch: " ", fg: null, bg: null, bold: false, rev: false })));
  }
  putChar(ch) {
    if (this.cx >= this.cols) { this.cx = 0; this.cy++; }
    if (this.cy >= this.rows) { this.scrollUp(); this.cy = this.rows - 1; }
    this.grid[this.cy][this.cx] = { ch, fg: this.fg, bg: this.bg, bold: this.bold, rev: this.rev };
    this.cx++;
  }
  feed(chunk) {
    const s = this.esc + (chunk || "");
    this.esc = "";
    let i = 0;
    while (i < s.length) {
      const c = s[i];
      if (c === "\x1b") {
        if (i + 1 >= s.length) { this.esc = s.slice(i); break; }
        const n = s[i + 1];
        if (n === "[") {
          let j = i + 2;
          while (j < s.length && !/[A-Za-z@]/.test(s[j])) j++;
          if (j >= s.length) { this.esc = s.slice(i); break; }
          const body = s.slice(i + 2, j);
          const cmd = s[j];
          this.handleCsi(body, cmd);
          i = j + 1;
          continue;
        } else if (n === "]") {
          const bel = s.indexOf("\x07", i + 2);
          const st = s.indexOf("\x1b\\", i + 2);
          const end = bel >= 0 ? bel + 1 : (st >= 0 ? st + 2 : -1);
          if (end < 0) { this.esc = s.slice(i); break; }
          i = end; continue;
        } else if (n === "(" || n === ")" || n === "*" || n === "+") {
          if (i + 2 >= s.length) { this.esc = s.slice(i); break; }
          i += 3; continue;
        } else if (n === "=") {
          this.altActive = true;
          i += 2; continue;
        } else if (n === ">") {
          i += 2; continue;
        }
        i += 2; continue;
      }
      if (c === "\r") { this.cx = 0; }
      else if (c === "\n") { this.cy++; if (this.cy >= this.rows) { this.scrollUp(); this.cy = this.rows - 1; } }
      else if (c === "\b") { this.cx = Math.max(0, this.cx - 1); }
      else if (c === "\t") { this.cx = Math.min(this.cols - 1, (Math.floor(this.cx / 8) + 1) * 8); }
      else if (c >= " ") { this.putChar(c); }
      i++;
    }
  }
  handleCsi(body, cmd) {
    if (body.startsWith("?")) {
      const codes = body.slice(1).split(";");
      if (codes.some((k) => k === "1049" || k === "47" || k === "1047" || k === "1")) {
        if (cmd === "h" && (codes.includes("1049") || codes.includes("47") || codes.includes("1047") || codes.includes("1"))) {
          if (!this.altActive) this.reset();
          this.altActive = true;
        } else if (cmd === "l" && (codes.includes("1049") || codes.includes("47") || codes.includes("1047") || codes.includes("1"))) {
          this.altActive = false;
        }
      }
      return;
    }
    const nums = body ? body.split(";").map((x) => parseInt(x, 10) || 0) : [];
    const p1 = nums[0] || 0, p2 = nums[1] || 0;
    if (cmd === "H" || cmd === "f") {
      this.altActive = true;
      this.cy = Math.max(0, Math.min(this.rows - 1, (p1 || 1) - 1));
      this.cx = Math.max(0, Math.min(this.cols - 1, (p2 || 1) - 1));
    } else if (cmd === "d") {
      this.cy = Math.max(0, Math.min(this.rows - 1, (p1 || 1) - 1));
    } else if (cmd === "G") {
      this.cx = Math.max(0, Math.min(this.cols - 1, (p1 || 1) - 1));
    } else if (cmd === "A") this.cy = Math.max(0, this.cy - (p1 || 1));
    else if (cmd === "B") this.cy = Math.min(this.rows - 1, this.cy + (p1 || 1));
    else if (cmd === "C") this.cx = Math.min(this.cols - 1, this.cx + (p1 || 1));
    else if (cmd === "D") this.cx = Math.max(0, this.cx - (p1 || 1));
    else if (cmd === "J") {
      if (p1 === 2 || p1 === 3) { this.altActive = true; this.reset(); }
      else if (p1 === 0) {
        for (let x = this.cx; x < this.cols; x++) this.grid[this.cy][x] = { ch: " ", fg: null, bg: null, bold: false, rev: false };
        for (let y = this.cy + 1; y < this.rows; y++)
          for (let x = 0; x < this.cols; x++) this.grid[y][x] = { ch: " ", fg: null, bg: null, bold: false, rev: false };
      }
    } else if (cmd === "K") {
      const start = p1 === 1 ? 0 : (p1 === 2 ? 0 : this.cx);
      const end = p1 === 1 ? this.cx + 1 : this.cols;
      for (let x = start; x < end; x++) this.grid[this.cy][x] = { ch: " ", fg: null, bg: null, bold: false, rev: false };
    } else if (cmd === "m") {
      const codes = nums.length ? nums : [0];
      for (const c of codes) {
        if (c === 0) { this.fg = null; this.bg = null; this.bold = false; this.rev = false; }
        else if (c === 1) this.bold = true;
        else if (c === 7) this.rev = true;
        else if (c === 22) this.bold = false;
        else if (c === 27) this.rev = false;
        else if (c === 39) this.fg = null;
        else if (c === 49) this.bg = null;
        else if (ANSI_COLORS[c]) this.fg = ANSI_COLORS[c];
        else if (c >= 40 && c <= 47) this.bg = ANSI_COLORS[c - 10] || null;
      }
    }
  }
  toHtml() {
    let lines = [];
    for (let y = 0; y < this.rows; y++) {
      let line = "";
      for (let x = 0; x < this.cols; x++) {
        const cell = this.grid[y][x];
        const isCur = y === this.cy && x === this.cx;
        const ch = escapeHtml(cell.ch);
        if (isCur) {
          line += `<span style="background:var(--accent);color:#121110;">${ch}</span>`;
        } else if (cell.rev || cell.fg || cell.bg || cell.bold) {
          const st = [];
          const effFg = cell.rev ? (cell.bg || "#121110") : cell.fg;
          const effBg = cell.rev ? (cell.fg || "#e6e2da") : cell.bg;
          if (effFg) st.push(`color:${effFg}`);
          if (effBg) st.push(`background:${effBg}`);
          if (cell.bold) st.push("font-weight:600");
          line += `<span style="${st.join(";")}">${ch}</span>`;
        } else {
          line += ch;
        }
      }
      lines.push(line);
    }
    return lines.join("\n");
  }
}
const termScreens = {};
function getTermScreen(id) {
  if (!termScreens[id]) termScreens[id] = new VT100Screen(120, 32);
  return termScreens[id];
}
function renderTermOutput() {
  const out = $("term-output");
  if (!out || !activeTermId) return;
  const scr = getTermScreen(activeTermId);
  if (scr.altActive) {
    out.style.whiteSpace = "pre";
    out.innerHTML = scr.toHtml();
    if ($("term-mode-badge")) $("term-mode-badge").textContent = "Fullscreen TUI (raw keys active)";
  } else {
    out.style.whiteSpace = "pre-wrap";
    out.innerHTML = ansiToHtml(termBuffers[activeTermId] || "");
    out.scrollTop = out.scrollHeight;
  }
  runTermRenderHook();
}
function appendTermChunk(id, chunk) {
  if (!chunk) return;
  const scr = getTermScreen(id);
  scr.feed(chunk);
  if (!scr.altActive) {
    termBuffers[id] = (termBuffers[id] || "") + chunk;
    if (termBuffers[id].length > 90000) termBuffers[id] = termBuffers[id].slice(-65000);
  }
  if (id === activeTermId) renderTermOutput();
}
$("term-output")?.addEventListener("focus", () => {
  if ($("term-mode-badge") && (!activeTermId || !getTermScreen(activeTermId).altActive)) {
    $("term-mode-badge").textContent = "Raw keyboard active (Esc / Tab / Arrows / Ctrl+C)";
  }
});
$("term-output")?.addEventListener("blur", () => {
  if ($("term-mode-badge") && (!activeTermId || !getTermScreen(activeTermId).altActive)) {
    $("term-mode-badge").textContent = "Click terminal for raw keys (vim/htop)";
  }
});
$("term-output")?.addEventListener("keydown", (e) => {
  if (!activeTermId) return;
  if (e.metaKey && (e.key === "c" || e.key === "v")) return;
  e.preventDefault();
  let seq = null;
  if (e.ctrlKey && e.key.length === 1) {
    const code = e.key.toUpperCase().charCodeAt(0) - 64;
    if (code >= 1 && code <= 26) seq = String.fromCharCode(code);
  } else if (e.key === "Enter") seq = "\r";
  else if (e.key === "Backspace") seq = "\x7f";
  else if (e.key === "Tab") seq = "\t";
  else if (e.key === "Escape") seq = "\x1b";
  else if (e.key === "ArrowUp") seq = "\x1b[A";
  else if (e.key === "ArrowDown") seq = "\x1b[B";
  else if (e.key === "ArrowRight") seq = "\x1b[C";
  else if (e.key === "ArrowLeft") seq = "\x1b[D";
  else if (e.key === "Home") seq = "\x1b[H";
  else if (e.key === "End") seq = "\x1b[F";
  else if (e.key === "PageUp") seq = "\x1b[5~";
  else if (e.key === "PageDown") seq = "\x1b[6~";
  else if (e.key === "Delete") seq = "\x1b[3~";
  else if (e.key.length === 1) seq = e.key;
  if (seq) sendTermInput(seq);
});

export { ANSI_COLORS, VT100Screen, ansiToHtml, appendTermChunk, getTermScreen, renderTermOutput, termBuffers, termScreens };
