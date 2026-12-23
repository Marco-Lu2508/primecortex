(() => {
  const KEY = Symbol.for("pc.annotate");
  const cssText = "position:fixed;z-index:2147483647;font:13px system-ui,sans-serif;color:#111";
  let host = window[KEY];
  if (host && host.isConnected) { host.remove(); window[KEY] = null; return "off"; }
  host = document.createElement("div");
  host.id = "pc-annotate-root";
  host.style.cssText = cssText + ";inset:0;pointer-events:none";
  const shadow = host.attachShadow({ mode: "closed" });
  const style = document.createElement("style");
  style.textContent = [
    ".box{position:absolute;border:2px solid #d97a4a;background:rgba(217,122,74,.12);pointer-events:none}",
    ".panel{position:absolute;right:12px;bottom:12px;width:300px;background:#fff;border:1px solid #ccc;border-radius:12px;padding:10px;pointer-events:auto;box-shadow:0 8px 24px rgba(0,0,0,.25)}",
    ".panel textarea{width:100%;box-sizing:border-box;height:64px}",
    ".row{display:flex;gap:6px;flex-wrap:wrap;margin-top:6px}",
    "button{border:1px solid #bbb;background:#f5f5f5;border-radius:999px;padding:4px 10px;cursor:pointer}",
    ".hint{position:absolute;left:12px;top:12px;background:#111;color:#fff;border-radius:999px;padding:4px 10px}",
    "label{display:block;font-size:11px;margin-top:6px}",
    "input,select{width:100%;box-sizing:border-box}",
  ].join("\n");
  shadow.appendChild(style);
  const hint = document.createElement("div"); hint.className = "hint"; hint.textContent = "Annotate: click an element or drag an area. Esc cancels.";
  const box = document.createElement("div"); box.className = "box"; box.style.display = "none";
  const panel = document.createElement("div"); panel.className = "panel"; panel.style.display = "none";
  const info = document.createElement("div");
  const comment = document.createElement("textarea"); comment.placeholder = "Describe the change you want…";
  const adjustWrap = document.createElement("div");
  const saveBtn = document.createElement("button"); saveBtn.textContent = "Save";
  const cancelBtn = document.createElement("button"); cancelBtn.textContent = "Cancel";
  const adjustBtn = document.createElement("button"); adjustBtn.textContent = "Adjust";
  const row = document.createElement("div"); row.className = "row";
  row.append(saveBtn, cancelBtn, adjustBtn);
  panel.append(info, comment, adjustWrap, row);
  shadow.append(box, hint, panel);
  document.documentElement.appendChild(host);
  window[KEY] = host;
  let target = null;
  let adjustments = [];
  let originals = new Map();
  function showBox(rect) { box.style.display = "block"; box.style.left = rect.x + "px"; box.style.top = rect.y + "px"; box.style.width = rect.width + "px"; box.style.height = rect.height + "px"; }
  function computed(el, prop) { return getComputedStyle(el).getPropertyValue(prop); }
  function buildAdjust(el) {
    adjustWrap.textContent = "";
    adjustments = [];
    const add = (label, reference, get, set, control) => {
      const wrap = document.createElement("label"); wrap.textContent = label;
      wrap.appendChild(control);
      adjustWrap.appendChild(wrap);
      const apply = () => {
        const value = control.value;
        const oldValue = get();
        set(value);
        const found = adjustments.find((a) => a.reference === reference);
        if (found) found.newValue = value; else adjustments.push({ label, reference, oldValue, newValue: value });
        showBox(el.getBoundingClientRect());
      };
      control.addEventListener("input", apply);
      control.addEventListener("change", apply);
    };
    const color = document.createElement("input"); color.type = "color";
    const rgb = computed(el, "color");
    const hex = (() => { const m = rgb.match(/\d+/g); if (!m) return "#000000"; return "#" + m.slice(0,3).map((n) => (+n).toString(16).padStart(2,"0")).join(""); })();
    color.value = hex;
    originals.set("color", el.style.color);
    add("Text colour", "color", () => rgb, (v) => { el.style.color = v; }, color);
    const bg = document.createElement("input"); bg.type = "color"; bg.value = "#ffffff";
    originals.set("background-color", el.style.backgroundColor);
    add("Background", "background-color", () => computed(el, "background-color"), (v) => { el.style.backgroundColor = v; }, bg);
    const size = document.createElement("input"); size.type = "range"; size.min = "10"; size.max = "40"; size.value = parseInt(computed(el, "font-size"), 10) || 16;
    originals.set("font-size", el.style.fontSize);
    add("Font size (px)", "font-size", () => computed(el, "font-size"), (v) => { el.style.fontSize = v + "px"; }, size);
    const pad = document.createElement("input"); pad.type = "range"; pad.min = "0"; pad.max = "48"; pad.value = parseInt(computed(el, "padding-top"), 10) || 0;
    originals.set("padding", el.style.padding);
    add("Padding (px)", "padding", () => computed(el, "padding"), (v) => { el.style.padding = v + "px"; }, pad);
    const text = document.createElement("input"); text.type = "text"; text.value = (el.innerText || "").trim().slice(0, 80);
    originals.set("text", el.firstChild && el.firstChild.nodeType === 3 ? el.firstChild.nodeValue : "");
    add("Text", "text", () => (el.innerText || "").trim(), (v) => { if (el.firstChild && el.firstChild.nodeType === 3) el.firstChild.nodeValue = v; }, text);
  }
  function restore() {
    if (!target) return;
    for (const [prop, val] of originals) {
      if (prop === "text") { if (target.firstChild && target.firstChild.nodeType === 3) target.firstChild.nodeValue = val; }
      else if (prop === "padding") target.style.padding = val;
      else target.style.setProperty(prop, val);
    }
    originals.clear();
  }
  function openFor(el, rect) {
    target = el;
    const r = rect || el.getBoundingClientRect();
    showBox({ x: r.left, y: r.top, width: r.width, height: r.height });
    info.textContent = el.tagName.toLowerCase() + " — " + ((el.innerText || "").trim().replace(/\s+/g, " ").slice(0, 80));
    panel.style.display = "block";
    comment.focus();
  }
  let drag = null;
  const onMove = (e) => {
    if (drag) { showBox({ x: Math.min(drag.x, e.clientX), y: Math.min(drag.y, e.clientY), width: Math.abs(e.clientX - drag.x), height: Math.abs(e.clientY - drag.y) }); return; }
    const el = document.elementFromPoint(e.clientX, e.clientY);
    if (el && el !== host) { const r = el.getBoundingClientRect(); showBox({ x: r.left, y: r.top, width: r.width, height: r.height }); }
  };
  const onDown = (e) => {
    if (e.target === host) return;
    drag = { x: e.clientX, y: e.clientY };
  };
  const onUp = (e) => {
    if (!drag) return;
    const rect = { left: Math.min(drag.x, e.clientX), top: Math.min(drag.y, e.clientY), width: Math.abs(e.clientX - drag.x), height: Math.abs(e.clientY - drag.y) };
    drag = null;
    if (rect.width < 8 && rect.height < 8) {
      const el = document.elementFromPoint(e.clientX, e.clientY);
      if (el && el !== host) openFor(el);
    } else {
      const host2 = document.createElement("div");
      openFor(host2, rect);
      target = null;
      info.textContent = "Area " + Math.round(rect.width) + "×" + Math.round(rect.height);
    }
  };
  const onKey = (e) => { if (e.key === "Escape") { restore(); host.remove(); window[KEY] = null; } };
  host.addEventListener("pointermove", onMove);
  host.addEventListener("pointerdown", onDown);
  host.addEventListener("pointerup", onUp);
  document.addEventListener("keydown", onKey, true);
  saveBtn.addEventListener("click", () => {
    const el = target;
    const text = el ? (el.innerText || "").trim().replace(/\s+/g, " ").slice(0, 200) : "";
    const sel = el ? (() => { let s = el.tagName.toLowerCase(); if (el.id) s += "#" + el.id; return s; })() : "";
    const r = el ? el.getBoundingClientRect() : box.getBoundingClientRect();
    const record = { url: location.href, selector: sel, text, box: { x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) }, comment: comment.value.trim(), adjustments: adjustments.filter((a) => a.oldValue !== a.newValue) };
    restore();
    host.remove(); window[KEY] = null;
    document.dispatchEvent(new CustomEvent("pc:annotation-saved", { detail: record }));
    window.__pcAnnotationSaved?.(record);
    if (window.ipc) window.ipc.postMessage(JSON.stringify({ type: "browser_annotation", annotation: record }));
  });
  cancelBtn.addEventListener("click", () => { restore(); host.remove(); window[KEY] = null; });
  adjustBtn.addEventListener("click", () => { if (target) buildAdjust(target); });
  return "on";
})()