// Shared helpers for the Windows desktop end-to-end run: a tiny CDP client
// (Node's built-in WebSocket) plus full-desktop screenshots.
import { execFileSync } from "node:child_process";
import { mkdirSync } from "node:fs";
import { resolve } from "node:path";

export const OUT = resolve(process.env.E2E_OUT || "e2e-out");
mkdirSync(OUT, { recursive: true });

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(label, fn, timeoutMs = 30000, stepMs = 250) {
  const end = Date.now() + timeoutMs;
  let last;
  while (Date.now() < end) {
    try {
      const v = await fn();
      if (v) return v;
      last = v;
    } catch (e) { last = e; }
    await sleep(stepMs);
  }
  throw new Error(`timeout waiting for ${label} (last: ${last?.message || JSON.stringify(last)})`);
}

export class Cdp {
  static async connect(url) {
    const c = new Cdp();
    c.id = 0;
    c.pending = new Map();
    c.logs = [];
    c.ws = new WebSocket(url);
    c.ws.onmessage = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && c.pending.has(m.id)) {
        const { ok, bad } = c.pending.get(m.id);
        c.pending.delete(m.id);
        if (m.error) bad(new Error(JSON.stringify(m.error))); else ok(m.result);
      } else if (m.method === "Runtime.exceptionThrown") {
        c.logs.push("EXC " + (m.params.exceptionDetails?.exception?.description || m.params.exceptionDetails?.text));
      } else if (m.method === "Log.entryAdded") {
        c.logs.push(`${m.params.entry.level} ${m.params.entry.text} ${m.params.entry.url || ""}`);
      }
    };
    await new Promise((ok, bad) => { c.ws.onopen = ok; c.ws.onerror = () => bad(new Error("cdp ws failed")); });
    await c.send("Runtime.enable");
    await c.send("Log.enable");
    return c;
  }
  send(method, params = {}) {
    const id = ++this.id;
    return new Promise((ok, bad) => {
      this.pending.set(id, { ok, bad });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  async eval(expression) {
    const r = await this.send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
    return r.result.value;
  }
}

export async function targets(port) {
  const r = await fetch(`http://127.0.0.1:${port}/json/list`);
  return r.json();
}

/** Screenshot of the real desktop (shows native child windows, unlike CDP). */
export function shot(name) {
  const file = `${OUT}\\${name}.png`;
  const ps = `Add-Type -AssemblyName System.Windows.Forms,System.Drawing;` +
    `$b=[System.Windows.Forms.SystemInformation]::VirtualScreen;` +
    `$i=New-Object System.Drawing.Bitmap($b.Width,$b.Height);` +
    `$g=[System.Drawing.Graphics]::FromImage($i);` +
    `$g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size);$i.Save('${file}')`;
  execFileSync("powershell.exe", ["-NoProfile", "-Command", ps], { stdio: "inherit" });
  console.log(`shot ${name}`);
  return file;
}

/** Colour of one point of the real screen, as [r, g, b]. */
export function pixel(x, y) {
  const ps = `Add-Type -AssemblyName System.Drawing;$i=New-Object System.Drawing.Bitmap(1,1);` +
    `[System.Drawing.Graphics]::FromImage($i).CopyFromScreen(${x},${y},0,0,$i.Size);$c=$i.GetPixel(0,0);"$($c.R) $($c.G) $($c.B)"`;
  return execFileSync("powershell.exe", ["-NoProfile", "-Command", ps], { encoding: "utf8" }).trim().split(" ").map(Number);
}
