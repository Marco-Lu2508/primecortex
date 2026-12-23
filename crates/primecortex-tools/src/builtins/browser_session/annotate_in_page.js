// Annotation editor, run inside a page: point at an element or drag an
// area, write a comment, try out changes. The caller invokes this
// function with { labels, nonce }. With a nonce the result goes to the
// desktop app, otherwise it waits under Symbol.for("pc.annotate.result").
// Runs on foreign pages: no innerHTML, styles through a constructed sheet
// so that a page's content policy cannot block them.
((opts) => {
  const KEY = Symbol.for("pc.annotate");
  const RESULT = Symbol.for("pc.annotate.result");
  if (window[KEY]) { window[KEY].close(); return "off"; }
  const T = opts.labels;
  const make = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text) e.textContent = text;
    return e;
  };
  const host = make("div");
  host.style.cssText = "all:initial;position:fixed;inset:0;width:100vw;height:100vh;margin:0;padding:0;border:0;background:transparent;z-index:2147483647;cursor:crosshair;touch-action:none";
  const root = host.attachShadow({ mode: "closed" });
  const sheet = new CSSStyleSheet();
  sheet.replaceSync(`
    *{box-sizing:border-box;font:13px/18px "Segoe UI",system-ui,sans-serif}
    .box{position:absolute;display:none;border:2px solid #d97a4a;border-radius:4px;background:rgba(217,122,74,.14);pointer-events:none}
    .hint{position:absolute;left:50%;top:12px;transform:translateX(-50%);padding:7px 14px;border-radius:999px;background:#2b2b2b;color:#f0f0f0;pointer-events:none;box-shadow:0 4px 16px rgba(0,0,0,.3)}
    .panel{position:absolute;display:none;width:320px;max-height:calc(100vh - 24px);overflow:auto;padding:12px;border-radius:16px;background:#2b2b2b;color:#f0f0f0;border:1px solid rgba(255,255,255,.14);box-shadow:0 8px 28px rgba(0,0,0,.45);cursor:default}
    .what{color:#b4b4b4;font-size:12px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;margin-bottom:8px}
    textarea,input[type=text],select{width:100%;padding:8px 10px;border:1px solid rgba(255,255,255,.16);border-radius:10px;background:#1f1f1f;color:inherit;outline:none}
    textarea{height:68px;resize:vertical}
    textarea:focus,input:focus,select:focus{border-color:rgba(255,255,255,.4)}
    .line{display:grid;grid-template-columns:110px 1fr 44px;align-items:center;gap:8px;margin-top:8px}
    .line output{color:#b4b4b4;font-size:12px;text-align:right}
    input[type=color]{width:100%;height:28px;padding:2px;border:1px solid rgba(255,255,255,.16);border-radius:8px;background:#1f1f1f}
    input[type=range]{width:100%;accent-color:#d97a4a}
    .buttons{display:flex;gap:8px;margin-top:12px}
    button{height:32px;padding:0 14px;border:1px solid rgba(255,255,255,.18);border-radius:999px;background:transparent;color:inherit;font-weight:600;cursor:pointer}
    button:hover{background:rgba(255,255,255,.08)}
    .save{margin-left:auto;background:#fff;color:#0d0d0d;border-color:transparent}
    .save:hover{background:#e8e8e8}`);
  root.adoptedStyleSheets = [sheet];
  const box = make("div", "box");
  const hint = make("div", "hint", T.hint);
  const panel = make("div", "panel");
  const what = make("div", "what");
  const comment = make("textarea");
  comment.placeholder = T.comment;
  const lines = make("div");
  const buttons = make("div", "buttons");
  const adjust = make("button", "", T.adjust);
  const cancel = make("button", "", T.cancel);
  const save = make("button", "save", T.save);
  buttons.append(adjust, cancel, save);
  panel.append(what, comment, lines, buttons);
  root.append(box, hint, panel);

  let target = null;
  let area = null;
  let drag = null;
  let changes = new Map();
  let undo = [];

  const show = (r) => {
    box.style.display = "block";
    box.style.left = r.left + "px";
    box.style.top = r.top + "px";
    box.style.width = r.width + "px";
    box.style.height = r.height + "px";
  };
  const under = (e) => {
    host.style.pointerEvents = "none";
    let el = document.elementFromPoint(e.clientX, e.clientY);
    while (el?.shadowRoot?.elementFromPoint(e.clientX, e.clientY) && el.shadowRoot.elementFromPoint(e.clientX, e.clientY) !== el) {
      el = el.shadowRoot.elementFromPoint(e.clientX, e.clientY);
    }
    host.style.pointerEvents = "";
    return el;
  };
  const rectOf = (a, b) => ({
    left: Math.min(a.x, b.clientX), top: Math.min(a.y, b.clientY),
    width: Math.abs(a.x - b.clientX), height: Math.abs(a.y - b.clientY),
  });
  const words = (el) => (el.innerText || el.getAttribute("aria-label") || el.alt || "").trim().replace(/\s+/g, " ");
  const selector = (el) => {
    const parts = [];
    for (let n = el; n?.nodeType === 1 && parts.length < 6; n = n.parentElement) {
      if (n.id) { parts.unshift("#" + CSS.escape(n.id)); break; }
      const same = n.parentElement ? [...n.parentElement.children].filter((c) => c.tagName === n.tagName) : [];
      parts.unshift(n.tagName.toLowerCase() + (same.length > 1 ? `:nth-of-type(${same.indexOf(n) + 1})` : ""));
    }
    return parts.join(" > ");
  };
  const hex = (color) => {
    const c = document.createElement("canvas").getContext("2d");
    c.fillStyle = color;
    c.fillRect(0, 0, 1, 1);
    const [r, g, b, a] = c.getImageData(0, 0, 1, 1).data;
    return a === 0 ? "#ffffff" : "#" + [r, g, b].map((v) => v.toString(16).padStart(2, "0")).join("");
  };

  const place = (r) => {
    panel.style.display = "block";
    const w = panel.offsetWidth, h = panel.offsetHeight;
    const right = r.left + r.width + 12, left = r.left - w - 12;
    const x = right + w < innerWidth - 12 ? right : left > 12 ? left : innerWidth - w - 12;
    panel.style.left = Math.max(12, x) + "px";
    panel.style.top = Math.max(12, Math.min(r.top, innerHeight - h - 12)) + "px";
  };
  const open = (el, r) => {
    target = el;
    area = r;
    show(r);
    hint.style.display = "none";
    host.style.cursor = "default";
    what.textContent = el ? `${el.tagName.toLowerCase()}  ${words(el).slice(0, 80)}` : `${Math.round(r.width)} × ${Math.round(r.height)}`;
    adjust.style.display = el ? "" : "none";
    place(r);
    comment.focus();
  };

  // Each line changes one property and remembers old and new value.
  const line = (label, name, input, from, apply, unit = "") => {
    const row = make("label", "line");
    const out = make("output", "", input.type === "range" ? input.value + unit : "");
    row.append(make("span", "", label), input, out);
    lines.append(row);
    input.addEventListener("input", () => {
      const to = input.value + unit;
      apply(to);
      if (input.type === "range") out.textContent = to;
      if (to === from) changes.delete(name); else changes.set(name, { property: name, from, to });
      show(target.getBoundingClientRect());
    });
  };
  const input = (type, value, more = {}) => Object.assign(make("input"), { type, ...more, value });
  const style = (label, name, control, from, unit) => {
    const old = target.style.getPropertyValue(name), prio = target.style.getPropertyPriority(name);
    const el = target;
    undo.push(() => el.style.setProperty(name, old, prio));
    line(label, name, control, from, (v) => el.style.setProperty(name, v, "important"), unit);
  };
  const buildLines = () => {
    const css = getComputedStyle(target);
    const px = (name) => Math.round(parseFloat(css.getPropertyValue(name)) || 0);
    const range = (name, min, max) => input("range", px(name), { min, max: Math.max(max, px(name)) });
    const colour = (name) => { const v = hex(css.getPropertyValue(name)); return [input("color", v), v]; };
    let [control, from] = colour("color");
    style(T.color, "color", control, from);
    [control, from] = colour("background-color");
    style(T.background, "background-color", control, from);
    style(T.size, "font-size", range("font-size", 8, 72), px("font-size") + "px", "px");
    const weight = make("select");
    for (const w of ["300", "400", "500", "600", "700", "800"]) weight.append(new Option(w, w));
    weight.value = css.fontWeight;
    style(T.weight, "font-weight", weight, css.fontWeight);
    style(T.padding, "padding", range("padding-top", 0, 64), css.padding, "px");
    style(T.radius, "border-radius", range("border-top-left-radius", 0, 48), css.borderRadius, "px");
    const node = target.childNodes.length === 1 && target.firstChild.nodeType === 3 ? target.firstChild : null;
    if (node) {
      const old = node.nodeValue;
      undo.push(() => { node.nodeValue = old; });
      line(T.text, "text", input("text", old.trim()), old.trim(), (v) => { node.nodeValue = v; });
    }
  };

  const close = () => {
    undo.forEach((f) => f());
    undo = [];
    host.remove();
    removeEventListener("keydown", onKey, true);
    if (window[KEY]?.close === close) delete window[KEY];
  };
  const send = () => {
    const r = target ? target.getBoundingClientRect() : area;
    const record = {
      url: location.href, title: document.title, comment: comment.value.trim(),
      selector: target ? selector(target) : "", text: target ? words(target).slice(0, 300) : "",
      html: target ? target.outerHTML.slice(0, 600) : "",
      box: { x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) },
      changes: [...changes.values()],
    };
    // The picture shows the mark and the changes, not the editor.
    panel.style.display = "none";
    show(r);
    const done = () => {
      if (opts.nonce) window.ipc.postMessage(JSON.stringify({ ...record, nonce: opts.nonce }));
      else window[RESULT] = record;
    };
    requestAnimationFrame(() => requestAnimationFrame(done));
  };
  const onKey = (e) => {
    if (e.key !== "Escape") return;
    e.preventDefault();
    e.stopImmediatePropagation();
    close();
  };

  host.addEventListener("pointermove", (e) => {
    if (area) return;
    if (drag) { show(rectOf(drag, e)); return; }
    const el = under(e);
    if (el) show(el.getBoundingClientRect());
  });
  host.addEventListener("pointerdown", (e) => {
    if (area || e.button !== 0) return;
    e.preventDefault();
    drag = { x: e.clientX, y: e.clientY };
    host.setPointerCapture(e.pointerId);
  });
  host.addEventListener("pointerup", (e) => {
    if (!drag) return;
    const r = rectOf(drag, e);
    drag = null;
    if (r.width > 8 && r.height > 8) { open(null, r); return; }
    const el = under(e);
    if (el) open(el, el.getBoundingClientRect());
  });
  // The page must not react to what is typed here.
  for (const type of ["keydown", "keyup", "keypress", "input", "click", "wheel"]) {
    host.addEventListener(type, (e) => e.stopPropagation());
  }
  comment.addEventListener("keydown", (e) => { if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) send(); });
  save.addEventListener("click", send);
  cancel.addEventListener("click", close);
  adjust.addEventListener("click", () => {
    adjust.style.display = "none";
    buildLines();
    place(target.getBoundingClientRect());
  });
  addEventListener("keydown", onKey, true);
  delete window[RESULT];
  window[KEY] = { close };
  document.documentElement.append(host);
  // Above dialogs, too.
  try { host.popover = "manual"; host.showPopover(); } catch { /* z-index has to do */ }
  return "on";
})
