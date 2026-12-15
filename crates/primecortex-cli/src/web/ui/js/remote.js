// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { addSteerCard } from "./approvals.js";
import { addMsg } from "./markdown.js";
import { $, currentId, transcript } from "./state.js";
import { addToolCard } from "./workgroup.js";

// --- Remote control ---
let watchSource = null;
function watchRemote() {
  if (!currentId) { addMsg("system", "Open a session first, then watch its live transcript."); return; }
  if (watchSource) { watchSource.close(); watchSource = null; }
  watchSource = new EventSource("/api/sessions/" + encodeURIComponent(currentId) + "/remote-stream");
  watchSource.addEventListener("text_delta", (ev) => { try { const p = JSON.parse(ev.data); addMsg("assistant", p.text || ""); } catch (e) {} });
  watchSource.addEventListener("tool_started", (ev) => { try { const p = JSON.parse(ev.data); addToolCard(p.tool, p.arguments); } catch (e) {} });
  watchSource.addEventListener("tool_finished", (ev) => { try { const p = JSON.parse(ev.data); addToolCard(p.tool, null, true, p.is_error); } catch (e) {} });
  watchSource.addEventListener("remote_steer", (ev) => { try { addSteerCard(JSON.parse(ev.data)); } catch (e) {} });
}

async function loadDevices() {
  const ul = $("devices-list"); ul.innerHTML = "";
  try {
    const res = await fetch("/api/remote/devices"); if (!res.ok) return;
    const data = await res.json();
    for (const d of data.devices || []) {
      const li = document.createElement("li"); li.className = "session-row";
      li.textContent = d.label + ", " + new Date(d.paired_at * 1000).toLocaleString();
      const revoke = document.createElement("button"); revoke.type = "button"; revoke.className = "btn secondary"; revoke.textContent = "revoke";
      revoke.onclick = async () => { await fetch("/api/remote/devices/" + encodeURIComponent(d.id), { method: "DELETE" }); await loadDevices(); };
      li.appendChild(revoke); ul.appendChild(li);
    }
  } catch (e) {}
}

$("pair-start").addEventListener("click", async () => {
  const label = $("pair-label").value.trim();
  const res = await fetch("/api/remote/pair/start", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ label: label || undefined }),
  });
  if (!res.ok) return;
  const data = await res.json();
  const box = $("pairing-code"); box.hidden = false; box.textContent = data.pairing_code;
});

$("pair-complete").addEventListener("click", async () => {
  const code = $("pair-code-input").value.trim(); const label = $("pair-label").value.trim();
  if (!code) return;
  const res = await fetch("/api/remote/pair/complete", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ code, label: label || undefined }),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) return;
  const box = $("pair-credential"); box.hidden = false; box.textContent = "device credential: " + data.credential;
  try { localStorage.setItem("pc-device-credential", data.credential); } catch (e) {}
  $("pairing-code").hidden = true; $("pair-code-input").value = ""; await loadDevices();
});

$("remote-watch").addEventListener("click", watchRemote);

$("steer-send").addEventListener("click", async () => {
  if (!currentId) return;
  const text = $("steer-text").value.trim(); if (!text) return;
  const headers = { "Content-Type": "application/json" };
  let cred = null; try { cred = localStorage.getItem("pc-device-credential"); } catch (e) {}
  if (cred) headers["X-PrimeCortex-Device"] = cred;
  const res = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/steer", {
    method: "POST", headers, body: JSON.stringify({ text }),
  });
  if (res.ok) { $("steer-text").value = ""; addSteerCard({ from: "browser", text }); }
});

export { loadDevices, watchRemote, watchSource };
