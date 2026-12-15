// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { $, activeSplitTab, activeTermId, setActiveTermId, wrapTermRender } from "./state.js";
import { ansiToHtml, getTermScreen, termBuffers } from "./terminal-core.js";
import { loadTerminalSessions, sendTermInput } from "./terminal-ws.js";

// Split Terminal quick mirror
async function openSplitTerminalSession() {
  const res = await fetch("/api/terminal/open", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ rows: 28, cols: 90 }),
  });
  if (res.ok) {
    const d = await res.json();
    setActiveTermId(d.session?.id || activeTermId);
    await syncSplitTerminal();
  }
}
async function syncSplitTerminal() {
  if (typeof loadTerminalSessions === "function") await loadTerminalSessions();
  const out = $("split-term-out");
  if (out && activeTermId) {
    if ($("split-term-status")) $("split-term-status").textContent = `Shell: ${activeTermId}`;
    out.innerHTML = ansiToHtml(termBuffers[activeTermId] || "");
    out.scrollTop = out.scrollHeight;
  }
}
wrapTermRender(() => {
  const out = $("split-term-out");
  if (out && activeTermId && activeSplitTab === "terminal") {
    const scr = getTermScreen(activeTermId);
    out.style.whiteSpace = scr.altActive ? "pre" : "pre-wrap";
    out.innerHTML = scr.altActive ? scr.toHtml() : ansiToHtml(termBuffers[activeTermId] || "");
    if (!scr.altActive) out.scrollTop = out.scrollHeight;
  }
});
$("split-term-open")?.addEventListener("click", openSplitTerminalSession);
$("split-term-ctrlc")?.addEventListener("click", () => { if (activeTermId) sendTermInput("\x03"); });
$("split-term-form")?.addEventListener("submit", async (e) => {
  e.preventDefault();
  const inp = $("split-term-in");
  if (!inp) return;
  if (!activeTermId) await openSplitTerminalSession();
  const cmd = inp.value;
  inp.value = "";
  if (activeTermId) sendTermInput(cmd + "\n");
});

export { openSplitTerminalSession, syncSplitTerminal };
