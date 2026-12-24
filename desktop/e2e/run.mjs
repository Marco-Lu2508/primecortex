// Windows end-to-end run of the real desktop app: UI, native browser tabs,
// agent-side automation, single instance and clean shutdown.
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { FakeGemini } from "./fake-gemini.mjs";
import { Cdp, limit, shot, sleep, targets, until } from "./lib.mjs";
import { skydiveChecks } from "./skydive.mjs";
import { shellChecks } from "./shell.mjs";
import { browserParityChecks } from "./browser-parity.mjs";
import { twoChatChecks } from "./two-chats.mjs";

const exe = process.argv[2];
const UI = 9333;
const data = join(process.env.LOCALAPPDATA, "primecortex", "desktop");
let failed = 0;
async function check(name, fn) {
  const t0 = Date.now();
  try {
    const note = await limit(fn(), 150000, "the check hangs");
    console.log(`PASS ${name} (${Date.now() - t0} ms)${note ? " " + note : ""}`);
  } catch (e) {
    failed++;
    console.log(`FAIL ${name}: ${e.message}`);
    try { shot(`fail-${name.replace(/\W+/g, "-")}`); } catch {}
  }
}
const assert = (ok, msg) => { if (!ok) throw new Error(msg); };

const gemini = new FakeGemini();
const geminiPort = await gemini.listen();
const app = spawn(exe, [], {
  env: {
    ...process.env,
    PRIMECORTEX_DESKTOP_UI_DEBUG_PORT: String(UI),
    PRIMECORTEX_LIVE_WS_OVERRIDE: `ws://127.0.0.1:${geminiPort}`,
    GEMINI_API_KEY: "test",
  },
  stdio: "inherit",
});
let exited = null;
app.on("exit", (c) => { exited = c; });

