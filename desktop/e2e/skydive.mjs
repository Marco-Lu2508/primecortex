// Desktop control through the real app: a fake model clicks and types in
// another program's window, then the user stops it and takes over.
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { OUT, shot, sleep, until } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };

/** Input without the app's marker, so it counts as the user's own. */
function userInput(script) {
  const api = `Add-Type -Namespace Pc -Name In -MemberDefinition '[DllImport("user32.dll")] public static extern void keybd_event(byte k, byte s, uint f, System.UIntPtr e); [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, System.UIntPtr e);';`;
  const ps = spawn("powershell.exe", ["-NoProfile", "-Command", `${api} 'ready'; [Console]::Out.Flush(); [void][Console]::In.ReadLine(); ${script}`]);
  const ready = new Promise((ok) => ps.stdout.once("data", ok));
  return { ready, fire: () => new Promise((ok) => { ps.on("exit", ok); ps.stdin.write("\n"); }) };
}

export async function skydiveChecks(check, ui, gemini) {
  const dir = mkdtempSync(join(tmpdir(), "pc-target-"));
  const target = spawn("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", join(import.meta.dirname, "target.ps1"), "-Dir", dir], { stdio: "inherit" });
  const state = () => ui.eval(`document.getElementById("live-control-state").textContent`);
  const command = (cmd) => ui.eval(`window.__pcSkydive(${JSON.stringify(cmd)})`);
  const saved = join(dir, "saved.txt");
  let at;

  await check("skydive starts and sends the screen", async () => {
    await command({ action: "toggle" });
    await until("setup", () => gemini.setup, 20000);
    const names = gemini.setup.tools[0].functionDeclarations.map((f) => f.name);
    assert(names.includes("screen.act") && names.includes("screen.annotate"), names.join());
    await until("frame", () => gemini.frames.length > 0);
    at = await until("target window", () => existsSync(join(dir, "points.json")) && JSON.parse(readFileSync(join(dir, "points.json"), "utf8")));
    await sleep(1500);
    const jpeg = gemini.frames.at(-1).jpeg;
    assert(jpeg[0] === 0xff && jpeg[1] === 0xd8, "not a JPEG");
    writeFileSync(join(OUT, "06-model-view.jpg"), jpeg);
    shot("07-bar");
    return `${gemini.frames.length} frames, ${Math.round(jpeg.length / 1024)} KB`;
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
  target.kill();
}
