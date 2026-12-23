//! Pages and scripts the app itself provides: splash screen, start error,
//! update banner and the scripts that run before the UI.

use crate::{sidecar, updater};

pub const SPLASH_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  html, body {
    margin: 0; height: 100%;
    background: #0c0d10; color: #f3f4f6;
    font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    display: flex; align-items: center; justify-content: center;
  }
  .box { text-align: center; }
  .logo {
    width: 52px; height: 52px; margin: 0 auto 14px; border-radius: 14px;
    background: linear-gradient(145deg, #d98a5f, #9e5633);
    display: flex; align-items: center; justify-content: center;
    font-weight: 700; font-size: 24px; color: #120d0b;
  }
  .spin {
    width: 22px; height: 22px; margin: 14px auto 0;
    border: 2.5px solid #252934; border-top-color: #d98a5f;
    border-radius: 50%; animation: s 0.75s linear infinite;
  }
  @keyframes s { to { transform: rotate(360deg); } }
  p { color: #969eb0; font-size: 13px; margin: 6px 0 0; }
</style>
</head>
<body>
  <div class="box">
    <div class="logo">P</div>
    <strong>PrimeCortex</strong>
    <p>Starting workspace…</p>
    <div class="spin"></div>
  </div>
</body>
</html>"#;

/// Marks the page as running inside the app.
pub const DESKTOP_FLAG_JS: &str = if cfg!(windows) {
    "window.__pcDesktop = true; window.__pcNativeBrowser = true;"
} else {
    "window.__pcDesktop = true;"
};

/// Gives the key that allows privileged settings to the app's own page.
/// WebView2 also runs this in frames (agent-made previews) and after a
/// navigation, so the script checks where it is.
pub fn owner_key_js(key: &str) -> String {
    format!(
        "if (window === window.top && location.hostname === \"{}\") window.__pcOwnerKey = \"{key}\";",
        sidecar::DEFAULT_HOST
    )
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn error_html(msg: &str) -> String {
    let m = escape_html(msg);
    let log = escape_html(&sidecar::app_dir().join("backend.log").to_string_lossy());
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><style>
html,body{{margin:0;height:100%;background:#0c0d10;color:#f3f4f6;font-family:Inter,system-ui,sans-serif;display:flex;align-items:center;justify-content:center}}
.card{{max-width:640px;padding:30px;border-radius:14px;background:#14161c;border:1px solid #252934}}
h2{{margin:0 0 8px;color:#d98a5f}}p{{font-size:13px;color:#969eb0;line-height:1.5}}
pre{{white-space:pre-wrap;word-break:break-word;font-size:12px;max-height:50vh;overflow:auto;background:#0c0d10;padding:12px;border-radius:8px}}
</style></head><body><div class="card"><h2>PrimeCortex could not start</h2>
<pre>{m}</pre><p>Log file: {log}</p>
</div></body></html>"#
    )
}

pub fn update_banner_js(info: &updater::UpdateInfo) -> String {
    let url = info.download_url.as_deref().unwrap_or(&info.release_url);
    let data = serde_json::json!({ "version": info.latest_version, "url": url });
    format!(
        r#"((d) => {{
  if (document.getElementById("pc-update-banner")) return;
  const b = document.createElement("div");
  b.id = "pc-update-banner";
  b.style.cssText = "position:fixed;bottom:14px;left:50%;transform:translateX(-50%);z-index:99999;background:#1a1816;color:#f3f4f6;border:1px solid #d98a5f;border-radius:10px;padding:10px 14px;font:13px/1.4 system-ui,sans-serif;display:flex;align-items:center;gap:10px;box-shadow:0 8px 24px rgba(0,0,0,.45)";
  const text = document.createElement("span");
  text.textContent = "PrimeCortex " + d.version;
  const link = document.createElement("a");
  link.href = d.url; link.target = "_blank"; link.textContent = "Download";
  link.style.cssText = "color:#d98a5f;font-weight:600;text-decoration:none";
  const close = document.createElement("button");
  close.textContent = "×";
  close.style.cssText = "background:none;border:0;color:#969eb0;cursor:pointer;font-size:15px";
  close.onclick = () => b.remove();
  b.append(text, link, close);
  document.body.appendChild(b);
}})({data})"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_key_reaches_only_the_apps_own_page() {
        let js = owner_key_js("abc");
        assert!(
            js.starts_with("if (window === window.top && location.hostname === \"127.0.0.1\")")
        );
        assert!(js.ends_with("window.__pcOwnerKey = \"abc\";"));
    }

    #[test]
    fn banner_and_error_page_escape_their_input() {
        let info = updater::UpdateInfo {
            current_version: "1.0.0".into(),
            latest_version: "\"</script>".into(),
            release_url: "https://example.com".into(),
            download_url: None,
            asset_name: None,
        };
        assert!(update_banner_js(&info).contains(r#"\"</script>"#));
        assert!(error_html("<b>x</b>").contains("&lt;b&gt;x"));
    }
}