let ui, base;
const strip = () => ui.eval(`[...document.querySelectorAll("[data-native-tab]")].map((e) => ({ id: e.dataset.nativeTab, text: e.innerText, active: e.classList.contains("active"), url: e.title }))`);
const api = async (path, body, method = body ? "POST" : "GET") => {
  const r = await fetch(base + path, { method, headers: { "Content-Type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await r.text();
  assert(r.ok, `${path}: ${r.status} ${text}`);
  return text ? JSON.parse(text) : {};
};

await check("app starts and shows the UI", async () => {
  const t = await until("ui target", async () => (await targets(UI)).find((x) => x.type === "page" && x.url.startsWith("http://127.0.0.1:")), 90000);
  base = new URL(t.url).origin;
  ui = await Cdp.connect(t.webSocketDebuggerUrl);
  await until("ui ready", () => ui.eval(`Boolean(window.__pcBrowserState)`));
  await sleep(1500);
  shot("01-start");
  return base;
});
await check("browser panel shows a real page", async () => {
  await ui.eval(`document.getElementById("open-split-browser-rail").click()`);
  await until("google tab", async () => (await strip()).find((x) => x.url.includes("google")));
  await sleep(2500);
  shot("02-browser");
});
await check("address bar navigates", async () => {
  await ui.eval(`document.getElementById("split-b-url").value = "example.com"; document.getElementById("split-browser-form").requestSubmit()`);
  await until("example tab", async () => (await strip()).find((x) => x.active && x.text.includes("Example Domain")));
  await sleep(800);
  shot("03-navigate");
});
await check("back button works", async () => {
  await ui.eval(`document.getElementById("split-b-back").click()`);
  await until("back", async () => (await strip()).find((x) => x.active && x.url.includes("google")));
});
await check("model menu opens and accepts a custom id", async () => {
  await ui.eval(`document.getElementById("model-control-btn").click()`);
  await sleep(700);
  shot("04-model-menu");
  const s = await ui.eval(`(() => { const i = document.getElementById("mp-custom-input"); const b = document.getElementById("mp-custom-use"); const a = i.getBoundingClientRect(), c = b.getBoundingClientRect(); return { sameRow: Math.abs(a.top - c.top) < 6, radius: getComputedStyle(i).borderRadius }; })()`);
  assert(s.sameRow && s.radius === "10px", JSON.stringify(s));
  const m = await ui.eval(`(() => { const r = (q) => document.querySelector(q).getBoundingClientRect(); const p = r("#model-picker-popover"), a = r(".main"), h = r(".topbar"); return { over: [h.bottom - p.top, a.left - p.left, p.right - a.right, p.bottom - a.bottom].map(Math.round) }; })()`);
  assert(m.over.every((v) => v <= 0), `the menu leaves the chat area: ${JSON.stringify(m)}`);
  await ui.eval(`document.body.click()`);
});
await check("agent drives its own private tab", async () => {
  await api("/api/browser/open", { id: "shared", url: "https://example.com", width: 960, height: 720 });
  const tabs = await until("two tabs", async () => { const s = await strip(); return s.length === 2 && s; });
  assert(tabs[1].active, "agent tab is not in front");
  const mine = (await api("/api/browser/tabs/shared")).tabs;
  assert(mine.length === 1 && mine[0].url.includes("example.com"), JSON.stringify(mine));
  await sleep(1200);
  shot("05-agent-tab");
});
await check("closing the agent session keeps the user's tab", async () => {
  await api("/api/browser/shared", undefined, "DELETE");
  await until("one tab", async () => { const s = await strip(); return s.length === 1 && s[0].url.includes("google"); });
});
await check("new tab and close", async () => {
  await ui.eval(`document.getElementById("split-b-newtab").click()`);
  const s = await until("two tabs", async () => { const x = await strip(); return x.length === 2 && x; });
  await ui.eval(`document.querySelector('[data-native-close="${s[1].id}"]').click()`);
  await until("one tab", async () => (await strip()).length === 1);
});
await check("second launch focuses the running app", async () => {
  const r = spawnSync(exe, [], { timeout: 15000 });
  assert(r.status === 0, `second instance: status ${r.status} ${r.error || ""}`);
});
// Like a user: by the button, without an environment variable that lifts the lock.
const pickMode = (mode) => ui.eval(`document.querySelector('[data-approval-mode="${mode}"]').click()`);
const modeButton = () => ui.eval(`document.getElementById("approval-mode-btn").className`);
await check("other programs cannot switch full access on", async () => {
  const r = await fetch(base + "/api/approval-mode", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ mode: "full_auto" }) });
  assert(r.status === 403, `status ${r.status}`);
  assert((await api("/api/approval-mode")).mode === "ask", "mode changed");
});
await check("the button switches full access on", async () => {
  await pickMode("full_auto");
  await until("button", async () => (await modeButton()).includes("mode-full_auto"));
  assert((await api("/api/approval-mode")).mode === "full_auto", "the server still asks");
  shot("06-full-access");
});
if (ui) await browserParityChecks(check, ui, api, strip);
if (ui) await skydiveChecks(check, ui, gemini, pickMode, UI + 1);
if (ui) await twoChatChecks(check, ui);
if (ui) await shellChecks(check, ui, UI);
console.log("UI LOGS", JSON.stringify(ui?.logs || [], null, 1));
await check("closing the window stops everything", async () => {
  // By title: the process also owns the overlay and the control bar.
  const closed = execFileSync("powershell.exe", ["-NoProfile", "-Command", `
    Add-Type -Namespace Pc -Name Win -MemberDefinition '[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern System.IntPtr FindWindow(string c, string t); [DllImport("user32.dll")] public static extern bool PostMessage(System.IntPtr h, uint m, System.IntPtr w, System.IntPtr l);'
    $p = Get-Process -Id ${app.pid}; $h = [Pc.Win]::FindWindow([NullString]::Value, 'PrimeCortex')
    "main window per .NET: '$($p.MainWindowTitle)', found: $h, posted: $([Pc.Win]::PostMessage($h, 16, 0, 0))"`]);
  console.log(closed.toString().trim());
  await until("app exit", () => exited !== null, 15000);
  const left = execFileSync("powershell.exe", ["-NoProfile", "-Command", "@(Get-Process primecortex,PrimeCortex -ErrorAction SilentlyContinue).Count"]).toString().trim();
  assert(left === "0", `${left} processes left`);
});
try { console.log("BACKEND LOG\n" + readFileSync(join(data, "backend.log"), "utf8").slice(-3000)); } catch (e) { console.log("no backend log", e.message); }
app.kill();
console.log(failed ? `RESULT ${failed} failed` : "RESULT all passed");
process.exit(failed ? 1 : 0);
