// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $ } from "./state.js";

async function loadVault(queryText) {
  try {
    const url = queryText ? ("/api/vault/search?q=" + encodeURIComponent(queryText)) : "/api/vault/notes";
    const res = await fetch(url);
    if (!res.ok) return;
    const d = await res.json();
    const notes = queryText ? (d.hits || []) : (d.notes || []);
    if (!queryText && $("vault-meta")) {
      const headShort = d.head ? d.head.slice(0, 10) : "no commits";
      const rem = d.git_remote ? ` · remote: ${d.git_remote}` : " · standalone pure-Rust VCS";
      $("vault-meta").textContent = `${d.doc_count || 0} notes · ${d.edge_count || 0} graph edges · HEAD ${headShort}${rem}`;
      if ($("vault-remote-url") && d.git_remote && !$("vault-remote-url").value) {
        $("vault-remote-url").value = d.git_remote;
      }
      const syncBtn = $("vault-sync-btn");
      if (syncBtn) {
        syncBtn.classList.toggle("accent", Boolean(d.git_remote));
        syncBtn.classList.toggle("secondary", !d.git_remote);
      }
    }
    const list = $("vault-notes-list");
    if (list) {
      if (!notes.length) {
        list.innerHTML = `<div class="hint" style="padding:10px;border-radius:7px;background:var(--bg-track);">No notes yet. Create one on the left or ask the agent to record infrastructure via <code>vault.note</code>.</div>`;
      } else {
        list.innerHTML = notes.map((n) => `
          <div style="padding:8px 10px;border-radius:7px;background:var(--bg-track);display:flex;flex-direction:column;gap:2px;">
            <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;">
              <strong style="font-size:12.5px;color:var(--text);">${escapeHtml(n.title || n.key)}</strong>
              <span class="meta-pill">${escapeHtml(n.category || "note")}</span>
            </div>
            <div class="mono hint" style="font-size:11px;">${escapeHtml(n.key)}</div>
            <div style="font-size:12px;color:var(--text-dim);white-space:pre-wrap;">${escapeHtml((n.body || "").slice(0, 180))}</div>
          </div>
        `).join("");
      }
    }
    if (!queryText && $("vault-edges-list")) {
      const edges = d.edges || [];
      $("vault-edges-list").innerHTML = edges.length
        ? edges.slice(0, 8).map((e) => `${escapeHtml(e.from)} <span style="color:var(--accent);">—${escapeHtml(e.relation)}→</span> ${escapeHtml(e.to)}`).join("<br>")
        : "No topology edges yet (use Link above or agent tool vault.link).";
    }
    if (!queryText && $("vault-commits-list")) {
      const cs = d.recent_commits || [];
      $("vault-commits-list").innerHTML = cs.length
        ? "Recent Rust-VCS commits:<br>" + cs.slice(0, 4).map((c) => `${escapeHtml((c.sha || "").slice(0, 10))} · ${escapeHtml(c.author || "")} · ${escapeHtml(c.message || "")}`).join("<br>")
        : "";
    }
  } catch (e) {}
}
$("vault-reload-btn")?.addEventListener("click", () => loadVault());
$("vault-search-btn")?.addEventListener("click", () => loadVault(($("vault-search-q")?.value || "").trim()));
$("vault-edge-add")?.addEventListener("click", async () => {
  const from = ($("vault-edge-from")?.value || "").trim();
  const relation = ($("vault-edge-rel")?.value || "").trim() || "links_to";
  const to = ($("vault-edge-to")?.value || "").trim();
  if (!from || !to) return;
  const res = await fetch("/api/vault/edge", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ from, relation, to }),
  });
  if (res.ok) {
    $("vault-edge-from").value = "";
    $("vault-edge-to").value = "";
    await loadVault();
  }
});
$("vault-save-btn")?.addEventListener("click", async () => {
  const key = ($("vault-key")?.value || "").trim();
  const title = ($("vault-title")?.value || "").trim() || key;
  const category = $("vault-category")?.value || "infra";
  const body = ($("vault-body")?.value || "").trim();
  if (!key || !body) { if ($("vault-status")) $("vault-status").textContent = "Key and body required."; return; }
  const res = await fetch("/api/vault/note", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ key, title, category, body, tags: [category] }),
  });
  const d = await res.json().catch(() => ({}));
  if ($("vault-status")) $("vault-status").textContent = res.ok ? `Committed ${(d.commit || "").slice(0, 10)}` : (d.error || "Save failed");
  if (res.ok) { $("vault-body").value = ""; await loadVault(); }
});
$("vault-attach-remote")?.addEventListener("click", async () => {
  const remote_url = ($("vault-remote-url")?.value || "").trim();
  if (!remote_url) return;
  const res = await fetch("/api/vault/remote", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ remote_url }),
  });
  const d = await res.json().catch(() => ({}));
  if ($("vault-status")) $("vault-status").textContent = res.ok ? `Attached remote: ${d.git_remote}` : (d.error || "Attach failed");
  if (res.ok) await loadVault();
});
$("vault-sync-btn")?.addEventListener("click", async () => {
  if ($("vault-status")) $("vault-status").textContent = "Syncing with Git...";
  const res = await fetch("/api/vault/sync", { method: "POST" });
  const d = await res.json().catch(() => ({}));
  if ($("vault-status")) $("vault-status").textContent = res.ok ? `Synced (${d.detail || "ok"})` : (d.error || "Sync failed");
  if (res.ok) await loadVault();
});

export { loadVault };
