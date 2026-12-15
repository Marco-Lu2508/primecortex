// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// ---------------------------------------------------------------------------
// Shared Team Knowledge Base (Multi-Container Sync UI)
// ---------------------------------------------------------------------------
async function loadTeamKnowledge(query) {
  try {
    const [sr, kr] = await Promise.all([
      fetch("/api/team/status"),
      query ? fetch("/api/team/search?q=" + encodeURIComponent(query)) : Promise.resolve(null),
    ]);
    if (!sr.ok) return;
    const sd = await sr.json();
    const st = sd.status || {};
    const meta = $("team-sync-meta");
    if (meta) {
      const peersInfo = st.hub_url ? t("dyn_hub_url", st.hub_url) : (st.peers?.length ? t("dyn_peers_n", st.peers.length) : t("dyn_standalone_team"));
      meta.style.cssText = "margin-top:4px;display:flex;flex-wrap:wrap;gap:6px;";
      meta.innerHTML = [
        t("dyn_node_word", st.node_id || "-"),
        t("dyn_author_word", st.author || "-"),
        peersInfo,
        t("dyn_entries_n", st.entry_count || 0),
      ].map((t) => `<span class="meta-pill" style="font-size:11px;padding:2px 8px;">${escapeHtml(t)}</span>`).join("");
    }
    if ($("ts-author") && !$("ts-author").value) $("ts-author").value = st.author || "";
    if ($("ts-hub") && !$("ts-hub").value && st.hub_url) $("ts-hub").value = st.hub_url;
    if ($("ts-peers") && !$("ts-peers").value && st.peers?.length) $("ts-peers").value = st.peers.join(", ");
    const entries = kr && kr.ok ? ((await kr.json()).entries || []) : (sd.entries || []);
    const box = $("tk-entries");
    if (!box) return;
    if (!entries.length) {
      box.innerHTML = `<div class="hint">${t("dyn_no_team_entries")}</div>`;
      return;
    }
    box.innerHTML = entries.map((e) => {
      const tags = (e.tags || []).map((t) => `<span class="meta-pill" style="font-size:10px;padding:1px 6px;">${escapeHtml(t)}</span>`).join(" ");
      const dt = e.updated_at_unix ? new Date(e.updated_at_unix * 1000).toLocaleString() : "";
      return `
        <div style="padding:10px 12px;border:1px solid var(--border);border-radius:10px;margin-bottom:8px;">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;">
            <strong style="font-size:13px;color:var(--text);">${escapeHtml(e.title)}</strong>
            <span class="hint mono" style="font-size:11px;">${escapeHtml(e.author)} (${escapeHtml(e.node_id)}), ${escapeHtml(e.topic)}, ${escapeHtml(dt)}</span>
          </div>
          <div style="font-size:12.5px;color:var(--muted);margin-top:4px;white-space:pre-wrap;">${escapeHtml(e.body)}</div>
          ${tags ? `<div style="margin-top:6px;display:flex;gap:4px;flex-wrap:wrap;">${tags}</div>` : ""}
        </div>`;
    }).join("");
  } catch (e) {}
}
$("tk-share-btn")?.addEventListener("click", async () => {
  const title = ($("tk-title")?.value || "").trim();
  const body = ($("tk-body")?.value || "").trim();
  if (!title || !body) return;
  const topic = ($("tk-topic")?.value || "infra").trim();
  const tags = ($("tk-tags")?.value || "").split(",").map((s) => s.trim()).filter(Boolean);
  const r = await fetch("/api/team/knowledge", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ title, topic, body, tags }),
  });
  if (r.ok) {
    $("tk-title").value = "";
    $("tk-body").value = "";
    $("tk-tags").value = "";
    await fetch("/api/team/sync", { method: "POST" }).catch(() => {});
    await loadTeamKnowledge();
  }
});
$("ts-save-cfg")?.addEventListener("click", async () => {
  const author = ($("ts-author")?.value || "").trim() || undefined;
  const hub_url = ($("ts-hub")?.value || "").trim();
  const peers = ($("ts-peers")?.value || "").split(",").map((s) => s.trim()).filter(Boolean);
  const token = ($("ts-token")?.value || "").trim() || undefined;
  await fetch("/api/team/config", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ author, hub_url, peers, token, auto_sync: true }),
  });
  await loadTeamKnowledge();
});
$("team-sync-now")?.addEventListener("click", async () => {
  const btn = $("team-sync-now");
  if (btn) btn.textContent = t("dyn_syncing_word");
  await fetch("/api/team/sync", { method: "POST" }).catch(() => {});
  await loadTeamKnowledge();
  if (btn) btn.textContent = t("sync_now");
});
$("team-sync-refresh")?.addEventListener("click", () => loadTeamKnowledge($("tk-search")?.value || ""));
$("tk-search")?.addEventListener("input", (ev) => loadTeamKnowledge(ev.target.value));
loadTeamKnowledge();

export { loadTeamKnowledge };
