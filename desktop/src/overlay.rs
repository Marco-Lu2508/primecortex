//! Click-through window on top of everything for the agent's drawings.
//!
//! It is excluded from screen capture, so the model never mistakes its
//! own marks for something on the screen.

use std::time::{Duration, Instant};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event_loop::EventLoopWindowTarget;
use tao::platform::windows::WindowBuilderExtWindows as _;
use tao::window::{Window, WindowBuilder};
use wry::{WebContext, WebView, WebViewBuilder};

/// Drawings on one screen; points are 0-1000 on both axes.
#[derive(Debug, Clone, Default)]
pub struct Drawing {
    /// Left, top, width, height in physical pixels.
    pub screen: Option<(i32, i32, i32, i32)>,
    pub items: Vec<serde_json::Value>,
    pub seconds: u64,
}

const PAGE: &str = r##"<!doctype html><html><head><meta charset="utf-8"><style>
html,body{margin:0;height:100%;overflow:hidden;background:transparent}
svg{position:fixed;inset:0;width:100%;height:100%}
.line{fill:none;stroke:#e8834f;stroke-width:4;stroke-linecap:round;stroke-linejoin:round;filter:drop-shadow(0 1px 3px rgba(0,0,0,.6))}
.label{position:fixed;max-width:360px;padding:6px 12px;border-radius:9px;background:#17181d;color:#f6f4f0;border:1px solid #e8834f;font:600 15px/1.4 "Segoe UI",system-ui,sans-serif;box-shadow:0 6px 20px rgba(0,0,0,.45)}
.screen-text{position:fixed;top:14px;left:50%;transform:translateX(-50%);max-width:min(640px,92vw);padding:12px 20px;border-radius:14px;background:#17181d;color:#f6f4f0;border:1px solid #e8834f;font:600 17px/1.45 "Segoe UI",system-ui,sans-serif;box-shadow:0 10px 30px rgba(0,0,0,.5);text-align:center;white-space:pre-wrap;word-break:break-word}
.frame{position:fixed;inset:0;border:4px solid #e8834f;box-shadow:inset 0 0 38px rgba(232,131,79,.55);animation:glow 2.2s ease-in-out infinite}
.pill{position:fixed;top:14px;left:50%;transform:translateX(-50%);display:flex;align-items:center;gap:10px;padding:9px 18px;border-radius:999px;background:#17181d;color:#f6f4f0;border:1px solid #e8834f;font:600 14px/1.3 "Segoe UI",system-ui,sans-serif;box-shadow:0 8px 26px rgba(0,0,0,.5);white-space:nowrap}
.pill i{width:9px;height:9px;border-radius:50%;background:#e8834f;animation:glow 1.1s ease-in-out infinite}
.pill small{font-size:12px;font-weight:500;color:#b9b6b0}
.hand{position:fixed;left:0;top:0;transition:transform .18s ease-out;filter:drop-shadow(0 2px 4px rgba(0,0,0,.6))}
.user .frame{border-color:#fbbf24;box-shadow:none;animation:none}.user .pill{border-color:#fbbf24}.user .pill i{background:#fbbf24}.user .hand{display:none!important}.bar .pill,.bar.user .frame{display:none}
@keyframes glow{50%{opacity:.55}}
</style></head><body><script>
const TEXT = {
  en: { who: "PrimeCortex controls your PC", look: "looking at the screen", move: "moving the mouse", click: "clicking", drag: "dragging", scroll: "scrolling", type: "typing", keys: "pressing", wait: "waiting", user: "You have control, the agent waits", stop: "Press Esc twice to stop" },
  de: { who: "PrimeCortex steuert deinen PC", look: "schaut auf den Bildschirm", move: "bewegt die Maus", click: "klickt", drag: "zieht", scroll: "scrollt", type: "tippt", keys: "drückt", wait: "wartet", user: "Du steuerst, der Agent wartet", stop: "Zweimal Esc stoppt" },
  fr: { who: "PrimeCortex contrôle votre PC", look: "regarde l'écran", move: "déplace la souris", click: "clique", drag: "fait glisser", scroll: "fait défiler", type: "écrit", keys: "appuie sur", wait: "attend", user: "Vous avez la main, l'agent attend", stop: "Échap deux fois pour arrêter" },
};
const T = TEXT[navigator.language.slice(0, 2)] || TEXT.en;
// Kept between calls, so the pointer glides and the frame does not flicker.
let sign = null;
const control = (it) => {
  if (!sign) {
    sign = document.createElement("div");
    sign.innerHTML = '<div class="frame"></div><svg class="hand" style="inset:auto;left:0;top:0;width:30px;height:30px;display:none" viewBox="0 0 24 24"><path d="M4 3l7.2 17 2.5-6.2L20 11.2 4 3z" fill="#e8834f" stroke="#fff" stroke-width="1.8"/></svg><div class="pill"><i></i><span></span><small></small></div>';
    sign.querySelector("small").textContent = T.stop;
    document.body.append(sign);
  }
  sign.className = (it.state === "user" ? "user" : "") + (it.bar ? " bar" : "");
  const doing = (T[it.state] || "") + (it.keys ? " " + it.keys : "");
  sign.querySelector("span").textContent = it.state === "user" ? T.user : T.who + ": " + doing;
  if (it.x === undefined) return;
  const hand = sign.querySelector(".hand");
  hand.style.display = "";
  hand.style.transform = `translate(${it.x / 1000 * innerWidth - 5}px,${it.y / 1000 * innerHeight - 4}px)`;
};
const NS = "http://www.w3.org/2000/svg";
let layer = null, layerEnds = 0;
// The sign that the agent is in control and its drawings come and go on
// their own: a click does not wipe an explanation off the screen.
window.draw = (items, seconds) => {
  const own = items.find((it) => it.kind === "control");
  if (own) control(own);
  if (!items.length) { sign?.remove(); sign = null; }
  if (own && items.length === 1) return;
  clearTimeout(layerEnds);
  layer?.remove();
  layer = null;
  if (!items.length) return;
  layer = document.createElement("div");
  document.body.append(layer);
  layerEnds = setTimeout(() => layer?.remove(), seconds * 1000);
  const svg = document.createElementNS(NS, "svg");
  layer.append(svg);
  const W = innerWidth, H = innerHeight;
  const add = (tag, attrs) => {
    const el = document.createElementNS(NS, tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
    el.setAttribute("class", "line");
    svg.append(el);
  };
  for (const it of items) {
    if (it.kind === "control") continue;
    if (it.kind === "screen_text") {
      const box = document.createElement("div");
      box.className = "screen-text";
      box.textContent = it.text;
      if (it.color) box.style.color = it.color;
      if (it.background) box.style.background = it.background;
      layer.append(box);
      continue;
    }
    const x = it.x / 1000 * W, y = it.y / 1000 * H, w = it.w / 1000 * W, h = it.h / 1000 * H;
    let lx = x, ly = y;
    if (it.kind === "box") { add("rect", { x, y, width: w, height: h, rx: 8 }); ly = y + h + 10; }
    if (it.kind === "circle") {
      add("ellipse", { cx: x + w / 2, cy: y + h / 2, rx: Math.max(w / 2, 14), ry: Math.max(h / 2, 14) });
      ly = y + h + 10;
    }
    if (it.kind === "arrow") {
      // Comes from the side with more room.
      const sx = x < W / 2 ? 1 : -1, sy = y < H / 2 ? 1 : -1;
      add("path", { d: `M${x + 90 * sx} ${y + 70 * sy}L${x + 6 * sx} ${y + 5 * sy}M${x + 30 * sx} ${y + 4 * sy}L${x + 6 * sx} ${y + 5 * sy}L${x + 12 * sx} ${y + 28 * sy}` });
      lx = x + 90 * sx; ly = y + 74 * sy;
    }
    if (!it.text) continue;
    const label = document.createElement("div");
    label.className = "label";
    label.textContent = it.text;
    if (it.color) label.style.color = it.color;
    if (it.background) label.style.background = it.background;
    layer.append(label);
    const r = label.getBoundingClientRect();
    label.style.left = Math.max(8, Math.min(lx, W - r.width - 8)) + "px";
    label.style.top = Math.max(8, Math.min(ly, H - r.height - 8)) + "px";
  }
};
</script></body></html>"##;

pub struct Overlay {
    // The webview must go before its window and context.
    webview: WebView,
    window: Window,
    _context: WebContext,
    until: Option<Instant>,
}

impl Overlay {
    pub fn new<T>(
        target: &EventLoopWindowTarget<T>,
        data_dir: std::path::PathBuf,
        in_captures: bool,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title("PrimeCortex overlay")
            .with_decorations(false)
            .with_undecorated_shadow(false)
            .with_transparent(true)
            .with_always_on_top(true)
            .with_skip_taskbar(true)
            .with_focusable(false)
            .with_content_protection(!in_captures)
            .with_visible(false)
            .build(target)
            .map_err(|e| e.to_string())?;
        window
            .set_ignore_cursor_events(true)
            .map_err(|e| e.to_string())?;
        let mut context = WebContext::new(Some(data_dir));
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_transparent(true)
            .with_focused(false)
            .with_html(PAGE)
            .build(&window)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            webview,
            window,
            _context: context,
            until: None,
        })
    }

    /// Show `drawing`; an empty one hides the overlay.
    pub fn show(&mut self, drawing: &Drawing) {
        let Some((x, y, w, h)) = drawing.screen.filter(|_| !drawing.items.is_empty()) else {
            self.hide();
            return;
        };
        self.window.set_outer_position(PhysicalPosition::new(x, y));
        self.window
            .set_inner_size(PhysicalSize::new(w.max(1) as u32, h.max(1) as u32));
        self.window.set_visible(true);
        let items = serde_json::to_string(&drawing.items).unwrap_or_else(|_| "[]".into());
        let seconds = drawing.seconds.clamp(1, 60);
        // Two frames later the page knows its new size. The first call
        // may also arrive before the page has loaded.
        let _ = self.webview.evaluate_script(&format!(
            "(() => {{ const go = () => window.draw ? requestAnimationFrame(() => requestAnimationFrame(() => draw({items}, {seconds}))) : setTimeout(go, 30); go(); }})()"
        ));
        // Not earlier than what is on the screen already.
        let until = Instant::now() + Duration::from_secs(seconds);
        self.until = Some(self.until.map_or(until, |shown| shown.max(until)));
    }

    fn hide(&mut self) {
        let _ = self.webview.evaluate_script("window.draw?.([], 0)");
        self.window.set_visible(false);
        self.until = None;
    }

    /// Hide expired drawings; returns when to look again.
    pub fn tick(&mut self) -> Option<Instant> {
        if self.until.is_some_and(|t| Instant::now() >= t) {
            self.hide();
        }
        self.until
    }
}
