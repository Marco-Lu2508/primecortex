// The built-in browser as a person uses it (rows B1-B13), against a small
// site of this test. What the native tabs show is read from their state
// in the UI and from the desktop picture.
import { existsSync, mkdtempSync, readFileSync, readdirSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { byHand, clickAt, press, shot, sleep, until } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };
const PAGE = `<!doctype html><title>Parity page</title><style>body{margin:0;font:24px sans-serif}h1{margin:0;padding:200px 40px;background:#def}</style>
<h1 id="headline">Hello annotation</h1><script>
Object.defineProperty(document, "modelContext", { value: { getTools: async () => [{ name: "add_to_cart", title: "Add to cart", description: "Adds the article", execute: async () => "added" }] } });
</script>`;

export async function browserParityChecks(check, ui, api, strip) {
  let loads = 0;
  const site = createServer((req, res) => {
    if (req.url.startsWith("/file")) {
      res.setHeader("content-disposition", 'attachment; filename="parity.txt"');
      res.end("downloaded by the test");
    } else if (req.url.startsWith("/page")) {
      loads++;
      res.setHeader("content-type", "text/html");
      res.setHeader("cache-control", "max-age=600");
      res.end(PAGE);
    } else { res.statusCode = 404; res.end(); }
  });
  await new Promise((ok) => site.listen(0, "127.0.0.1", ok));
  const base = `http://127.0.0.1:${site.address().port}`;
  const go = (url) => ui.eval(`document.getElementById("split-b-url").value = ${JSON.stringify(url)}; document.getElementById("split-browser-form").requestSubmit()`);
  const active = async () => (await strip()).find((x) => x.active);
  const change = (id, value) => ui.eval(`(() => { const e = document.getElementById("${id}"); if (e.type === "checkbox") e.checked = ${JSON.stringify(value)}; else e.value = ${JSON.stringify(value)}; e.dispatchEvent(new Event("change", { bubbles: true })); })()`);
  /** Middle of the browser area on the screen, in pixels. */
  const stage = () => ui.eval(`(() => { const r = document.getElementById("split-browser-stage").getBoundingClientRect(); const k = devicePixelRatio; const top = screenY + (outerHeight - innerHeight); return { x: (screenX + (outerWidth - innerWidth) / 2 + r.left + r.width / 2) * k, y: (top + r.top + 260) * k }; })()`);

  await check("visited pages are in the history and are suggested (B1)", async () => {
    await go(base + "/page");
    await until("page", async () => (await active())?.text.includes("Parity page"));
    await until("history", async () => (await api("/api/browser/history?q=parity")).entries.some((e) => e.title === "Parity page"));
    await ui.eval(`(() => { const i = document.getElementById("split-b-url"); i.focus(); i.value = "parity"; i.dispatchEvent(new Event("input", { bubbles: true })); })()`);
    const rows = await until("suggestions", () => ui.eval(`(() => { const b = document.getElementById("pc-browser-suggest"); return b.style.display === "block" && b.innerText; })()`));
    assert(rows.includes("Parity page") && /google/i.test(rows), rows);
    await sleep(500);
    shot("30-suggestions");
    await ui.eval(`document.getElementById("split-b-url").blur()`);
    await sleep(400);
  });
  await check("shortcuts work while the page has the keyboard (B13)", async () => {
    const at = await stage();
    const count = (await strip()).length;
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x11, 0x54)}`);
    await until("new tab", async () => (await strip()).length === count + 1);
    await sleep(1500);
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x11, 0x57)}`);
    await until("closed", async () => (await strip()).length === count);
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x11, 0x10, 0x54)}`);
    await until("reopened", async () => (await strip()).length === count + 1);
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x11, 0x57)}`);
    await until("closed again", async () => (await strip()).length === count);
    await until("page in front", async () => (await active())?.text.includes("Parity page"));
    const before = loads;
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x11, 0x10, 0x52)}`);
    await until("loaded again without the cache", () => loads > before);
  });
  await check("downloads go to the chosen folder (B3)", async () => {
    const dir = mkdtempSync(join(tmpdir(), "pc-down-"));
    await change("set-br-download-dir", dir);
    await until("stored", async () => (await api("/api/browser/data")).download_dir === dir);
    await sleep(700);
    await go(base + "/file");
    const file = join(dir, "parity.txt");
    await until("file", () => existsSync(file) && readFileSync(file, "utf8") === "downloaded by the test");
    await change("set-br-download-dir", "");
    return readdirSync(dir).join();
  });
  await check("the agent's permissions are stored (B4)", async () => {
    await change("set-br-perm-download", "block");
    await until("stored", async () => (await api("/api/browser/data")).permissions.download === "block");
    await change("set-br-perm-download", "ask");
    await until("back", async () => (await api("/api/browser/data")).permissions.download === "ask");
  });
  await check("an annotation reaches the message box (B7)", async () => {
    await go(base + "/page?annotate");
    await until("page", async () => (await active())?.url.includes("annotate"));
    await sleep(800);
    await ui.eval(`document.getElementById("split-b-annotate").click()`);
    await sleep(1200);
    const at = await stage();
    // Element, comment, Ctrl+Enter.
    await byHand(`${clickAt(at.x, at.y)}; ${press(0x42)}; ${press(0x49)}; ${press(0x47)}`);
    await sleep(500);
    shot("31-annotate");
    await byHand(press(0x11, 0x0d));
    const files = await until("attachments", () => ui.eval(`(() => { const c = [...document.querySelectorAll("#attach-preview-bar .attach-chip")].map((e) => e.innerText); return c.length >= 2 && c; })()`));
    assert(files.some((f) => f.includes("annotation.jpg")) && files.some((f) => f.includes("annotation.txt")), files.join(" | "));
    await sleep(400);
    shot("32-annotated");
    await ui.eval(`document.querySelectorAll("#attach-preview-bar .attach-chip-rm").forEach((b) => b.click())`);
  });
  await check("tools a page offers are shown and run (B10)", async () => {
    await ui.eval(`document.getElementById("split-b-sitetools").click()`);
    await until("tool", () => ui.eval(`document.querySelector(".pc-site-tool-btn")?.textContent === "Add to cart"`));
    shot("33-site-tools");
    await ui.eval(`document.querySelector(".pc-site-tool-btn").click()`);
    await until("result", () => ui.eval(`document.querySelector('[data-pc-bar="sitetools"]')?.innerText.includes("added")`));
    await ui.eval(`document.querySelector('[data-pc-bar="sitetools"] button').click()`);
  });
  await check("history entries can be deleted and cleared (B2)", async () => {
    const all = async () => (await api("/api/browser/history?q=")).entries;
    assert((await all()).length > 0, "no history");
    await ui.eval(`document.getElementById("profile-settings-btn").click(); window.openSettingsTab("browser-term"); document.getElementById("set-br-history-search").click()`);
    await until("list", () => ui.eval(`document.querySelectorAll(".pc-history-row").length > 0`));
    shot("34-browser-settings");
    const n = (await all()).length;
    await ui.eval(`document.querySelector(".pc-history-row .btn.ghost").click()`);
    await until("one less", async () => (await all()).length === n - 1);
    await ui.eval(`document.getElementById("set-br-clear-range").value = "all"; document.getElementById("set-br-clear").click()`);
    await until("empty", async () => (await all()).length === 0);
    await ui.eval(`document.querySelector(".subnav.open .subnav-back").click(); document.getElementById("open-split-browser-rail").click()`);
  });
  site.close();
}
