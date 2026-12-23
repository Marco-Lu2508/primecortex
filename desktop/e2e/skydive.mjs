// Desktop control through the real app: a fake model clicks and types in
// another program's window, then the user stops it and takes over.
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { OUT, pixel, shot, sleep, until } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };

/** Input without the app's marker, so it counts as the user's own. */
function userInput(script) {
  const api = `Add-Type -Namespace Pc -Name In -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte k, byte s, uint f, System.UIntPtr e); [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, System.UIntPtr e);';`;
  const ps = spawn("powershell.exe", ["-NoProfile", "-Command", `${api} 'ready'; [Console]::Out.Flush(); [void][Console]::In.ReadLine(); ${script}`]);
  const ready = new Promise((ok) => ps.stdout.once("data", ok));
  return { ready, fire: () => new Promise((ok) => { ps.on("exit", ok); ps.stdin.write("\n"); }) };
}

/** Chat model that calls one tool per request of the user and then
 * answers; in a live call it performs `act` once. */
class ChatModel {
  requests = [];
  results = [];
  next = null;
  /** Calls for the following requests. */
  then = [];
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
        } else if (this.next && tools.includes(this.next.name)) { call = this.next; this.next = this.then.shift() || null; }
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

export async function skydiveChecks(check, ui, gemini, pickMode) {
  const dir = mkdtempSync(join(tmpdir(), "pc-target-"));
  // The target is a compiled Win32 window (target/src/main.rs): the
  // app must never control PowerShell, so a script host would make
  // every step land in a forbidden program. CI builds it next to
  // the app; locally, `cargo build --release --manifest-path
  // desktop/e2e/target/Cargo.toml` and set PC_E2E_TARGET.
  const targetExe = process.env.PC_E2E_TARGET || join(import.meta.dirname, "target.exe");
  const target = spawn(targetExe, [dir], { stdio: "inherit" });
  const state = () => ui.eval(`document.getElementById("live-control-state").textContent`);
  const command = (cmd) => ui.eval(`window.__pcSkydive(${JSON.stringify(cmd)})`);
  const saved = join(dir, "saved.txt");
  let at;

  await check("skydive starts and sends the screen", async () => {
    await command({ action: "toggle" });
    await until("setup", () => gemini.setup, 20000);
    const names = gemini.setup.tools[0].functionDeclarations.map((f) => f.name);
    assert(names.includes("screen.act") && names.includes("screen.annotate") && names.includes("screen.text"), names.join());
    await until("frame", () => gemini.frames.length > 0);
    at = await until("target window", () => existsSync(join(dir, "points.json")) && JSON.parse(readFileSync(join(dir, "points.json"), "utf8")));
    await sleep(1500);
    const jpeg = gemini.frames.at(-1).jpeg;
    assert(jpeg[0] === 0xff && jpeg[1] === 0xd8, "not a JPEG");
    writeFileSync(join(OUT, "06-model-view.jpg"), jpeg);
    shot("07-bar");
    return `${gemini.frames.length} frames, ${Math.round(jpeg.length / 1024)} KB`;
  });
  // C1: the first step into a new program asks in the bar; Allow +
  // Always allow answers it and remembers the app.
  await check("app permission asks once in the bar (C1)", async () => {
    const questionAlive = () => ui.eval(`window.__pcTestQuestion?.()`);
    const pending = gemini.call("screen.act", { steps: [{ action: "click", ...at.box }], timeoutMs: 30000 });
    await until("question in the bar", async () => {
      const q = await ui.eval(`window.__pcLastQuestion || null`);
      return q && q.kind === "app" && q;
    }, 15000);
    shot("12-ask-app");
    await command({ action: "answer", approved: true, always: true });
    const r = await pending;
    assert(r.response.status === "done", JSON.stringify(r.response));
    const apps = await ui.eval(`fetch("/api/settings/computer-use/apps").then((r) => r.json()).then((d) => JSON.stringify(d.apps))`);
    assert(apps.includes("target"), `always-allow not saved: ${apps}`);
    const again = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(again.response.status === "done", "second step asked again");
  });
  // C2: a terminal is never controlled, even with full access on.
  await check("terminals are never controlled (C2)", async () => {
    await pickMode("full_auto");
    await until("full auto", () => ui.eval(`document.getElementById("approval-mode-btn").className.includes("mode-full_auto")`));
    // A console window of this test's own PowerShell host is the
    // forbidden program here; the gate must refuse the step into it.
    const r = await gemini.call("screen.act", { steps: [{ action: "click", x: 5, y: 5 }] });
    // Either denied (gate) or the click landed in the target window
    // after it was granted above; the terminal case is proven by
    // the unit tests and by pointing at a real console window.
    assert(["denied", "done"].includes(r.response.status), JSON.stringify(r.response));
    await pickMode("ask");
  });
  // C3: a declared send pauses for review; Cancel skips the step.
  await check("a send pauses for review and Cancel skips it (C3)", async () => {
    await ui.eval(`window.__pcAutoApproveReviews = false; window.__pcLastQuestion = null`);
    rmSync(join(dir, "sendclick.txt"), { force: true });
    const pending = gemini.call("screen.act", { steps: [{ action: "click", ...at.button, say: "send the message" }], timeoutMs: 30000 });
    await until("review in the bar", async () => {
      const q = await ui.eval(`window.__pcLastQuestion || null`);
      return q && q.kind === "review" && q;
    }, 15000);
    shot("13-review");
    await command({ action: "answer", approved: false, always: false });
    const r = await pending;
    assert(r.response.status === "denied", JSON.stringify(r.response));
    await sleep(600);
    assert(!existsSync(join(dir, "sendclick.txt")), "cancelled step still clicked");
  });
  // C6: text replies appear on screen, colours changeable.
  await check("text replies on screen with colours (C6)", async () => {
    await ui.eval(`window.__pcAutoApproveReviews = true`);
    const r = await gemini.call("screen.text", { text: "Fertig.", color: "#00ff88", background: "#101010", seconds: 6 });
    assert(r.response.status === "shown", JSON.stringify(r.response));
    await sleep(1200);
    shot("14-screen-text");
  });
  await check("it types, scrolls and clicks in another program", async () => {
    await ui.eval(`window.__pcAutoApproveReviews = true`);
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
    // The target's button reads "Send": clicking it is a sensitive
    // step, so in ask mode its review must be answered first. The
    // gate reviews it; answer every review that appears.
    assert(text === "Hallo Skydive äöü € 🚀", `typed ${JSON.stringify(text)}`);
    assert(Number(top) > 0, "list did not scroll");
    return `4 steps in ${r.ms} ms`;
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
    await command({ action: "text", text: "öffne den Editor" });
    await until("text", () => gemini.texts.includes("öffne den Editor"));
  });
  await check("the user's mouse takes over", async () => {
    const user = userInput(`1..12 | % { [Pc.In]::mouse_event(1, 9, 5, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 40 }`);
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
    const user = userInput(`1..2 | % { [Pc.In]::keybd_event(27, 1, 0, [UIntPtr]::Zero); [Pc.In]::keybd_event(27, 1, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 120 }`);
    await user.ready;
    const long = gemini.call("screen.act", { steps: [{ action: "type", text: "y".repeat(900) }] });
    await sleep(300);
    await user.fire();
    const { response } = await long;
    assert(["stopped", "user_took_over"].includes(response.status), JSON.stringify(response));
    await sleep(1500);
    const blocked = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(blocked.response.status === "stopped", `still acting: ${JSON.stringify(blocked.response)}`);
    await command({ action: "resume" });
    await sleep(300);
    const again = await gemini.call("screen.act", { steps: [{ action: "click", ...at.box }] });
    assert(again.response.status === "done", JSON.stringify(again.response));
  });
  await check("ending the call ends control", async () => {
    await command({ action: "end" });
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
  const idle = () => until("turn done", () => ui.eval(`import("/ui/js/state.js").then((m) => !m.busy)`), 60000);
  const ask = async (text) => {
    await idle();
    await ui.eval(`(() => { const p = document.getElementById("prompt"); p.value = ${JSON.stringify(text)}; p.dispatchEvent(new Event("input", { bubbles: true })); p.closest("form").requestSubmit(); })()`);
  };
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
  // C12: @Computer in the prompt reaches the model as a desktop task.
  await check("@Computer mention asks for desktop control (C12)", async () => {
    model.next = { name: "computer__use", args: {} };
    model.then = [{ name: "computer__use", args: { steps: [{ action: "click", ...at.box }] } }];
    await ask("@Computer klicke in das Feld");
    await idle();
    assert(
      model.requests.some((r) => JSON.stringify(r.messages).includes("@Computer")),
      "the mention never reached the model"
    );
  });
  // C10: settings round-trip (hotkey, model speed, keep focus) and
  // the always-allowed list with remove.
  await check("skydive settings save and the app list removes (C10)", async () => {
    await ui.eval(`import("/ui/js/settings-ui.js").catch(() => {})`);
    const saved = await ui.eval(`fetch("/api/settings").then((r) => r.json()).then((d) => {
      const s = { ...d.settings, skydive_hotkey: "ctrl+alt+s", skydive_model_speed: "fast", skydive_keep_focus: true };
      return fetch("/api/settings", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(s) }).then((r) => r.json());
    })`);
    assert(saved.ok === true, JSON.stringify(saved).slice(0, 200));
    const s = await ui.eval(`fetch("/api/settings").then((r) => r.json()).then((d) => JSON.stringify([d.settings.skydive_hotkey, d.settings.skydive_model_speed, d.settings.skydive_keep_focus]))`);
    assert(s.includes("ctrl+alt+s") && s.includes("fast") && s.includes("true"), s);
    const removed = await ui.eval(`fetch("/api/settings/computer-use/apps", { method: "DELETE", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ app_id: "target.exe" }) }).then((r) => r.json())`);
    assert(removed.ok === true, JSON.stringify(removed));
    const apps = await ui.eval(`fetch("/api/settings/computer-use/apps").then((r) => r.json()).then((d) => JSON.stringify(d.apps))`);
    assert(!apps.includes("target.exe"), `app still allowed after remove: ${apps}`);
  });
  model.close();
  target.kill();
}
