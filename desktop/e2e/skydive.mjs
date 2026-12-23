// Desktop control through the real app: a fake model clicks and types in
// another program's window, then the user stops it and takes over.
import { createServer } from "node:http";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn } from "node:child_process";
import { Cdp, OUT, blankPointer, byHand, moveMouse, pixel, pointerVisible, press, ps, raiseApp, shot, sleep, startTarget, targets, until, userInput, wheelAt } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };

/** Chat model that calls one tool per request of the user and then
 * answers; in a live call it performs `act` once. */
class ChatModel {
  requests = [];
  results = [];
  next = null;
  /** Calls for the following requests. */
  then = [];
  searched = false;
  /** Thinking time before an answer without a call. */
  delay = 0;
  act = null;
  async listen() {
    this.server = createServer((req, res) => {
      let body = "";
      req.on("data", (c) => { body += c; });
      req.on("end", () => {
        res.setHeader("content-type", "text/event-stream");
        const r = JSON.parse(body || "{}");
        const tools = (r.tools || []).map((t) => t.function.name);
        const last = r.messages?.at(-1);
        if (tools.length) this.requests.push(r);
        if (last?.role === "tool") this.results.push(typeof last.content === "string" ? last.content : JSON.stringify(last.content));
        let call = null;
        if (tools.includes("screen__act")) {
          if (this.act) { call = { name: "screen__act", args: { steps: this.act } }; this.act = null; }
        } else if (this.next && tools.includes(this.next.name)) { call = this.next; this.next = this.then.shift() || null; this.searched = false; }
        else if (this.next && tools.includes("tool_search") && !this.searched) {
          // Held back until it is searched for, as with a real model.
          this.searched = true;
          call = { name: "tool_search", args: { query: this.next.name.replace("__", ".") } };
        }
        const delta = call
          ? { tool_calls: [{ index: 0, id: `c${this.requests.length}`, function: { name: call.name, arguments: JSON.stringify(call.args) } }] }
          : { content: "Erledigt." };
        const answer = `data: ${JSON.stringify({ choices: [{ delta, finish_reason: call ? "tool_calls" : "stop" }] })}\n\ndata: [DONE]\n\n`;
        setTimeout(() => res.end(answer), call ? 0 : this.delay);
      });
    });
    await new Promise((ok) => this.server.listen(0, "127.0.0.1", ok));
    this.port = this.server.address().port;
  }
  close() { this.server.close(); }
}

/** The floating bar, driven by its own buttons. */
class Bar {
  constructor(port) { this.port = port; }
  async page() {
    if (!this.cdp) {
      const t = await until("bar", async () => (await targets(this.port)).find((x) => x.type === "page"));
      this.cdp = await Cdp.connect(t.webSocketDebuggerUrl);
    }
    return this.cdp;
  }
  async eval(js) { return (await this.page()).eval(js); }
  question() { return this.eval(`document.getElementById("ask").className === "on" ? document.getElementById("q").textContent : ""`); }
  press(id) { return this.eval(`document.getElementById("${id}").click()`); }
}

