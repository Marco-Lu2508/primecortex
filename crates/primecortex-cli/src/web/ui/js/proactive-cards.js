// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { apiFetch } from "./api.js";
import { escapeHtml } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

// ---------------------------------------------------------------------------
// Block 3: Proactive Always-On Action-Cards UI (Opt-In, Read-Only Loop)
// ---------------------------------------------------------------------------
(function initProactiveActionCardsUi() {
  const toggleEl = $("proactive-optin-toggle");
  const budgetEl = $("proactive-budget-pill");
  const countEl = $("proactive-resp-count");
  const cardsEl = $("proactive-cards-list");
  const addBtn = $("proactive-add-resp");
  const runBtn = $("proactive-run-now");

  async function refreshProactive() {
    try {
      const r = await apiFetch("/api/proactive");
      if (!r.ok) return;
      const data = await r.json();
      if (toggleEl) toggleEl.checked = !!data.enabled;
      if (budgetEl) {
        const used = Math.round((data.tokens_used_today || 0) / 1000);
        const cap = Math.round((data.daily_token_budget || 50000) / 1000);
        budgetEl.textContent = `${used}k / ${cap}k Tok`;
      }
      if (countEl) {
        const n = (data.responsibilities || []).length;
        countEl.textContent = t(n === 1 ? "dyn_task_one" : "dyn_task_many", n);
      }
      if (!cardsEl) return;
      const cards = data.cards || [];
      if (!cards.length) {
        cardsEl.innerHTML = "";
        return;
      }
      cardsEl.innerHTML = cards.map((c) => {
        const pColor = c.priority === "urgent" ? "#f87171" : c.priority === "action" ? "#fbbf24" : "#94a3b8";
        return `<div class="pc-action-card" data-card-id="${escapeHtml(c.id)}" style="border:1px solid var(--border);border-left:3px solid ${pColor};border-radius:10px;padding:10px;background:rgba(255,255,255,0.03);display:flex;flex-direction:column;gap:6px;">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:6px;">
            <strong style="font-size:12.5px;color:var(--text);">${escapeHtml(c.title)}</strong>
            <span style="font-size:10px;font-weight:600;text-transform:uppercase;color:${pColor};">${escapeHtml(c.priority)}</span>
          </div>
          <div style="font-size:11.5px;color:var(--muted);line-height:1.45;">${escapeHtml(c.summary)}</div>
          <div style="font-size:11px;color:var(--text);opacity:0.82;background:rgba(0,0,0,0.22);border-radius:6px;padding:5px 7px;">${t("dyn_draft", escapeHtml(c.draft_action))}</div>
          <div style="display:flex;flex-wrap:wrap;gap:5px;margin-top:2px;">
            <button type="button" class="btn primary pc-card-act" data-act="approve" style="height:24px;font-size:11px;padding:0 8px;">${t("dyn_approve_run")}</button>
            <button type="button" class="btn secondary pc-card-act" data-act="open" data-draft="${escapeHtml(c.draft_action)}" style="height:24px;font-size:11px;padding:0 8px;">${t("dyn_open_chat")}</button>
            <button type="button" class="btn ghost pc-card-act" data-act="snooze" style="height:24px;font-size:11px;padding:0 7px;">${t("dyn_remind_later")}</button>
            <button type="button" class="btn ghost pc-card-act" data-act="ignore" style="height:24px;font-size:11px;padding:0 7px;">${t("dyn_ignore_future")}</button>
          </div>
        </div>`;
      }).join("");
      cardsEl.querySelectorAll(".pc-card-act").forEach((btn) => {
        btn.addEventListener("click", async () => {
          const cardDiv = btn.closest(".pc-action-card");
          const cardId = cardDiv?.dataset.cardId;
          const act = btn.dataset.act;
          if (!cardId || !act) return;
          if (act === "open") {
            const draft = btn.dataset.draft || "";
            if ($("prompt")) {
              $("prompt").value = draft;
              $("prompt").focus();
            }
            if ($("inbox-drawer")) $("inbox-drawer").style.display = "none";
            return;
          }
          await apiFetch(`/api/proactive/cards/${encodeURIComponent(cardId)}/action`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              action: act,
              snooze_minutes: act === "snooze" ? 60 : undefined,
            }),
          });
          refreshProactive();
        });
      });
    } catch (_) {}
  }

  toggleEl?.addEventListener("change", async () => {
    await apiFetch("/api/proactive/config", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ enabled: !!toggleEl.checked }),
    });
    refreshProactive();
  });

  addBtn?.addEventListener("click", async () => {
    const title = window.prompt(t("dyn_resp_title_prompt"));
    if (!title || !title.trim()) return;
    const instructions = window.prompt(t("dyn_resp_instr_prompt"), title.trim());
    if (!instructions || !instructions.trim()) return;
    await apiFetch("/api/proactive/responsibilities", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ title: title.trim(), instructions: instructions.trim(), enabled: true }),
    });
    refreshProactive();
  });

  runBtn?.addEventListener("click", async () => {
    runBtn.disabled = true;
    try {
      await apiFetch("/api/proactive/run-now", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      });
      await refreshProactive();
    } finally {
      runBtn.disabled = false;
    }
  });

  $("inbox-toggle")?.addEventListener("click", () => refreshProactive());
  refreshProactive();
})();

