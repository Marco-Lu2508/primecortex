// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { pollBackground } from "./audit.js";
import { loadMentions } from "./mentions.js";
import { safeUrl } from "./sanitize.js";
import { loadSessions } from "./sessions.js";
import { t } from "./i18n.js";
import { $, pendingAttachments } from "./state.js";

// ---- Multimodal Attachment Upload (Drag-&-Drop, Picker, Strg+V Paste) ----

function formatBytesHuman(n) {
  if (!n || n < 1024) return (n || 0) + " B";
  if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB";
  return (n / (1024 * 1024)).toFixed(1) + " MB";
}

function renderAttachmentPreviewBar() {
  const bar = $("attach-preview-bar");
  if (!bar) return;
  bar.innerHTML = "";
  if (pendingAttachments.length === 0) {
    bar.classList.remove("has-items");
    return;
  }
  bar.classList.add("has-items");
  pendingAttachments.forEach((att, idx) => {
    const chip = document.createElement("div");
    chip.className = "attach-chip";
    if (att.preview_kind === "image" && att.download_url) {
      const img = document.createElement("img");
      img.src = safeUrl(att.download_url);
      img.alt = att.filename;
      chip.appendChild(img);
    }
    const meta = document.createElement("div");
    meta.className = "attach-chip-meta";
    const nm = document.createElement("span");
    nm.className = "attach-chip-name";
    nm.textContent = att.filename;
    const sz = document.createElement("span");
    sz.className = "attach-chip-size";
    sz.textContent = (att.preview_kind || "file").toUpperCase() + ", " + formatBytesHuman(att.size_bytes);
    meta.appendChild(nm);
    meta.appendChild(sz);
    chip.appendChild(meta);
    const rm = document.createElement("button");
    rm.type = "button";
    rm.className = "attach-chip-rm";
    rm.title = t("dyn_remove_attachment");
    rm.textContent = "×";
    rm.addEventListener("click", () => {
      pendingAttachments.splice(idx, 1);
      renderAttachmentPreviewBar();
    });
    chip.appendChild(rm);
    bar.appendChild(chip);
  });
}

function renderMessageAttachmentCards(msgNode, atts) {
  const wrap = document.createElement("div");
  wrap.className = "msg-attachments";
  for (const att of atts) {
    const link = document.createElement("a");
    link.className = "msg-attach-card";
    link.href = safeUrl(att.download_url);
    link.target = "_blank";
    link.rel = "noopener";
    if (att.preview_kind === "image") {
      const img = document.createElement("img");
      img.className = "msg-attach-thumb";
      img.src = safeUrl(att.download_url);
      img.alt = att.filename;
      link.appendChild(img);
    } else {
      const badge = document.createElement("span");
      badge.className = "attach-badge";
      badge.textContent = att.preview_kind || "file";
      const lbl = document.createElement("span");
      lbl.textContent = att.filename + " (" + formatBytesHuman(att.size_bytes) + ")";
      link.appendChild(badge);
      link.appendChild(lbl);
    }
    wrap.appendChild(link);
  }
  msgNode.prepend(wrap);
}

async function uploadBrowserFiles(fileList) {
  for (const file of Array.from(fileList || [])) {
    if (!file || file.size === 0) continue;
    const dataUrl = await new Promise((resolve, reject) => {
      const fr = new FileReader();
      fr.onload = () => resolve(String(fr.result || ""));
      fr.onerror = () => reject(fr.error);
      fr.readAsDataURL(file);
    }).catch(() => null);
    if (!dataUrl) continue;
    const comma = dataUrl.indexOf(",");
    const b64 = comma >= 0 ? dataUrl.slice(comma + 1) : dataUrl;
    const res = await fetch("/api/attachments", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        filename: file.name || "pasted-file",
        mime_type: file.type || "",
        data_base64: b64,
      }),
    }).catch(() => null);
    if (res && res.ok) {
      const meta = await res.json();
      pendingAttachments.push(meta);
      renderAttachmentPreviewBar();
    }
  }
}

$("attach-file-btn")?.addEventListener("click", () => $("file-upload-input")?.click());
$("file-upload-input")?.addEventListener("change", (ev) => {
  uploadBrowserFiles(ev.target.files);
  ev.target.value = "";
});
$("prompt")?.addEventListener("paste", (ev) => {
  const files = ev.clipboardData?.files;
  if (files && files.length > 0) {
    ev.preventDefault();
    uploadBrowserFiles(files);
  }
});
const composerForm = $("chat-form");
if (composerForm) {
  composerForm.addEventListener("dragover", (ev) => {
    ev.preventDefault();
    composerForm.classList.add("drag-over");
  });
  composerForm.addEventListener("dragleave", () => composerForm.classList.remove("drag-over"));
  composerForm.addEventListener("drop", (ev) => {
    ev.preventDefault();
    composerForm.classList.remove("drag-over");
    if (ev.dataTransfer?.files?.length) uploadBrowserFiles(ev.dataTransfer.files);
  });
}

loadSessions();
loadMentions();
pollBackground();

export { composerForm, formatBytesHuman, renderAttachmentPreviewBar, renderMessageAttachmentCards, uploadBrowserFiles };
