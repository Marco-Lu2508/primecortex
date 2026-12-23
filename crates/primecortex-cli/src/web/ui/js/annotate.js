// Annotate mode of the browser panel: point at something on the page,
// describe or try out a change, and it becomes an attachment of the next
// message. The editor runs inside the page (annotate_in_page.js in the
// tools crate): the desktop app runs it in its own tab, otherwise the
// backend does.
import { apiFetch } from "./api.js";
import { uploadBrowserFiles } from "./attachments.js";
import { t } from "./i18n.js";
import { nativeBrowser, sendNative } from "./native-browser.js";
import { $, splitBrowserId } from "./state.js";

let script = "";
let watching = 0;

function labels() {
  const texts = {};
  for (const key of ["hint", "comment", "save", "cancel", "adjust", "color", "background", "size", "weight", "padding", "radius", "text"]) {
    texts[key] = t(`dyn_annotate_${key}`);
  }
  return texts;
}

/** The annotation as text for the model. */
function annotationText(a) {
  const lines = [t("dyn_browser_annotation_summary"), a.comment, `URL: ${a.url}`];
  if (a.selector) lines.push(`Element: ${a.selector}`);
  if (a.text) lines.push(`Text: ${a.text}`);
  if (a.box) lines.push(`Position: x ${a.box.x}, y ${a.box.y}, ${a.box.w} x ${a.box.h} px`);
  for (const c of a.changes || []) lines.push(`${c.property}: ${c.from} -> ${c.to}`);
  if (a.html) lines.push(`HTML: ${a.html}`);
  return lines.filter(Boolean).join("\n");
}

async function received(annotation, jpeg) {
  const files = [];
  if (jpeg) files.push(new File([Uint8Array.from(atob(jpeg), (c) => c.charCodeAt(0))], "annotation.jpg", { type: "image/jpeg" }));
  files.push(new File([annotationText(annotation)], "annotation.txt", { type: "text/plain" }));
  await uploadBrowserFiles(files);
  $("prompt")?.focus();
}

/** Without the desktop app the page cannot call back, so ask. */
async function watch(id) {
  const mine = ++watching;
  while (mine === watching) {
    await new Promise((r) => setTimeout(r, 700));
    const res = await apiFetch("/api/browser/annotate?id=" + encodeURIComponent(id)).catch(() => null);
    const d = res?.ok ? await res.json() : { state: "closed" };
    if (d.state === "saved") await received(d.annotation, d.jpeg);
    if (d.state !== "open") return;
  }
}

async function toggleAnnotate() {
  if (nativeBrowser) {
    script ||= await apiFetch("/api/browser/annotate/script").then((r) => (r.ok ? r.text() : ""));
    if (!script) return;
    const nonce = crypto.randomUUID();
    sendNative({ type: "browser_annotate", nonce, script: `(${script})(${JSON.stringify({ labels: labels(), nonce })})` });
    return;
  }
  const id = splitBrowserId || "shared";
  const res = await apiFetch("/api/browser/annotate", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id, labels: labels() }),
  }).catch(() => null);
  if (res?.ok && (await res.json()).state === "on") void watch(id);
}

$("split-b-annotate")?.addEventListener("click", () => void toggleAnnotate());
window.__pcAnnotateToggle = () => void toggleAnnotate();
window.__pcAnnotation = (annotation, jpeg) => void received(annotation, jpeg);

export { annotationText, toggleAnnotate };
