// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { activateView } from "./core-views.js";
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $, inspTab, promptEl } from "./state.js";
import { renderColoredDiff } from "./workspace.js";

// Right CodeG Inspector Pane
async function loadInspector() {
  const body = $("inspector-body");
  if (!body || !$("codeg-inspector")?.classList.contains("open")) return;
  body.textContent = t("loading");
  try {
    if (inspTab === "git") {
      const [fr, dr] = await Promise.all([fetch("/api/workspace/files"), fetch("/api/workspace/diff")]);
      const fd = fr.ok ? await fr.json() : {};
      const dd = dr.ok ? await dr.json() : {};
      const st = (fd.git_status || "").trim();
      const diff = (dd.diff || "").trim();
      const branch = $("anchor-branch")?.textContent || "main";
      const cwd = $("anchor-cwd")?.textContent || "workspace";
      const fileCount = (fd.files || []).length;
      body.innerHTML =
        `<div class="insp-info-panel">` +
          `<div style="display:flex;align-items:center;justify-content:space-between;gap:6px;">` +
            `<span style="font-weight:500;color:var(--text);">${t("dyn_repository_word")}</span>` +
            `<span class="meta-pill ok">${escapeHtml(branch)}</span>` +
          `</div>` +
          `<div class="hint mono" style="font-size:11.5px;">${escapeHtml(cwd)}, ${t("dyn_files_n", fileCount)}</div>` +
        `</div>` +
        `<div class="insp-info-panel">` +
          `<div style="display:flex;align-items:center;justify-content:space-between;gap:6px;">` +
            `<span style="font-weight:500;color:var(--text);">${t("dyn_working_tree")}</span>` +
            `<span class="meta-pill">${st ? t("dyn_modified_word") : t("dyn_clean_word")}</span>` +
          `</div>` +
          `<pre class="mono" style="margin:0;white-space:pre-wrap;color:var(--text-dim);font-size:11.5px;">${escapeHtml(st || t("dyn_no_uncommitted"))}</pre>` +
        `</div>` +
        `<div style="display:flex;flex-direction:column;gap:6px;margin-top:4px;">` +
          `<button class="btn secondary" style="width:100%;justify-content:flex-start;" type="button" data-insp-action="files"><svg viewBox="0 0 24 24"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>${t("dyn_browse_files")}</button>` +
          `<button class="btn secondary" style="width:100%;justify-content:flex-start;" type="button" data-insp-action="summarize"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>${t("dyn_summarize_commits")}</button>` +
        `</div>` +
        (diff ? `<div style="font-weight:500;color:var(--text);margin-top:4px;">${t("dyn_diff_word")}</div><pre class="mono" style="margin:0;white-space:pre-wrap;">${renderColoredDiff(diff.slice(0, 6000))}</pre>` : "");
      body.querySelectorAll("[data-insp-action]").forEach((b) =>
        b.addEventListener("click", () => {
          if (b.dataset.inspAction === "files") activateView("files");
          else if (b.dataset.inspAction === "summarize") {
            const p = $("prompt"); if (p) { p.value = t("dyn_summarize_prompt"); p.focus(); p.dispatchEvent(new Event("input")); }
          }
        }));
    } else if (inspTab === "files") {
      const fr = await fetch("/api/workspace/files");
      const fd = fr.ok ? await fr.json() : { files: [] };
      body.innerHTML = "";
      for (const f of (fd.files || []).slice(0, 80)) {
        const div = document.createElement("div");
        div.className = "file-item";
        div.textContent = f;
        div.onclick = () => {
          if (promptEl) { promptEl.value += (promptEl.value ? " " : "") + "@file:" + f + " "; promptEl.focus(); promptEl.dispatchEvent(new Event("input")); }
        };
        body.appendChild(div);
      }
      if (!(fd.files || []).length) body.textContent = t("dyn_no_ws_files");
    } else {
      const sr = await fetch("/api/subagents");
      const sd = sr.ok ? await sr.json() : { subagents: [] };
      const list = sd.subagents || [];
      if (!list.length) {
        body.innerHTML = `<div class="hint">${t("dyn_no_active_subagents", sd.max_depth || 3)}</div>`;
      } else {
        body.innerHTML = list.map((s) =>
          `<div style="padding:7px 9px;border:1px solid var(--border);border-radius:8px;background:var(--bg-elev);">` +
          `<div style="display:flex;justify-content:space-between;gap:6px;"><strong class="mono">${escapeHtml(s.id)}</strong><span class="meta-pill">${escapeHtml(s.status)}</span></div>` +
          `<div class="hint" style="margin-top:3px;">${escapeHtml(s.goal || "")}</div></div>`
        ).join("");
      }
    }
  } catch (e) {
    body.textContent = t("dyn_inspector_unavailable");
  }
}
// Split-pane toggle/close/tab listeners live in the Split-Pane controller below.

document.querySelectorAll(".chip[data-prompt]").forEach((chip) => {
  chip.addEventListener("click", () => {
    $("prompt").value = chip.dataset.prompt;
    autoSizePrompt();
    $("prompt").focus();
  });
});

function autoSizePrompt() {
  const el = $("prompt");
  el.style.height = "32px";
  const next = Math.min(el.scrollHeight, 150);
  el.style.height = next + "px";
  el.style.overflowY = el.scrollHeight > 150 ? "auto" : "hidden";
}

export { autoSizePrompt, loadInspector };
