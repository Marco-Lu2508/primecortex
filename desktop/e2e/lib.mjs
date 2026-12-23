// Shared helpers for the Windows desktop end-to-end run: a tiny CDP client
// (Node's built-in WebSocket) plus full-desktop screenshots.
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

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

/** `promise`, but an error with `what` after `ms`. */
export function limit(promise, ms, what) {
  let timer;
  const late = new Promise((_, bad) => { timer = setTimeout(() => bad(new Error(what)), ms); });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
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
    return limit(new Promise((ok, bad) => {
      this.pending.set(id, { ok, bad });
      this.ws.send(JSON.stringify({ id, method, params }));
    }), 30000, `no answer to ${method} ${String(params.expression || "").slice(0, 120)}`);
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
  execFileSync("powershell.exe", ["-NoProfile", "-Command", ps], { stdio: "inherit", timeout: 60000 });
  console.log(`shot ${name}`);
  return file;
}

/** Colour of one point of the real screen, as [r, g, b]. */
export function pixel(x, y) {
  const ps = `Add-Type -AssemblyName System.Drawing;$i=New-Object System.Drawing.Bitmap(1,1);` +
    `[System.Drawing.Graphics]::FromImage($i).CopyFromScreen(${x},${y},0,0,$i.Size);$c=$i.GetPixel(0,0);"$($c.R) $($c.G) $($c.B)"`;
  return execFileSync("powershell.exe", ["-NoProfile", "-Command", ps], { encoding: "utf8", timeout: 60000 }).trim().split(" ").map(Number);
}

/** Run a script in Windows PowerShell and return what it prints. */
export function ps(script) {
  return execFileSync("powershell.exe", ["-NoProfile", "-Command", script], { encoding: "utf8", timeout: 60000 }).trim();
}

const USER32 = `Add-Type -Namespace Pc -Name U -MemberDefinition '
[DllImport("user32.dll")] public static extern void keybd_event(byte k, byte s, uint f, System.UIntPtr e);
[DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, System.UIntPtr e);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern System.IntPtr FindWindow(string c, string t);
[DllImport("user32.dll")] public static extern bool SetWindowPos(System.IntPtr h, System.IntPtr a, int x, int y, int w, int hh, uint f);
[DllImport("user32.dll")] public static extern bool PostMessage(System.IntPtr h, uint m, System.IntPtr w, System.IntPtr l);
';[void][Pc.U]::SetProcessDPIAware();`;

/** Input without the app's marker, so it counts as the user's own.
 * Loading takes seconds: await `ready`, then `fire()` at the moment. */
export function userInput(script) {
  const p = spawn("powershell.exe", ["-NoProfile", "-Command", `${USER32} 'ready'; [Console]::Out.Flush(); [void][Console]::In.ReadLine(); ${script}`]);
  const ready = new Promise((ok) => p.stdout.once("data", ok));
  return { ready, fire: () => new Promise((ok) => { p.on("exit", ok); p.stdin.write("\n"); }) };
}

/** PowerShell lines that press `codes` together, like a hand would. */
export const press = (...codes) => [
  ...codes.map((c) => `[Pc.U]::keybd_event(${c}, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 40`),
  ...codes.toReversed().map((c) => `[Pc.U]::keybd_event(${c}, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 20`),
].join("; ");
export const clickAt = (x, y) =>
  `[void][Pc.U]::SetCursorPos(${Math.round(x)}, ${Math.round(y)}); Start-Sleep -Milliseconds 120; [Pc.U]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 40; [Pc.U]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 200`;

export async function byHand(script) {
  const user = userInput(script);
  await limit(user.ready, 30000, "PowerShell did not start");
  await limit(user.fire(), 30000, "the key presses did not end");
}

/** Ask a window by title to close, as its X does; false without one. */
export const closeWindow = (title) =>
  ps(`${USER32} $h = [Pc.U]::FindWindow([NullString]::Value, '${title}'); if ($h -eq 0) { 'none' } else { [Pc.U]::PostMessage($h, 16, 0, 0) }`) === "True";

/** Start the foreign program; resolves with the points of its controls. */
export async function startTarget(dir) {
  const exe = join(import.meta.dirname, "target.exe");
  const child = spawn(exe, [dir], { stdio: "inherit" });
  const file = join(dir, "points.json");
  const at = await until("target window", () => existsSync(file) && JSON.parse(readFileSync(file, "utf8")));
  return { child, at };
}

const POINTER = `Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition '
using System; using System.Drawing; using System.Runtime.InteropServices;
public static class PcPointer {
  [DllImport("user32.dll")] static extern IntPtr LoadCursor(IntPtr h, IntPtr id);
  [DllImport("user32.dll")] static extern bool DrawIconEx(IntPtr dc, int x, int y, IntPtr icon, int w, int h, uint step, IntPtr brush, uint flags);
  [DllImport("user32.dll")] static extern IntPtr CreateCursor(IntPtr m, int x, int y, int w, int h, byte[] and, byte[] xor);
  [DllImport("user32.dll")] static extern bool SetSystemCursor(IntPtr c, uint id);
  public static bool Visible() {
    using (var b = new Bitmap(64, 64)) {
      using (var g = Graphics.FromImage(b)) {
        g.Clear(Color.Magenta);
        var dc = g.GetHdc();
        DrawIconEx(dc, 0, 0, LoadCursor(IntPtr.Zero, (IntPtr)32512), 0, 0, 0, IntPtr.Zero, 3);
        g.ReleaseHdc(dc);
      }
      for (var x = 0; x < 64; x++) for (var y = 0; y < 64; y++) if (b.GetPixel(x, y).ToArgb() != Color.Magenta.ToArgb()) return true;
      return false;
    }
  }
  public static void Blank() {
    var keep = new byte[128]; for (var i = 0; i < 128; i++) keep[i] = 255;
    SetSystemCursor(CreateCursor(IntPtr.Zero, 0, 0, 32, 32, keep, new byte[128]), 32512);
  }
}';`;

/** Whether the arrow of the system still has a picture. */
export const pointerVisible = () => ps(`${POINTER} [PcPointer]::Visible()`) === "True";
/** Replace the arrow by nothing, as a crashed program would leave it. */
export const blankPointer = () => ps(`${POINTER} [PcPointer]::Blank()`);
/** Move the mouse and turn its wheel by hand. */
export const wheelAt = (x, y, notches) =>
  `[void][Pc.U]::SetCursorPos(${Math.round(x)}, ${Math.round(y)}); Start-Sleep -Milliseconds 100; 1..${Math.abs(notches)} | ForEach-Object { [Pc.U]::mouse_event(0x800, 0, 0, ${notches < 0 ? "[uint32]4294967176" : 120}, [UIntPtr]::Zero); Start-Sleep -Milliseconds 30 }`;
/** Put the app above every other window, or back among them. */
export const raiseApp = (on) =>
  `$h = [Pc.U]::FindWindow([NullString]::Value, 'PrimeCortex'); if ($h -eq 0) { throw 'no window' }; [void][Pc.U]::SetWindowPos($h, [IntPtr](${on ? -1 : -2}), 0, 0, 0, 0, 0x13); Start-Sleep -Milliseconds 300`;
export const moveMouse = (dx, dy) => `[Pc.U]::mouse_event(1, ${dx}, ${dy}, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [Pc.U]::mouse_event(1, ${dx}, ${dy}, 0, [UIntPtr]::Zero)`;