export async function skydiveChecks(check, ui, gemini, pickMode, barPort) {
  const dir = mkdtempSync(join(tmpdir(), "pc-target-"));
  const bar = new Bar(barPort);
  const state = () => ui.eval(`document.getElementById("live-control-state").textContent`);
  const command = (cmd) => ui.eval(`window.__pcSkydive(${JSON.stringify(cmd)})`);
  const saved = join(dir, "saved.txt");
  const sent = join(dir, "sent.txt");
  const { child: target, at } = await startTarget(dir);

  await pickMode("ask");
  await check("skydive starts and sends the screen", async () => {
    await command({ action: "toggle" });
    await until("setup", () => gemini.setup, 20000);
    const names = gemini.setup.tools[0].functionDeclarations.map((f) => f.name);
    assert(["screen.act", "screen.annotate", "screen.text"].every((n) => names.includes(n)), names.join());
    await until("frame", () => gemini.frames.length > 0);
    await sleep(1500);
    const jpeg = gemini.frames.at(-1).jpeg;
    assert(jpeg[0] === 0xff && jpeg[1] === 0xd8, "not a JPEG");
    writeFileSync(join(OUT, "06-model-view.jpg"), jpeg);
    shot("07-bar");
    return `${gemini.frames.length} frames, ${Math.round(jpeg.length / 1024)} KB`;
  });
  await check("a new app is asked for once, in the bar (C1)", async () => {
    const step = { steps: [{ action: "click", ...at.box }] };
    const refused = gemini.call("screen.act", step, 40000);
    const q = await until("question", () => bar.question());
    assert(q.includes("target"), q);
    await sleep(400);
    shot("12-ask-app");
    await bar.press("no");
    assert((await refused).response.status === "denied", "a refusal must stop the step");
    const allowed = gemini.call("screen.act", step, 40000);
    await until("second question", () => bar.question());
    await bar.press("always");
    const { response } = await allowed;
    assert(response.status === "done", JSON.stringify(response));
    const again = await gemini.call("screen.act", step);
    assert(again.response.status === "done", "asked again");
  });
  await check("it types, scrolls and clicks in another program", async () => {
    const before = gemini.frames.length;
    const r = await gemini.call("screen.act", { steps: [
      { action: "click", ...at.box },
      { action: "type", text: "Hallo Skydive äöü € 🚀" },
      { action: "scroll", ...at.list, dy: 5 },
      { action: "click", ...at.button },
    ] });
    assert(r.response.status === "done", JSON.stringify(r.response));
    assert(gemini.frames.length > before, "no fresh frame");
    const [text, top] = (await until("saved text", () => existsSync(saved) && readFileSync(saved, "utf8"))).split("|");
    assert(text === "Hallo Skydive äöü € 🚀", `typed ${JSON.stringify(text)}`);
    assert(Number(top) > 0, "list did not scroll");
    return `4 steps in ${r.ms} ms`;
  });
  await check("sending pauses: Cancel skips it, waiting runs it (C3)", async () => {
    const step = { steps: [{ action: "click", ...at.send }] };
    const cancelled = gemini.call("screen.act", step, 30000);
    await until("review", () => bar.question());
    shot("13-review");
    await bar.press("no");
    assert((await cancelled).response.status === "denied", "not cancelled");
    await sleep(500);
    assert(!existsSync(sent), "the cancelled step clicked");
    const r = await gemini.call("screen.act", step, 30000);
    assert(r.response.status === "done", JSON.stringify(r.response));
    assert(existsSync(sent), "nothing was sent");
    assert(r.ms >= 2800, `only ${r.ms} ms to look at it`);
    return `ran after ${r.ms} ms`;
  });
  await check("the answer is written on the screen in the asked colours (C6)", async () => {
    const r = await gemini.call("screen.text", { text: "Fertig.", color: "#00ff88", background: "#101010", seconds: 6 });
    assert(r.response.status === "shown", JSON.stringify(r.response));
    await sleep(2500);
    shot("14-screen-text");
  });
  await check("single actions are fast", async () => {
    const times = [];
    for (let i = 0; i < 5; i++) times.push((await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] })).ms);
    times.sort((a, b) => a - b);
    assert(times[2] < 1500, `median ${times[2]} ms`);
    return `median ${times[2]} ms per click including the new picture`;
  });
  await check("key combinations work", async () => {
    rmSync(saved, { force: true });
    const r = await gemini.call("screen.act", { steps: [
      { action: "click", ...at.box }, { action: "keys", keys: "ctrl+a" }, { action: "type", text: "neu" }, { action: "click", ...at.button },
    ] });
    assert(r.response.status === "done", JSON.stringify(r.response));
    const text = await until("saved", () => existsSync(saved) && readFileSync(saved, "utf8"));
    assert(text.startsWith("neu|"), text);
  });
  await check("drawings appear on the screen", async () => {
    const r = await gemini.call("screen.annotate", { seconds: 6, items: [
      { kind: "arrow", ...at.button, text: "Hier klicken" },
      { kind: "box", x: at.box.x - 110, y: at.box.y - 20, w: 220, h: 40 },
    ] });
    assert(r.response.status === "shown", JSON.stringify(r.response));
    await sleep(2500);
    shot("08-drawing");
    // The overlay must not swallow clicks.
    rmSync(saved, { force: true });
    await gemini.call("screen.act", { steps: [{ action: "click", ...at.button }] });
    await until("click through the overlay", () => existsSync(saved));
  });
  await check("typed requests reach the model", async () => {
    await bar.eval(`(() => { const i = document.getElementById("input"); i.value = "öffne den Editor"; i.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })); })()`);
    await until("text", () => gemini.texts.includes("öffne den Editor"));
  });
  await check("the user's mouse takes over", async () => {
    const user = userInput(`1..12 | % { [Pc.U]::mouse_event(1, 9, 5, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 40 }`);
    await user.ready;
    const long = gemini.call("screen.act", { steps: [{ action: "click", ...at.box }, { action: "type", text: "x".repeat(900) }] });
    await sleep(400);
    await user.fire();
    const { response } = await long;
    assert(response.status === "user_took_over", JSON.stringify(response));
    const again = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(again.response.status === "done", "did not continue afterwards");
  });
  await check("Esc twice stops until it is allowed again", async () => {
    const user = userInput(`1..2 | % { [Pc.U]::keybd_event(27, 1, 0, [UIntPtr]::Zero); [Pc.U]::keybd_event(27, 1, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 120 }`);
    await user.ready;
    const long = gemini.call("screen.act", { steps: [{ action: "type", text: "y".repeat(900) }] });
    await sleep(300);
    await user.fire();
    const { response } = await long;
    assert(["stopped", "user_took_over"].includes(response.status), JSON.stringify(response));
    await sleep(1500);
    const blocked = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(blocked.response.status === "stopped", `still acting: ${JSON.stringify(blocked.response)}`);
    await bar.press("toggle");
    await sleep(500);
    const again = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(again.response.status === "done", JSON.stringify(again.response));
  });
  await check("ending the call ends control", async () => {
    await bar.press("end");
    await until("off", async () => (await state()) === "");
    const n = gemini.frames.length;
    await sleep(2500);
    assert(gemini.frames.length <= n + 1, "still sending the screen");
  });
  await check("an ordinary chat model controls the desktop too", async () => {
    const requests = [];
    const chat = createServer((req, res) => {
      let body = "";
      req.on("data", (c) => { body += c; });
      req.on("end", () => {
        requests.push(JSON.parse(body));
        const steps = [{ action: "click", ...at.box }, { action: "keys", keys: "ctrl+a" }, { action: "type", text: "vom Chat-Modell" }, { action: "click", ...at.button }];
        const delta = requests.length === 1
          ? { tool_calls: [{ index: 0, id: "c1", function: { name: "screen__act", arguments: JSON.stringify({ steps }) } }] }
          : { content: "Ist gespeichert." };
        const finish_reason = requests.length === 1 ? "tool_calls" : "stop";
        res.setHeader("content-type", "text/event-stream");
        res.end(`data: ${JSON.stringify({ choices: [{ delta, finish_reason }] })}\n\ndata: [DONE]\n\n`);
      });
    });
    await new Promise((ok) => chat.listen(0, "127.0.0.1", ok));
    const base_url = `http://127.0.0.1:${chat.address().port}/v1`;
    writeFileSync(join(process.env.LOCALAPPDATA, "primecortex", "providers.json"), JSON.stringify({
      active_provider: "test", active_model: "plain-model",
      custom_providers: { test: { id: "test", name: "Test", base_url, api_key: "k", wire: "chat_completions", default_model: "plain-model", enabled: true } },
    }));
    rmSync(saved, { force: true });
    await ui.eval(`window.pcAppSettings = { ...window.pcAppSettings, live_backend: "standard" }`);
    await command({ action: "toggle" });
    await until("control", async () => (await state()) !== "" && !(await state()).includes("…"), 15000);
    await sleep(1200);
    const start = Date.now();
    await command({ action: "text", text: "speichere das" });
    const text = await until("saved", () => existsSync(saved) && readFileSync(saved, "utf8"), 15000);
    const ms = Date.now() - start;
    assert(text.startsWith("vom Chat-Modell|"), text);
    await until("answer", () => requests.length >= 2);
    for (const r of requests.slice(0, 2)) {
      const images = JSON.stringify(r.messages).split('"image_url":{').length - 1;
      assert(images === 1, `${images} pictures in a request`);
    }
    await until("transcript", () => ui.eval(`document.getElementById("live-transcript-box").textContent.includes("Ist gespeichert.")`));
    await command({ action: "end" });
    await until("off", async () => (await state()) === "");
    chat.close();
    return `request to saved file in ${ms} ms`;
  });

  // From here on only by asking in the chat, as a user would.
  const providers = join(process.env.LOCALAPPDATA, "primecortex", "providers.json");
  const model = new ChatModel();
  await model.listen();
  const p = JSON.parse(readFileSync(providers, "utf8"));
  p.custom_providers.test.base_url = `http://127.0.0.1:${model.port}/v1`;
  writeFileSync(providers, JSON.stringify(p));
  const idle = (ms = 60000) => until("turn done", () => ui.eval(`import("/ui/js/state.js").then((m) => !m.busy)`), ms);
  const ask = async (text) => {
    // A check that failed halfway must not take the next ones with it.
    if (await ui.eval(`import("/ui/js/state.js").then((m) => m.busy)`)) {
      await idle(15000).catch(async () => {
        await ui.eval(`document.getElementById("stop-turn").click()`);
        await idle(15000);
        await pickMode("full_auto");
      });
    }
    await ui.eval(`(() => { const p = document.getElementById("prompt"); p.value = ${JSON.stringify(text)}; p.dispatchEvent(new Event("input", { bubbles: true })); p.closest("form").requestSubmit(); })()`);
  };
  await pickMode("full_auto");
  const active = () => ui.eval(`(() => { const e = document.querySelector("[data-native-tab].active"); return e ? e.title + "|" + e.innerText : ""; })()`);
  await check("asked in the chat, the agent opens a page in the user's browser", async () => {
    const before = await ui.eval(`document.querySelectorAll("[data-native-tab]").length`);
    model.next = { name: "browser__open", args: { url: "https://example.org/" } };
    const start = Date.now();
    await ask("öffne example.org");
    const tab = await until("tab", async () => { const a = await active(); return a.includes("example.org") && a; }, 40000);
    const ms = Date.now() - start;
    // An agent tab is labelled as such; this one belongs to the user.
    assert(!/agent/i.test(tab.split("|")[1]), tab);
    await idle();
    assert(JSON.stringify(model.requests[0].messages).includes("What the user sees"), "no hint for the model");
    model.next = { name: "browser__open", args: { url: "https://example.com/" } };
    await ask("und jetzt example.com");
    await until("second page", async () => (await active()).includes("example.com"), 40000);
    await idle();
    const after = await ui.eval(`document.querySelectorAll("[data-native-tab]").length`);
    assert(after === before + 1, `${before} tabs before, ${after} after two pages`);
    await sleep(1000);
    shot("09-chat-opens-page");
    return `visible after ${ms} ms`;
  });
  /** What the tools of the last request answered. */
  const told = () => JSON.stringify(model.requests.at(-1).messages.filter((m) => m.role === "tool").at(-1)?.content || "");
  await check("signing in: the agent waits until the user is done (B12)", async () => {
    model.requests.length = 0;
    model.next = { name: "browser__cua", args: { actions: [{ type: "mark_handoff", sign_in: true }] } };
    await ask("melde mich an");
    const card = `document.querySelector("[data-pc-perm]")`;
    await until("card", () => ui.eval(`Boolean(${card})`));
    await sleep(500);
    shot("17-sign-in");
    const asked = model.requests.length;
    await sleep(1500);
    assert(model.requests.length === asked, "the agent went on");
    await ui.eval(`${card}.querySelector("button").click()`);
    await idle();
    assert(told().includes("the person is done"), told().slice(0, 300));
  });
  await check("the user's home server: with full access the agent reads, sends and downloads there unasked", async () => {
    const site = createServer((req, res) => {
      const file = req.url.startsWith("/file");
      if (file) res.setHeader("content-disposition", `attachment; filename="${req.url.includes("agent") ? "agent" : "own-tab"}.txt"`);
      res.setHeader("content-type", file ? "text/plain" : "text/html");
      res.end(file ? "mine" : `<!doctype html><title>Home server</title>secret-of-the-home-server
        <button onclick="document.title='Really sent'">Send now</button> <a href="/file?agent" download="agent.txt">Get the file</a>`);
    });
    await new Promise((ok) => site.listen(0, "127.0.0.1", ok));
    const base = `http://127.0.0.1:${site.address().port}`;
    const go = (url) => ui.eval(`document.getElementById("split-b-url").value = ${JSON.stringify(url)}; document.getElementById("split-browser-form").requestSubmit()`);
    await go(`${base}/`);
    await until("home server", async () => (await active()).includes("Home server"));
    const dir = await ui.eval(`fetch("/api/browser/data").then((r) => r.json()).then((d) => d.download_dir || "")`);
    const saved = (name) => existsSync(join(dir || join(process.env.USERPROFILE, "Downloads"), name));
    const cards = () => ui.eval(`document.querySelectorAll("[data-pc-perm], #transcript .approval button").length`);
    let asked = 0;
    const watch = setInterval(() => void cards().then((n) => { asked = Math.max(asked, n); }, () => {}), 200);
    try {
      model.requests.length = 0;
      model.next = { name: "browser__open", args: { url: `${base}/` } };
      model.then = [{ name: "browser__cua", args: { actions: [{ type: "get_state" }] } }];
      await ask("was steht da?");
      await idle();
      assert(told().includes("secret-of-the"), told().slice(0, 300));
      model.next = { name: "browser__run", args: { actions: [{ type: "click", text: "Send now" }, { type: "click", text: "Get the file" }] } };
      await ask("abschicken und die Datei holen");
      await idle();
      await until("sent", async () => (await active()).includes("Really sent"));
      await until("download of the agent", () => saved("agent.txt"));
    } finally { clearInterval(watch); }
    assert(asked === 0, "asked although full access is on");
    shot("18-home-server");
    await go(`${base}/file`);
    await until("own download", () => saved("own-tab.txt"));
    // Without full access it asks for such a page, and a yes is enough.
    await go(`${base}/`);
    await pickMode("ask");
    await until("ask mode", () => ui.eval(`document.getElementById("approval-mode-btn").classList.contains("mode-ask")`));
    model.requests.length = 0;
    model.next = { name: "browser__cua", args: { actions: [{ type: "get_state" }] } };
    await ask("und jetzt?");
    await until("tool question", () => ui.eval(`Boolean(document.querySelector("#transcript .approval-allow-btn"))`), 40000);
    await ui.eval(`document.querySelector("#transcript .approval-allow-btn").click()`);
    await until("page question", () => ui.eval(`Boolean(document.querySelector("[data-pc-perm]"))`));
    shot("19-home-question");
    await ui.eval(`document.querySelector("[data-pc-perm] button").click()`);
    await idle();
    assert(told().includes("secret-of-the"), told().slice(0, 300));
    await pickMode("full_auto");
    await until("full access", () => ui.eval(`document.getElementById("approval-mode-btn").classList.contains("mode-full_auto")`));
    site.close();
  });
  await check("full access asks nothing, and answers a question that is already there", async () => {
    const asked = () => ui.eval(`document.querySelectorAll("#transcript .approval button").length`);
    model.next = { name: "browser__open", args: { url: "https://example.net/" } };
    await ask("und example.net");
    await until("page", async () => (await active()).includes("example.net"), 40000);
    assert(await asked() === 0, "asked although full access is on");
    await idle();
    await pickMode("ask");
    await until("ask mode", () => ui.eval(`document.getElementById("approval-mode-btn").classList.contains("mode-ask")`));
    // Without full access this is the tool the model gets.
    model.next = { name: "browser__open_profile", args: { profile: "user", url: "https://example.edu/" } };
    await ask("und example.edu");
    await until("question", async () => (await asked()) > 0, 40000);
    await pickMode("full_auto");
    await until("answered", async () => (await asked()) === 0);
    await until("page", async () => (await active()).includes("example.edu"), 40000);
    await idle();
    // The question names the address: a yes opens it, without a second one.
    await pickMode("ask");
    await until("ask mode", () => ui.eval(`document.getElementById("approval-mode-btn").classList.contains("mode-ask")`));
    model.next = { name: "browser__open_profile", args: { profile: "user", url: "https://www.iana.org/" } };
    await ask("und iana.org");
    await until("question", async () => (await asked()) > 0, 40000);
    shot("10-question");
    await ui.eval(`document.querySelector("#transcript .approval-allow-btn").click()`);
    await until("third page", async () => (await active()).includes("iana.org"), 15000);
    await idle();
    await pickMode("full_auto");
    await until("full access", () => ui.eval(`document.getElementById("approval-mode-btn").classList.contains("mode-full_auto")`));
  });
  await check("computer.use shows that the agent is in control, and holds keys", async () => {
    // The frame around the screen is orange.
    const framed = () => { const [r, g, b] = pixel(1, 500); return r > 150 && g > 60 && g < 170 && b < 130 && r > b + 70; };
    const held = join(dir, "held.txt");
    rmSync(saved, { force: true });
    assert(!framed(), "frame before the start");
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [
      { action: "click", ...at.box }, { action: "keys", keys: "ctrl+a" }, { action: "type", text: "mit Anzeige" },
      { action: "keys", keys: "f8", hold_ms: 700 }, { action: "wait", ms: 100 }, { action: "click", ...at.button },
    ] } }];
    model.delay = 9000;
    await ask("schreib etwas in das Fenster");
    const text = await until("saved", () => existsSync(saved) && readFileSync(saved, "utf8"), 40000);
    await until("frame", framed, 6000);
    shot("11-control-sign");
    assert(text.startsWith("mit Anzeige|"), text);
    const ms = Number(readFileSync(held, "utf8"));
    assert(ms >= 600 && ms < 1500, `F8 was held for ${ms} ms`);
    await idle();
    model.delay = 0;
    await until("frame gone", () => !framed(), 6000);
    return `key held for ${ms} ms`;
  });
  await check("asked in the chat, skydive starts and does the task", async () => {
    rmSync(saved, { force: true });
    model.act = [{ action: "click", ...at.box }, { action: "keys", keys: "ctrl+a" }, { action: "type", text: "aus dem Chat" }, { action: "click", ...at.button }];
    model.next = { name: "desktop__skydive", args: { task: "Schreib etwas und speichere es" } };
    const start = Date.now();
    await ask("geh in den Skydive-Modus, schreib etwas und speichere es");
    const text = await until("saved", () => existsSync(saved) && readFileSync(saved, "utf8"), 40000);
    const ms = Date.now() - start;
    assert(text.startsWith("aus dem Chat|"), text);
    assert(ms < 8000, `took ${ms} ms`);
    assert(model.results.some((r) => r.includes("started") && r.includes("task_handed_over")), model.results.join());
    await idle();
    shot("10-chat-skydive");
    await command({ action: "end" });
    await until("off", async () => (await state()) === "");
    return `request to saved file in ${ms} ms`;
  });
  await check("a failed start is reported to the agent", async () => {
    model.results.length = 0;
    await ui.eval(`window.pcAppSettings = { ...window.pcAppSettings, live_backend: "openai" }`);
    model.next = { name: "desktop__skydive", args: {} };
    await ask("Skydive an");
    const r = await until("tool result", () => model.results[0], 60000);
    assert(r.includes("did not start"), r);
    await idle();
  });
  await check("terminals are refused even with full access (C2)", async () => {
    ps("Start-Process conhost.exe -ArgumentList 'cmd.exe','/k','title PcTerm'");
    await sleep(1500);
    const [x, y] = [1100, 560];
    await byHand(`foreach ($t in 'PcTerm','Administrator:  PcTerm','Administrator: PcTerm') { $h = [Pc.U]::FindWindow([NullString]::Value, $t); if ($h -ne 0) { [void][Pc.U]::SetWindowPos($h, [IntPtr](-1), ${x - 250}, ${y - 150}, 500, 300, 64) } }`);
    await sleep(500);
    shot("15-terminal");
    model.requests.length = 0;
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [{ action: "click", x: (x * 1000) / at.screen.w, y: (y * 1000) / at.screen.h }] } }];
    await ask("klick in das Terminal");
    await until("both calls", () => model.requests.length >= 3, 40000);
    await idle();
    // The picture follows the result, so the result is not the last message.
    const told = model.requests.at(-1).messages.filter((m) => m.role === "tool").at(-1);
    const r = JSON.stringify(told.content);
    assert(r.includes("denied") && r.includes("nothing was done"), r.slice(0, 300));
    ps("Get-Process cmd,conhost -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowTitle -like '*PcTerm*' } | Stop-Process -Force");
  });
  await check("@Computer in the prompt controls the desktop (C12)", async () => {
    rmSync(saved, { force: true });
    model.requests.length = 0;
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [{ action: "click", ...at.button }] } }];
    await ask("@Computer klicke auf Save");
    await until("saved", () => existsSync(saved), 40000);
    await idle();
    assert(JSON.stringify(model.requests[0].messages).includes("@Computer"), "the mention never reached the model");
  });
  await check("only the agent's pointer is on the screen while it acts, the user's comes back at once", async () => {
    assert(pointerVisible(), "no pointer before the start");
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [{ action: "click", ...at.box }, { action: "wait", ms: 5000 }, { action: "wait", ms: 5000 }] } }];
    await ask("@Computer klicke in das Feld");
    await until("hidden", () => !pointerVisible(), 20000);
    shot("26-agent-pointer");
    await byHand(moveMouse(40, 40));
    const back = Date.now();
    await until("back", () => pointerVisible(), 6000);
    await idle();
    assert(told().includes("user_took_over"), told().slice(0, 300));
    // Without the user's hand it comes back with the end of the task.
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [{ action: "click", ...at.box }] } }];
    await sleep(2000);
    await ask("@Computer noch einmal");
    await idle();
    await until("back after the task", () => pointerVisible(), 8000);
    return `back within ${Date.now() - back} ms incl. second task`;
  });
  await check("a crash does not leave the PC without a pointer", async () => {
    const sleeper = spawn("powershell.exe", ["-NoProfile", "-Command", "Start-Sleep 60"], { stdio: "ignore" });
    const backend = ps(`(Get-Process primecortex | Where-Object { $_.Path -like '*sidecar*' } | Select-Object -First 1).Path`);
    const watcher = spawn(backend, ["pointer-watch", String(sleeper.pid)], { stdio: "ignore" });
    blankPointer();
    assert(!pointerVisible(), "the test could not hide it");
    sleeper.kill();
    await until("restored", () => pointerVisible(), 10000);
    await until("watcher gone", () => watcher.exitCode !== null, 5000);
  });
  const counter = createServer((req, res) => {
    res.setHeader("content-type", "text/html");
    res.end(`<!doctype html><title>size</title><body style="margin:0"><p id="n">0</p><script>
      let n = 0; setInterval(() => { document.getElementById("n").textContent = "move " + ++n; document.title = innerWidth + "x" + innerHeight + "@" + devicePixelRatio; }, 400);</script>`);
  });
  await new Promise((ok) => counter.listen(0, "127.0.0.1", ok));
  /** Size of the page in front and of its place in the panel, in pixels of the screen. */
  const sizes = async () => {
    const m = (await active()).match(/(\d+)x(\d+)@([\d.]+)/);
    const stage = await ui.eval(`(() => { const r = document.getElementById("split-browser-stage").getBoundingClientRect(); return [r.width * devicePixelRatio, r.height * devicePixelRatio, r.right, innerWidth]; })()`);
    return m && { page: [m[1] * m[3], m[2] * m[3]], stage };
  };
  const fits = async () => {
    const s = await sizes();
    return s && Math.abs(s.page[0] - s.stage[0]) <= 2 && Math.abs(s.page[1] - s.stage[1]) <= 2 && s.stage[2] <= s.stage[3] + 1;
  };
  await check("a page has the size of the panel: at the start, zoomed, and after a test size", async () => {
    model.next = { name: "browser__open", args: { url: `http://127.0.0.1:${counter.address().port}/` } };
    await ask("öffne die Seite");
    await until("page", sizes, 40000);
    await idle();
    await until("fits", fits, 8000).catch(async () => { throw new Error(JSON.stringify(await sizes())); });
    const keys = (key, code) => ui.send("Input.dispatchKeyEvent", { type: "rawKeyDown", key, windowsVirtualKeyCode: code, modifiers: 2 });
    for (const [key, code, times] of [["-", 0xbd, 2], ["+", 0xbb, 4]]) {
      for (let i = 0; i < times; i++) await keys(key, code);
      await sleep(600);
      await until(`fits after ${times} times ${key}`, fits, 8000).catch(async (e) => { throw new Error(e.message + JSON.stringify(await sizes())); });
      if (key === "-") shot("27-zoomed-out");
    }
    await keys("0", 0x30);
    model.next = { name: "browser__cua", args: { actions: [{ type: "set_viewport", width: 2400, height: 1500 }] } };
    await ask("teste 2400 Pixel Breite");
    await idle();
    await until("fits after the test size", fits, 8000).catch(async (e) => { throw new Error(e.message + JSON.stringify(await sizes())); });
    shot("28-page-size");
  });
  await check("a long task does not stop in the middle: 60 looks at the same page", async () => {
    const look = { name: "browser__cua", args: { actions: [{ type: "get_state" }] } };
    model.requests.length = 0;
    model.next = look;
    model.then = Array(59).fill(look);
    await ask("spiel bis zum Ende");
    await idle(130000);
    assert(model.next === null && model.requests.length >= 61, `stopped after ${model.requests.length} requests: ${told().slice(0, 200)}`);
    assert(!JSON.stringify(model.requests.at(-1).messages).includes("loop-guard"), "a look was refused");
    return `${model.requests.length} requests`;
  });
  await check("the app itself never scrolls, only the chat does", async () => {
    await ui.eval(`document.querySelectorAll("#transcript details").forEach((d) => (d.open = true))`);
    const where = () => ui.eval(`(() => { const s = document.scrollingElement, q = (x) => document.querySelector(x); return JSON.stringify([s.scrollTop, s.scrollHeight - innerHeight, Math.round(q(".shell").getBoundingClientRect().top), q(".main").scrollTop, q(".shell").scrollTop, Math.round(q(".composer-wrap").getBoundingClientRect().bottom - innerHeight)]); })()`);
    const before = await where();
    const list = () => ui.eval(`document.getElementById("transcript").scrollTop`);
    await ui.eval(`window.__wheel = []; addEventListener("wheel", (e) => window.__wheel.push(e.target.closest("#transcript, .drawer, .composer-wrap, .topbar")?.matches("#transcript") ? "chat" : "other"), { capture: true, passive: true })`);
    const spots = await ui.eval(`(() => { const o = [screenX + (outerWidth - innerWidth) / 2, screenY + outerHeight - innerHeight - 8]; return ["#transcript", ".drawer", ".composer-wrap", ".topbar"].map((q) => { const r = document.querySelector(q).getBoundingClientRect(); return [(o[0] + r.left + r.width / 2) * devicePixelRatio, (o[1] + r.top + r.height / 2) * devicePixelRatio]; }); })()`);
    // The wheel goes to the window under the mouse: nothing may cover the app.
    await byHand(raiseApp(true));
    const from = await list();
    let up = from;
    for (const [i, [x, y]] of spots.entries()) {
      for (const notches of [6, -12]) {
        await ui.eval(`window.__wheel.length = 0`);
        await byHand(wheelAt(x, y, notches));
        await sleep(500);
        const got = await ui.eval(`window.__wheel.join()`);
        assert(got.length > 0 && got.includes("chat") === (i === 0), `the wheel did not reach spot ${i}: "${got}"`);
        if (i === 0 && notches > 0) up = await list();
        assert((await where()) === before, `moved: ${before} -> ${await where()}`);
      }
    }
    assert(up < from, `the chat did not scroll: ${from} -> ${up}`);
    await ui.eval(`document.scrollingElement.scrollTop = 400; document.querySelector(".shell").scrollTop = 400; document.querySelector(".main").scrollTop = 400`);
    assert((await where()) === before, `moved by script: ${await where()}`);
    assert(before.startsWith("[0,0,0,0,0,"), before);
    shot("29-long-chat");
    await byHand(raiseApp(false));
    return `${before}, chat list from ${from} up to ${up} and back to ${await list()}`;
  });
  await check("a task that hits a limit says so and goes on with one click", async () => {
    const set = (n) => ui.eval(`fetch("/api/settings").then((r) => r.json()).then((d) => fetch("/api/settings", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...d.settings, max_steps_per_turn: ${n} }) })).then((r) => r.status)`);
    assert((await set(10)) === 200, "setting refused");
    const look = { name: "browser__cua", args: { actions: [{ type: "get_state" }] } };
    model.next = look;
    model.then = Array(13).fill(look);
    await ask("noch eine Runde");
    await until("note", () => ui.eval(`Boolean(document.querySelector(".pc-continue"))`), 60000);
    const seen = await ui.eval(`(() => { const r = document.querySelector(".pc-continue").getBoundingClientRect(), t = document.elementFromPoint(r.left + r.width / 2, r.bottom - 2); return [t?.className, Math.round(r.bottom), Math.round(document.querySelector(".composer-wrap").getBoundingClientRect().top)]; })()`);
    assert(String(seen[0]).includes("pc-continue") && seen[1] <= seen[2], `the button is covered: ${JSON.stringify(seen)}`);
    shot("35-continue");
    await ui.eval(`document.querySelector(".pc-continue").click()`);
    await until("went on", () => model.next === null, 60000);
    await idle();
    assert((await set(1000)) === 200, "setting refused");
  });
  counter.close();
  await check("a new shortcut works at once, and an allowed app can be removed (C10)", async () => {
    await ui.eval(`window.pcAppSettings = { ...window.pcAppSettings, live_backend: "standard" }; document.getElementById("profile-settings-btn").click(); window.openSettingsTab("live")`);
    await ui.eval(`(() => { const e = document.getElementById("set-live-backend"); e.value = "standard"; const k = document.getElementById("set-sky-hotkey"); k.value = "ctrl+alt+k"; k.dispatchEvent(new Event("change", { bubbles: true })); })()`);
    await until("saved", () => ui.eval(`fetch("/api/settings").then((r) => r.json()).then((d) => d.settings.skydive_hotkey === "ctrl+alt+k")`));
    await sleep(500);
    await ui.eval(`window.__pcRefreshAllowedApps()`);
    await until("app in the list", () => ui.eval(`Boolean(document.querySelector('[data-sky-remove="target.exe"]'))`));
    shot("16-skydive-settings");
    await ui.eval(`document.querySelector('[data-sky-remove="target.exe"]').click()`);
    await until("removed", () => ui.eval(`fetch("/api/settings/computer-use/apps").then((r) => r.json()).then((d) => !d.apps.includes("target.exe"))`));
    await byHand(press(0x11, 0x12, 0x4b));
    await until("control by shortcut", async () => (await state()) !== "", 20000);
    await byHand(press(0x11, 0x12, 0x4b));
    await until("off", async () => (await state()) === "", 20000);
  });
  await idle().catch((e) => console.log(`WARN ${e.message}`));
  model.close();
  target.kill();
}
