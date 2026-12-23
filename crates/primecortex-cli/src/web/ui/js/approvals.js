// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { t } from "./i18n.js";
import { currentId, transcript } from "./state.js";

/** Requests on the screen that wait for an answer. */
const openRequests = new Set();
function approveOpenRequests() {
  for (const answer of [...openRequests]) void answer(true);
}

async function askApproval(payload, target = transcript, sessionId = currentId) {
  const box = document.createElement("div"); box.className = "approval";
  const label = document.createElement("div");
  label.className = "approval-q";
  label.textContent = t("dyn_approval_needed", payload.tool, JSON.stringify(payload.arguments || {}));
  const actions = document.createElement("div"); actions.className = "approval-actions";
  const always = document.createElement("button"); always.type = "button"; always.className = "btn secondary approval-always"; always.textContent = t("dyn_always_allow_btn");
  const yes = document.createElement("button"); yes.type = "button"; yes.className = "btn accent approval-allow-btn"; yes.textContent = t("dyn_allow_btn");
  const no = document.createElement("button"); no.type = "button"; no.className = "btn secondary approval-cancel-btn"; no.textContent = t("dyn_cancel_word");
  const answer = async (approved, remember = false) => {
    if (!approved) remember = false;
    openRequests.delete(answer);
    actions.remove();
    box.style.opacity = "0.75";
    label.textContent = (approved ? t("dyn_approved_prefix", payload.tool) : t("dyn_denied_prefix", payload.tool));
    await fetch("/api/sessions/" + encodeURIComponent(sessionId) + "/approve", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ approval_id: payload.approval_id, approved, remember }),
    });
    // The tool card below shows what ran; only a refusal needs its own line.
    if (approved) box.remove();
  };
  openRequests.add(answer);
  yes.onclick = () => answer(true); no.onclick = () => answer(false);
  always.onclick = () => answer(true, true);
  actions.append(always, no, yes);
  box.append(label, actions); target.appendChild(box); target.scrollTop = target.scrollHeight;
  yes.focus();
}

const taskCards = new Map();
function addTaskCard(payload) {
  let card = taskCards.get(payload.id);
  if (!card) { card = document.createElement("div"); card.className = "task-card"; transcript.appendChild(card); if (payload.id) taskCards.set(payload.id, card); }
  card.innerHTML = "";
  const head = document.createElement("div"); head.textContent = "@" + (payload.agent_id || "agent") + " (" + (payload.status || "running") + ")";
  card.appendChild(head);
  if (payload.result) { const r = document.createElement("div"); r.textContent = payload.result; card.appendChild(r); }
  if (payload.error) { const e = document.createElement("div"); e.style.color = "var(--red)"; e.textContent = payload.error; card.appendChild(e); }
  transcript.scrollTop = transcript.scrollHeight;
}

function addRefineCard(payload) {
  const d = document.createElement("div"); d.className = "refine";
  d.textContent = t("dyn_refine_round", payload.round, payload.continue ? t("dyn_continue_word") : t("dyn_final_word"), payload.feedback || "");
  transcript.appendChild(d); transcript.scrollTop = transcript.scrollHeight;
}

function addSteerCard(payload) {
  const d = document.createElement("div"); d.className = "steer-card";
  d.textContent = t("dyn_steer_from", payload.from || t("dyn_from_browser"), payload.text || "");
  transcript.appendChild(d); transcript.scrollTop = transcript.scrollHeight;
}

export { addRefineCard, addSteerCard, addTaskCard, approveOpenRequests, askApproval, taskCards };
