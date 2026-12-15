// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { scheduleSplitBrowserResize } from "./split-browser-a.js";
import { $ } from "./state.js";

// Drag-resize handle between Chat and Split-Pane
(() => {
  const handle = $("split-resizer");
  const insp = $("codeg-inspector");
  if (!handle || !insp) return;
  let dragging = false;
  handle.addEventListener("mousedown", (e) => {
    e.preventDefault();
    dragging = true;
    handle.classList.add("dragging");
    document.body.style.userSelect = "none";
  });
  window.addEventListener("mousemove", (e) => {
    if (!dragging) return;
    const w = Math.max(380, Math.min(window.innerWidth * 0.72, window.innerWidth - e.clientX));
    insp.style.setProperty("--split-width", Math.round(w) + "px");
  });
  window.addEventListener("mouseup", () => {
    if (!dragging) return;
    dragging = false;
    handle.classList.remove("dragging");
    document.body.style.userSelect = "";
    scheduleSplitBrowserResize();
  });
})();

