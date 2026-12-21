//! Self-contained in-app Control-Plane Web Console (`GET /control-plane`, #20).
//!
//! Displays live daemon health, Meta-Supervisor bottlenecks, PerceptionMode,
//! DataResidencyPolicy, Open Loops, DLQ, Contacts, Team Queue, DLP Scanner,
//! Finance Reconciliation, Audit Chain Verification, and GDPR Forget Topic.

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

const CONTROL_PLANE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PrimeCortex Control Plane</title>
<style>
  :root { --bg:#0f1115; --card:#171b22; --fg:#e6edf3; --muted:#9aa4b2; --accent:#58a6ff; --border:#2a313d; --ok:#3fb950; --warn:#d29922; --bad:#f85149; }
  * { box-sizing:border-box; }
  body { margin:0; font-family:system-ui,-apple-system,sans-serif; background:var(--bg); color:var(--fg); padding:1.25rem; }
  header { display:flex; flex-wrap:wrap; align-items:center; justify-content:space-between; gap:1rem; margin-bottom:1.25rem; }
  h1 { font-size:1.25rem; margin:0; }
  .token-bar { display:flex; gap:.5rem; }
  input, textarea, button, select { background:#0d1016; color:var(--fg); border:1px solid var(--border); border-radius:6px; padding:.45rem .65rem; font:inherit; }
  button { background:var(--accent); color:#0b0e14; border:none; font-weight:600; cursor:pointer; }
  button.sec { background:var(--card); color:var(--fg); border:1px solid var(--border); }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(310px,1fr)); gap:1rem; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:10px; padding:1rem; }
  .card h2 { font-size:.95rem; margin:0 0 .6rem 0; color:var(--accent); }
  pre { background:#0b0e14; padding:.65rem; border-radius:6px; overflow:auto; max-height:220px; font-size:.78rem; margin:.5rem 0 0 0; }
  .pill { display:inline-block; padding:.15rem .5rem; border-radius:99px; font-size:.75rem; font-weight:600; }
  .ok { background:rgba(63,185,80,.2); color:var(--ok); }
  .warn { background:rgba(210,153,34,.2); color:var(--warn); }
  .critical { background:rgba(248,81,73,.2); color:var(--bad); }
  .row { display:flex; gap:.5rem; margin-top:.5rem; flex-wrap:wrap; }
  .muted { color:var(--muted); font-size:.82rem; }
</style>
</head>
<body>
<header>
  <h1>PrimeCortex Control Plane <span id="overall" class="pill muted">idle</span></h1>
  <div class="token-bar">
    <input id="tok" type="password" placeholder="Web Bearer Token (optional on loopback)" />
    <button id="refresh">Refresh All</button>
    <a href="/" style="color:var(--accent);align-self:center;text-decoration:none;font-size:.85rem;">Back to Chat</a>
  </div>
</header>
<main class="grid">
  <section class="card"><h2>Overview & Perception</h2><div id="overview" class="muted">Click Refresh All.</div><pre id="cp-json">{}</pre></section>
  <section class="card"><h2>Self-Health Watchdog</h2><pre id="watchdog-json">{}</pre></section>
  <section class="card"><h2>Meta-Supervisor Bottlenecks</h2><pre id="sup-json">[]</pre></section>
  <section class="card"><h2>Audit Chain Verify</h2><pre id="audit-json">{}</pre></section>
  <section class="card"><h2>Open Loops</h2><pre id="loops-json">[]</pre></section>
  <section class="card"><h2>Dead-Letter Queue (DLQ)</h2><pre id="dlq-json">[]</pre></section>
  <section class="card"><h2>Contacts & Escalation</h2><pre id="contacts-json">[]</pre></section>
  <section class="card"><h2>Shared Team Task Queue</h2><pre id="tasks-json">[]</pre></section>
  <section class="card">
    <h2>DLP / Prompt-Injection Firewall</h2>
    <textarea id="dlp-in" rows="2" style="width:100%" placeholder="Paste untrusted email/webpage text..."></textarea>
    <div class="row"><button id="dlp-btn">Scan</button></div>
    <pre id="dlp-json">{}</pre>
  </section>
  <section class="card">
    <h2>GDPR Forget Topic</h2>
    <div class="row"><input id="forget-in" style="flex:1" placeholder="topic/company/id" /><button id="forget-btn" class="sec">Forget</button></div>
    <pre id="forget-json">{}</pre>
  </section>
</main>
<script>
const $ = (id) => document.getElementById(id);
function hdrs() {
  const h = { "Content-Type": "application/json" };
  const t = $("tok").value.trim();
  if (t) h["Authorization"] = "Bearer " + t;
  return h;
}
async function getJson(path) {
  const r = await fetch(path, { headers: hdrs() });
  return { ok: r.ok, status: r.status, data: await r.json().catch(() => ({})) };
}
async function postJson(path, body) {
  const r = await fetch(path, { method: "POST", headers: hdrs(), body: JSON.stringify(body) });
  return { ok: r.ok, status: r.status, data: await r.json().catch(() => ({})) };
}
async function refreshAll() {
  const [cp, av, loops, dlq, contacts, tasks] = await Promise.all([
    getJson("/api/control-plane"),
    getJson("/api/audit/verify"),
    getJson("/api/loops"),
    getJson("/api/dlq"),
    getJson("/api/contacts"),
    getJson("/api/v2/tasks"),
  ]);
  if (cp.ok) {
    const ov = cp.data.watchdog && cp.data.watchdog.overall || "ok";
    const pill = $("overall");
    pill.textContent = ov;
    pill.className = "pill " + ov;
    $("overview").textContent = "Model: " + cp.data.model + " | Perception: " + cp.data.perception_mode + " | Loops: " + cp.data.open_loops_count + " | DLQ: " + cp.data.dlq_count;
    $("cp-json").textContent = JSON.stringify({ model: cp.data.model, perception_mode: cp.data.perception_mode, proactive: cp.data.proactive, residency_policy: cp.data.residency_policy }, null, 2);
    $("watchdog-json").textContent = JSON.stringify(cp.data.watchdog, null, 2);
    $("sup-json").textContent = JSON.stringify(cp.data.bottlenecks, null, 2);
  }
  $("audit-json").textContent = JSON.stringify(av.data, null, 2);
  $("loops-json").textContent = JSON.stringify(loops.data, null, 2);
  $("dlq-json").textContent = JSON.stringify(dlq.data, null, 2);
  $("contacts-json").textContent = JSON.stringify(contacts.data, null, 2);
  $("tasks-json").textContent = JSON.stringify(tasks.data, null, 2);
}
$("refresh").onclick = refreshAll;
$("dlp-btn").onclick = async () => {
  const res = await postJson("/api/v2/dlp/scan", { text: $("dlp-in").value });
  $("dlp-json").textContent = JSON.stringify(res.data, null, 2);
};
$("forget-btn").onclick = async () => {
  const topic = $("forget-in").value.trim();
  if (!topic) return;
  const res = await postJson("/api/v2/forget", { topic });
  $("forget-json").textContent = JSON.stringify(res.data, null, 2);
  refreshAll();
};
refreshAll().catch(() => {});
</script>
</body>
</html>
"#;

pub(super) async fn control_plane_page_handler() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self'",
            ),
        ],
        CONTROL_PLANE_HTML,
    )
        .into_response()
}
