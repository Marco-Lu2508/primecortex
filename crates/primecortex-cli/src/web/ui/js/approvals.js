// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { currentId, transcript } from "./state.js";

async function askApproval(payload) {
  const box = document.createElement("div"); box.className = "approval";
  const label = document.createElement("div");
  label.textContent = "Approval needed: " + payload.tool + " " + JSON.stringify(payload.arguments || {});
  const yes = document.createElement("button"); yes.type = "button"; yes.className = "btn accent"; yes.textContent = "Approve (y)";
  const no = document.createElement("button"); no.type = "button"; no.className = "btn secondary"; no.textContent = "Deny (n)";
  const answer = async (approved) => {
    yes.remove(); no.remove();
    box.style.opacity = "0.75";
    label.textContent = (approved ? "✓ Freigegeben: " : "✕ Abgelehnt: ") + payload.tool;
    await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/approve", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ approval_id: payload.approval_id, approved }),
    });
  };
  yes.onclick = () => answer(true); no.onclick = () => answer(false);
  box.append(label, yes, no); transcript.appendChild(box); transcript.scrollTop = transcript.scrollHeight;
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
  d.textContent = "self-refine round " + payload.round + (payload.continue ? " (continue)" : " (final)") + ": " + (payload.feedback || "");
  transcript.appendChild(d); transcript.scrollTop = transcript.scrollHeight;
}

function addSteerCard(payload) {
  const d = document.createElement("div"); d.className = "steer-card";
  d.textContent = "steer from " + (payload.from || "browser") + ": " + (payload.text || "");
  transcript.appendChild(d); transcript.scrollTop = transcript.scrollHeight;
}

export { addRefineCard, addSteerCard, addTaskCard, askApproval, taskCards };
