// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $, canvasArtifactsCache, setCanvasArtifactsCache } from "./state.js";

// Split Canvas (Pages & Presentations)
async function loadSplitCanvas() {
  try {
    const res = await fetch("/api/canvas");
    if (!res.ok) return;
    const d = await res.json();
    setCanvasArtifactsCache(d.artifacts || []);
    const sel = $("split-canvas-select");
    const frame = $("split-canvas-frame");
    const empty = $("split-canvas-empty");
    if (!sel) return;
    sel.innerHTML = canvasArtifactsCache.map((a) => `<option value="${escapeHtml(a.id)}">${escapeHtml(a.title)} (${escapeHtml(a.kind)})</option>`).join("");
    if (canvasArtifactsCache.length) {
      const latest = canvasArtifactsCache[canvasArtifactsCache.length - 1];
      sel.value = latest.id;
      if (frame) { frame.removeAttribute("srcdoc"); frame.src = `/ui/canvas/${encodeURIComponent(latest.id)}`; frame.style.display = "block"; }
      if (empty) empty.style.display = "none";
    } else {
      if (frame) frame.style.display = "none";
      if (empty) empty.style.display = "flex";
    }
  } catch (e) {}
}
$("split-canvas-select")?.addEventListener("change", () => {
  const id = $("split-canvas-select")?.value;
  const art = canvasArtifactsCache.find((a) => a.id === id);
  const frame = $("split-canvas-frame");
  if (art && frame) { frame.removeAttribute("srcdoc"); frame.src = `/ui/canvas/${encodeURIComponent(art.id)}`; }
});
$("split-canvas-refresh")?.addEventListener("click", loadSplitCanvas);

export { loadSplitCanvas };
