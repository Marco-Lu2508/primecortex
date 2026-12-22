import { spawn } from "node:child_process";
import { Cdp, shot, sleep, targets, until } from "./lib.mjs";
const exe = process.argv[2];
const app = spawn(exe, [], { env: { ...process.env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=9333 --remote-allow-origins=*" }, stdio: "inherit" });
app.on("exit", (c) => console.log("APP EXIT", c));
try {
  await until("health", async () => (await fetch("http://127.0.0.1:8765/health")).ok, 40000);
  console.log("health", await (await fetch("http://127.0.0.1:8765/health")).text());
  const t = await until("main target", async () => (await targets(9333)).find((x) => x.type === "page" && x.url.includes("8765")), 30000);
  const c = await Cdp.connect(t.webSocketDebuggerUrl);
  await sleep(2500);
  shot("01-start");
  await c.eval(`document.getElementById("open-split-browser-rail").click()`);
  await sleep(3000); shot("02-browser-3s");
  await sleep(15000); shot("03-browser-18s");
  console.log("sessions", await (await fetch("http://127.0.0.1:8765/api/browser/sessions")).text());
  const t0 = Date.now();
  const r = await fetch("http://127.0.0.1:8765/api/browser/open", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id: "shared", url: "https://example.com", width: 960, height: 720 }) });
  console.log("OPEN", r.status, Date.now() - t0, "ms", await r.text());
  await sleep(3000); shot("04-after-direct-open");
  await c.eval(`document.getElementById("split-b-url").value="https://example.com"; document.getElementById("split-browser-form").requestSubmit()`);
  await sleep(6000); shot("05-native-nav");
  await c.eval(`document.getElementById("provider-pill").click()`);
  await sleep(1200); shot("06-model-picker");
  console.log("targets", JSON.stringify((await targets(9333)).map((x) => [x.type, x.url])));
  console.log("LOGS", JSON.stringify(c.logs, null, 1));
} catch (e) { console.log("FAILED", e); try { shot("99-fail"); } catch {} process.exitCode = 1; }
app.kill();
setTimeout(() => process.exit(), 1500);
