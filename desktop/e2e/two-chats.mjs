// Two chats whose agents use the browser at the same time, and encrypted
// live connections. The model is scripted per chat by its message.
import { readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { shot, sleep, until } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };
const ROUNDS = 24;
const page = (x) => `<!doctype html><title>Page ${x}</title><h1>Page ${x}</h1><input id="t" style="font-size:24px;width:90%"><p id="o"></p><script>
let frames = 0; (function f() { frames++; requestAnimationFrame(f); })();
t.oninput = () => { o.textContent = "Length " + t.value.length; fetch("/log?p=${x}&f=" + frames + "&v=" + t.value); };</script>`;

export async function twoChatChecks(check, ui) {
  const seen = {}, frames = {};
  const server = createServer((req, res) => {
    const url = new URL(req.url, "http://x");
    if (url.pathname === "/log") {
      const p = url.searchParams.get("p");
      seen[p] = url.searchParams.get("v");
      (frames[p] ||= []).push(Number(url.searchParams.get("f")));
      return res.end("{}");
    }
    if (req.method === "GET") { res.setHeader("content-type", "text/html"); return res.end(page(url.pathname.slice(1))); }
    let body = "";
    req.on("data", (c) => { body += c; });
    req.on("end", () => {
      const r = JSON.parse(body);
      const from = r.messages.findLastIndex((m) => m.role === "user");
      const learns = JSON.stringify(r.messages).includes("Known entries:");
      if (learns && JSON.stringify(r.messages).includes("What have you learned?")) {
        const facts = [{ kind: "fact", text: "Asks what the app has learned", entities: [], importance: 5, supersedes: null }];
        res.setHeader("content-type", "text/event-stream");
        return res.end(`data: ${JSON.stringify({ choices: [{ delta: { content: JSON.stringify({ facts }) }, finish_reason: "stop" }] })}\n\ndata: [DONE]\n\n`);
      }
      const x = /WORK-(\w)/.exec(JSON.stringify(r.messages[from]?.content))?.[1];
      const n = r.messages.slice(from).filter((m) => m.role === "tool").length;
      let call = null;
      if (r.tools?.length && x) {
        if (n === 0) call = ["browser__open", { url: `http://127.0.0.1:${server.address().port}/${x}` }];
        // Held back until it is searched for, as with a real model.
        else if (n === 1) call = ["tool_search", { query: "browser.run" }];
        else if (n < ROUNDS + 2) call = ["browser__run", { actions: [{ type: "fill", selector: "#t", value: x.repeat(n - 1) }, { type: "extract", kind: "text" }] }];
      }
      const delta = call
        ? { tool_calls: [{ index: 0, id: `${x}${n}`, function: { name: call[0], arguments: JSON.stringify(call[1]) } }] }
        : { content: x ? `READY-${x}` : "Nothing yet." };
      res.setHeader("content-type", "text/event-stream");
      setTimeout(() => res.end(`data: ${JSON.stringify({ choices: [{ delta, finish_reason: call ? "tool_calls" : "stop" }] })}\n\ndata: [DONE]\n\n`), call ? 500 : 0);
    });
  });
  await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
  const file = join(process.env.LOCALAPPDATA, "primecortex", "providers.json");
  const before = readFileSync(file, "utf8");
  const config = JSON.parse(before);
  config.custom_providers.test.base_url = `http://127.0.0.1:${server.address().port}/v1`;
  config.providers = { ...config.providers, openai: { api_key: "sk-invalid-test", enabled: true } };
  writeFileSync(file, JSON.stringify(config));

  const newChat = async () => {
    const id = () => ui.eval(`import("/ui/js/state.js").then((m) => m.currentId)`);
    const old = await id();
    await ui.eval(`document.getElementById("new-session").click()`);
    const now = await until("new chat", async () => { const v = await id(); return v && v !== old && v; });
    await sleep(500);
    return now;
  };
  const say = (text) => ui.eval(`(() => { const p = document.getElementById("prompt"); p.value = ${JSON.stringify(text)}; p.dispatchEvent(new Event("input", { bubbles: true })); p.closest("form").requestSubmit(); })()`);
  const go = (id) => ui.eval(`import("/ui/js/sessions.js").then((m) => m.openSession(${JSON.stringify(id)}))`);
  const transcript = () => ui.eval(`document.getElementById("transcript").innerText`);
  const front = () => ui.eval(`document.querySelector("[data-native-tab].active")?.innerText || ""`);
  const typed = (x) => (seen[x] || "").length;

  await check("two chats use the browser at the same time", async () => {
    const a = await newChat();
    await say("WORK-a");
    await until("a types", () => typed("a") >= 2, 40000);
    const b = await newChat();
    await say("What have you learned?");
    await until("answer beside the running chat", async () => (await transcript()).includes("Nothing yet."), 15000);
    assert(typed("a") < ROUNDS, "the first chat was already done");
    assert(!(await transcript()).includes("WORK-a"), "the other chat is in this one");
    await say("WORK-b");
    await until("b types", () => typed("b") >= 2, 40000);
    await until("tab of b in front", async () => (await front()).includes("Page b"));
    shot("50-chat-b");
    const hidden = typed("a");
    assert(hidden < ROUNDS, "the first chat was already done");
    await until("a goes on behind", () => typed("a") > hidden, 15000);
    assert((await front()).includes("Page b"), "the other chat took the panel");
    await go(a);
    await until("tab of a in front", async () => (await front()).includes("Page a"));
    shot("51-chat-a");
    await until("a done", async () => (await transcript()).includes("READY-a"), 60000);
    await go(b);
    await until("b done", async () => (await transcript()).includes("READY-b"), 60000);
    for (const x of ["a", "b"]) {
      assert(seen[x] === x.repeat(ROUNDS), `${x}: ${seen[x]}`);
      const f = frames[x];
      assert(f.every((v, i) => !i || v > f[i - 1]), `page ${x} stood still: ${f}`);
    }
    return `frames ${frames.a.at(-1)} and ${frames.b.at(-1)}`;
  });
  await check("the app learns from a chat without being told to", async () => {
    const known = () => ui.eval(`fetch("/api/memory?q=").then((r) => r.json()).then((d) => d.memories.map((m) => m.text))`);
    await until("learned", async () => (await known()).includes("Asks what the app has learned"), 20000);
    await ui.eval(`document.querySelector('[data-view="memory"]').click()`);
    await until("on the page", () => ui.eval(`document.getElementById("memory-list").innerText.includes("Asks what the app has learned")`));
    shot("52-learned");
    await ui.eval(`document.querySelector(".subnav.open .subnav-back")?.click()`);
  });
  await check("an encrypted live connection arrives and a refusal is explained", async () => {
    const message = await ui.eval(`(async () => {
      const { ticket } = await (await fetch("/api/live/ticket", { method: "POST" })).json();
      const ws = new WebSocket("ws://" + location.host + "/api/live/ws?ticket=" + ticket);
      return new Promise((done) => {
        ws.onopen = () => ws.send(JSON.stringify({ type: "start", backend: "openai" }));
        ws.onmessage = (e) => { const m = JSON.parse(e.data); if (m.type === "error") done(m.message); };
        ws.onclose = () => done("closed without a reason");
      });
    })()`);
    assert(message.includes("Incorrect API key"), message);
  });
  await check("the current Gemini Live models are offered", async () => {
    const models = await ui.eval(`fetch("/api/live/config").then((r) => r.json()).then((c) => c.gemini_api_models)`);
    for (const m of ["gemini-live-1", "gemini-live-duplex-1"]) assert(models.includes(m), models.join());
  });
  writeFileSync(file, before);
  server.close();
}
