// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { addSteerCard } from "./approvals.js";
import { renderAttachmentPreviewBar, renderMessageAttachmentCards } from "./attachments.js";
import { t } from "./i18n.js";
import { autoSizePrompt } from "./inspector.js";
import { addMsg } from "./markdown.js";
import { handleWebSlash } from "./mentions.js";
import { newSession } from "./sessions.js";
import { $, busy, currentApprovalMode, currentId, pendingAttachments, setPendingAttachments } from "./state.js";
import { sendTurn } from "./turn-stream.js";

$("prompt").addEventListener("keydown", (ev) => {
  if (ev.key === "Enter" && !ev.shiftKey) { ev.preventDefault(); $("chat-form").requestSubmit(); }
  if (ev.key === "Escape") $("mention-picker").classList.remove("open");
});

$("chat-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const input = $("prompt");
  const text = input.value.trim();
  const sentAttachments = pendingAttachments.slice();
  if (!text && sentAttachments.length === 0) return;
  if (busy && currentId) {
    input.value = "";
    autoSizePrompt();
    const res = await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/steer", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ text }),
    });
    if (res.ok) addSteerCard({ from: t("dyn_you_live"), text });
    return;
  }
  if (text.startsWith("/") && sentAttachments.length === 0 && handleWebSlash(text)) {
    input.value = "";
    autoSizePrompt();
    return;
  }
  if (!currentId) await newSession();
  if (!currentId) return;
  input.value = "";
  setPendingAttachments([]);
  renderAttachmentPreviewBar();
  autoSizePrompt();
  const userMsgEl = addMsg("user", text || t("dyn_analyze_attachments"));
  if (sentAttachments.length > 0 && userMsgEl) {
    renderMessageAttachmentCards(userMsgEl, sentAttachments);
  }
  await sendTurn(currentId, {
    text,
    approval_mode: currentApprovalMode,
    attachments: sentAttachments.map((a) => ({ id: a.id, filename: a.filename, mime_type: a.mime_type })),
  });
});
$("stop-turn")?.addEventListener("click", async () => {
  if (!currentId) return;
  await fetch("/api/sessions/" + encodeURIComponent(currentId) + "/cancel", { method: "POST" });
});

