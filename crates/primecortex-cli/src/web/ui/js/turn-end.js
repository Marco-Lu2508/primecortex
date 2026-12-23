// Says why a task ended before it was done, with a button to go on.
import { addMsg } from "./markdown.js";
import { t } from "./i18n.js";
import { $ } from "./state.js";

/** Text key for the `stop_reason` of a turn that did not end cleanly. */
function earlyEndKey(reason, hasText) {
  if (reason === "max_turn_requests") return "dyn_note_max_steps";
  if (reason === "stall_aborted" || reason === "loop_guard") return "dyn_note_stall";
  if (reason === "budget_exhausted") return "dyn_note_budget";
  if (reason === "output_truncated" || reason === "degenerate_output") return "dyn_note_cut_off";
  return hasText ? "" : "dyn_note_no_reply";
}

function explainEarlyEnd(payload, text) {
  if (!payload || payload.finished_cleanly !== false || payload.cancelled) return;
  const key = earlyEndKey(String(payload.stop_reason || ""), Boolean(String(text || "").trim()));
  if (!key) return;
  const note = addMsg("system", t(key, payload.steps || 0));
  const go = document.createElement("button");
  go.type = "button";
  go.className = "btn secondary pc-continue";
  go.textContent = t("dyn_note_continue");
  go.addEventListener("click", () => {
    const prompt = $("prompt");
    go.remove();
    prompt.value = t("dyn_note_continue_msg");
    $("chat-form").requestSubmit();
  });
  note.append(go);
  // The chat scrolled down before the button was there.
  const list = $("transcript");
  list.scrollTop = list.scrollHeight;
}

export { earlyEndKey, explainEarlyEnd };
