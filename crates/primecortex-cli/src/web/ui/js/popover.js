// Keeps the popovers of the message box inside the visible chat area: the
// box is in the middle of the start page, at the bottom of a chat, and
// narrow beside the side panel.
import { $ } from "./state.js";

const GAP = 8;

/** Where a popover of `size` fits best around `button` inside `area`.
 * `box` is the rectangle its offsets refer to. All in CSS pixels. */
function popoverPlace(size, button, area, box) {
  const above = button.top - area.top - 2 * GAP;
  const below = area.bottom - button.bottom - 2 * GAP;
  const up = size.height <= above || above >= below;
  const width = Math.min(size.width, area.right - area.left - 2 * GAP);
  const wanted = size.alignRight ? button.right - width : button.left;
  const left = Math.max(area.left + GAP, Math.min(wanted, area.right - GAP - width));
  return {
    left: left - box.left,
    width,
    maxHeight: Math.max(120, up ? above : below),
    ...(up ? { bottom: box.bottom - button.top + GAP } : { top: button.bottom - box.top + GAP }),
  };
}

function place(pop, button, alignRight) {
  const main = pop.closest(".main");
  const box = pop.offsetParent;
  if (!main || !box || !button) return;
  pop.style.cssText = "";
  const m = main.getBoundingClientRect();
  const head = main.querySelector(".topbar")?.getBoundingClientRect();
  const area = { left: m.left, right: m.right, bottom: m.bottom, top: head?.height ? head.bottom : m.top };
  const size = { width: pop.offsetWidth, height: pop.offsetHeight, alignRight };
  const at = popoverPlace(size, button.getBoundingClientRect(), area, box.getBoundingClientRect());
  const px = (v) => (v === undefined ? "auto" : `${Math.round(v)}px`);
  Object.assign(pop.style, {
    left: px(at.left), right: "auto", top: px(at.top), bottom: px(at.bottom),
    width: px(at.width), minWidth: "0", maxWidth: "none", maxHeight: px(at.maxHeight), overflowY: "auto",
  });
}

for (const [popId, buttonId, alignRight] of [
  ["model-picker-popover", "model-control-btn", true],
  ["approval-popover", "approval-mode-btn", false],
  ["pc-plus-popover", "attach-mention", false],
]) {
  const pop = $(popId);
  if (!pop) continue;
  let open = false;
  const update = () => { if (pop.classList.contains("open")) place(pop, $(buttonId), alignRight); };
  new MutationObserver(() => {
    const now = pop.classList.contains("open");
    if (now && !open) update();
    open = now;
  }).observe(pop, { attributes: true, attributeFilter: ["class"] });
  // Its content arrives later, and the side panel can open meanwhile.
  new MutationObserver(update).observe(pop, { childList: true, subtree: true });
  if (pop.closest(".main")) new ResizeObserver(update).observe(pop.closest(".main"));
}

export { popoverPlace };
