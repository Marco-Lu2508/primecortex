// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { escapeHtml, safeUrl } from "./markdown.js";
import { $ } from "./state.js";

// ---- Pure-Rust Media Suite UI: Inline Video/Image Lightbox/Audio Players + TTS Vorlesen + Push-to-Talk STT ----
(function initMediaSuiteUi() {
  // Lightbox overlay for high-res generated images
  const lb = document.createElement("div");
  lb.id = "pc-media-lightbox";
  lb.style.cssText = "display:none;position:fixed;inset:0;z-index:9999;background:rgba(0,0,0,0.86);align-items:center;justify-content:center;flex-direction:column;gap:12px;padding:24px;";
  lb.innerHTML = `<img id="pc-lb-img" style="max-width:92vw;max-height:80vh;border-radius:10px;box-shadow:0 12px 48px rgba(0,0,0,0.6);" alt="Preview"><div style="display:flex;gap:10px;align-items:center;"><a id="pc-lb-dl" class="btn accent" download>Herunterladen</a><button id="pc-lb-close" class="btn secondary" type="button">Schließen</button></div>`;
  document.body.appendChild(lb);
  lb.addEventListener("click", (e) => { if (e.target === lb || e.target.id === "pc-lb-close") lb.style.display = "none"; });

  window.openMediaLightbox = (url) => {
    const img = $("pc-lb-img");
    const dl = $("pc-lb-dl");
    const safe = safeUrl(url);
    if (img) img.src = safe;
    if (dl) dl.href = safe;
    lb.style.display = "flex";
  };

  // Auto-enhance chat messages with inline media players & a "Vorlesen" button on assistant replies
  const enhanceChat = () => {
    const chat = $("chat");
    if (!chat) return;
    chat.querySelectorAll(".msg.assistant").forEach((el) => {
      if (!el.dataset.ttsWired) {
        el.dataset.ttsWired = "1";
        const bar = document.createElement("div");
        bar.style.cssText = "display:flex;align-items:center;gap:6px;margin-top:6px;opacity:0.75;";
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "btn ghost";
        btn.style.cssText = "height:24px;padding:0 8px;font-size:11px;";
        btn.textContent = "🔊 Vorlesen";
        btn.onclick = async () => {
          const rawText = (el.querySelector(".msg-body")?.innerText || el.innerText || "").replace("🔊 Vorlesen", "").trim();
          if (!rawText) return;
          btn.textContent = "⏳…";
          try {
            const r = await fetch("/api/media/tts", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ text: rawText.slice(0, 3500) }),
            });
            if (r.ok) {
              const d = await r.json();
              const audio = new Audio(`data:${d.mime_type || "audio/wav"};base64,${d.data_base64}`);
              void audio.play();
              btn.textContent = "🔊 Vorlesen";
              return;
            }
          } catch (_) {}
          if (window.speechSynthesis) {
            window.speechSynthesis.cancel();
            window.speechSynthesis.speak(new SpeechSynthesisUtterance(rawText.slice(0, 1500)));
          }
          btn.textContent = "🔊 Vorlesen";
        };
        bar.appendChild(btn);
        el.appendChild(bar);
      }
      // Render any /api/media/artifacts/... links inline as <video>, <img>+Lightbox, or <audio>
      if (!el.dataset.mediaParsed) {
        const text = el.innerText || "";
        const matches = text.match(/\/api\/media\/artifacts\/[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+/g);
        if (matches && matches.length) {
          el.dataset.mediaParsed = "1";
          const wrap = document.createElement("div");
          wrap.style.cssText = "display:flex;flex-wrap:wrap;gap:10px;margin-top:10px;";
          for (const url of [...new Set(matches)]) {
            const lower = url.toLowerCase();
            if (lower.endsWith(".mp4") || lower.endsWith(".webm")) {
              const card = document.createElement("div");
              card.style.cssText = "display:flex;flex-direction:column;gap:4px;max-width:480px;";
              card.innerHTML = `<video controls playsinline src="${escapeHtml(url)}" style="width:100%;border-radius:10px;border:1px solid var(--border);"></video><a href="${escapeHtml(url)}" download style="font-size:11px;color:var(--text-2);">⬇ Video herunterladen</a>`;
              wrap.appendChild(card);
            } else if (lower.endsWith(".png") || lower.endsWith(".jpg") || lower.endsWith(".jpeg") || lower.endsWith(".webp")) {
              const card = document.createElement("div");
              card.style.cssText = "display:flex;flex-direction:column;gap:4px;";
              card.innerHTML = `<img src="${escapeHtml(url)}" style="max-width:340px;max-height:280px;border-radius:10px;border:1px solid var(--border);cursor:zoom-in;" alt="Generated image"><a href="${escapeHtml(url)}" download style="font-size:11px;color:var(--text-2);">⬇ Bild herunterladen</a>`;
              const lbImg = card.querySelector("img");
              if (lbImg) lbImg.addEventListener("click", () => window.openMediaLightbox(url));
              wrap.appendChild(card);
            } else if (lower.endsWith(".wav") || lower.endsWith(".mp3") || lower.endsWith(".ogg")) {
              const card = document.createElement("div");
              card.style.cssText = "display:flex;flex-direction:column;gap:4px;min-width:260px;";
              card.innerHTML = `<audio controls src="${escapeHtml(url)}"></audio><a href="${escapeHtml(url)}" download style="font-size:11px;color:var(--text-2);">⬇ Audio herunterladen</a>`;
              wrap.appendChild(card);
            }
          }
          if (wrap.children.length) el.appendChild(wrap);
        }
      }
    });
  };
  const chatNode = $("chat");
  if (chatNode) {
    new MutationObserver(enhanceChat).observe(chatNode, { childList: true, subtree: true });
    enhanceChat();
  }

  // Push-to-Talk cloud STT recording on Shift+Click or fallback via /api/media/stt
  const micBtn = $("mic");
  let mediaRec = null;
  let recChunks = [];
  if (micBtn && navigator.mediaDevices && window.MediaRecorder) {
    micBtn.addEventListener("contextmenu", async (ev) => {
      ev.preventDefault();
      if (mediaRec && mediaRec.state === "recording") {
        mediaRec.stop();
        micBtn.style.color = "";
        return;
      }
      try {
        const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
        recChunks = [];
        mediaRec = new MediaRecorder(stream);
        mediaRec.ondataavailable = (e) => { if (e.data.size > 0) recChunks.push(e.data); };
        mediaRec.onstop = async () => {
          stream.getTracks().forEach((t) => t.stop());
          const blob = new Blob(recChunks, { type: mediaRec.mimeType || "audio/webm" });
          const reader = new FileReader();
          reader.onloadend = async () => {
            try {
              const r = await fetch("/api/media/stt", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ data_base64: reader.result, mime_type: blob.type }),
              });
              if (r.ok) {
                const d = await r.json();
                if (d.text && $("prompt")) {
                  $("prompt").value = ($("prompt").value ? $("prompt").value + " " : "") + d.text;
                  $("prompt").focus();
                }
              }
            } catch (_) {}
          };
          reader.readAsDataURL(blob);
        };
        mediaRec.start();
        micBtn.style.color = "#ef4444";
      } catch (_) {}
    });
  }
})();

