// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml } from "./markdown.js";
import { $ } from "./state.js";

async function loadMemoryGraph() {
  const box = $("graph-list"); const svg = $("graph-svg"); if (!box) return;
  const res = await fetch("/api/memory/graph"); if (!res.ok) return;
  const d = await res.json();
  const nodes = d.nodes || [];
  const rels = d.relations || [];
  if (!rels.length) {
    box.textContent = `Nodes: ${nodes.length} — click From / To on two memories above and Link nodes.`;
    if (svg) svg.style.display = "none";
    return;
  }
  box.innerHTML = "";
  for (const r of rels) {
    const row = document.createElement("div");
    row.className = "mono"; row.style.padding = "3px 0";
    row.textContent = `${r.from_id.slice(0, 8)} --[${r.kind} w=${r.weight}]--> ${r.to_id.slice(0, 8)}`;
    box.appendChild(row);
  }
  if (svg) {
    const activeIds = [...new Set(rels.flatMap((r) => [r.from_id, r.to_id]))].slice(0, 14);
    const pos = new Map();
    const cx = 380, cy = 110, rx = 300, ry = 76;
    activeIds.forEach((id, i) => {
      const a = (2 * Math.PI * i) / Math.max(activeIds.length, 1);
      pos.set(id, { x: Math.round(cx + rx * Math.cos(a)), y: Math.round(cy + ry * Math.sin(a)) });
    });
    const nodeMap = new Map(nodes.map((n) => [String(n.id), n]));
    let out = "";
    for (const r of rels) {
      const p1 = pos.get(r.from_id); const p2 = pos.get(r.to_id);
      if (p1 && p2) {
        out += `<line x1="${p1.x}" y1="${p1.y}" x2="${p2.x}" y2="${p2.y}" stroke="var(--accent)" stroke-width="1.5" stroke-opacity="0.75"/>`;
        out += `<text x="${(p1.x + p2.x) / 2}" y="${(p1.y + p2.y) / 2 - 4}" fill="var(--muted)" font-size="10" text-anchor="middle">${escapeHtml(r.kind)}</text>`;
      }
    }
    for (const [id, p] of pos.entries()) {
      const n = nodeMap.get(id);
      const label = n ? String(n.text).slice(0, 18) : id.slice(0, 8);
      out += `<g><circle cx="${p.x}" cy="${p.y}" r="18" fill="var(--bg-elev)" stroke="var(--accent)" stroke-width="1.6"/><text x="${p.x}" y="${p.y + 3}" fill="var(--text)" font-size="10" text-anchor="middle">${escapeHtml(id.slice(0, 6))}</text><title>${escapeHtml(label)}</title></g>`;
    }
    svg.innerHTML = out;
    svg.style.display = "block";
  }
}
$("graph-refresh")?.addEventListener("click", loadMemoryGraph);
$("link-save")?.addEventListener("click", async () => {
  const from_id = $("link-from").value.trim(); const to_id = $("link-to").value.trim();
  if (!from_id || !to_id) return;
  const res = await fetch("/api/memory/link", {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ from_id, to_id, kind: $("link-kind").value }),
  });
  if (res.ok) { await loadMemoryGraph(); }
});

export { loadMemoryGraph };
