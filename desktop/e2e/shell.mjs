// The shell around the UI: chat windows, zoom and full screen, Appshots
// and the settings behind them (rows D1-D4), used like a person does.
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Cdp, byHand, closeWindow, press, ps, shot, sleep, startTarget, targets, until } from "./lib.mjs";

const assert = (ok, msg) => { if (!ok) throw new Error(msg); };
const ALT_L = 0xa4, ALT_R = 0xa5;

export async function shellChecks(check, ui, port) {
  const key = (key, code, modifiers = 0) => ui.send("Input.dispatchKeyEvent", { type: "rawKeyDown", key, windowsVirtualKeyCode: code, modifiers })
    .then(() => ui.send("Input.dispatchKeyEvent", { type: "keyUp", key, windowsVirtualKeyCode: code, modifiers }));
  const chatWindow = async () => (await targets(port)).find((x) => x.url.includes("popout="));
  const chips = () => ui.eval(`[...document.querySelectorAll("#attach-preview-bar .attach-chip")].map((e) => e.innerText)`);
  await ui.eval(`document.querySelector(".subnav.open .subnav-back")?.click()`);

  await check("a chat opens in its own window (D2)", async () => {
    await ui.eval(`document.getElementById("pc-popout-btn").click()`);
    const t = await until("chat window", chatWindow, 20000);
    const page = await Cdp.connect(t.webSocketDebuggerUrl);
    await until("message box", () => page.eval(`Boolean(document.getElementById("prompt")?.offsetWidth)`));
    await until("no sidebar", () => page.eval(`!document.getElementById("drawer").offsetWidth`));
    const pin = () => page.eval(`document.getElementById("pc-popout-ontop").getAttribute("aria-pressed")`);
    const before = await pin();
    await page.eval(`document.getElementById("pc-popout-ontop").click()`);
    await until("on top switched", async () => (await pin()) !== before);
    await sleep(800);
    shot("20-chat-window");
    assert(closeWindow("PrimeCortex chat"), "window not found");
    await until("closed", async () => !(await chatWindow()));
    assert(await ui.eval(`Boolean(window.__pcBrowserState)`), "the main window closed with it");
  });
  await check("zoom and full screen by keyboard (D4)", async () => {
    const width = () => ui.eval("innerWidth");
    const normal = await width();
    await key("+", 0xbb, 2);
    await until("zoomed in", async () => (await width()) < normal);
    await key("0", 0x30, 2);
    await until("zoom reset", async () => (await width()) === normal);
    await key("F11", 0x7a);
    await until("full screen", () => ui.eval("innerHeight >= screen.height - 1"));
    shot("21-full-screen");
    await key("F11", 0x7a);
    await until("window again", () => ui.eval("innerHeight < screen.height - 1"));
  });
  await check("both Alt keys put the front window into the chat (D1)", async () => {
    const { child } = await startTarget(mkdtempSync(join(tmpdir(), "pc-shot-")));
    await sleep(1200);
    const start = Date.now();
    await byHand(press(ALT_L, ALT_R));
    const files = await until("attachment", async () => { const c = await chips(); return c.length >= 2 && c; }, 20000);
    assert(files.every((f) => f.includes("Control target")), files.join(" | "));
    assert(files.some((f) => f.includes(".jpg")) && files.some((f) => f.includes(".txt")), files.join(" | "));
    await sleep(600);
    shot("22-appshot");
    child.kill();
    return `${Date.now() - start} ms`;
  });
  await check("the Appshot shortcut can be changed", async () => {
    await ui.eval(`document.getElementById("profile-settings-btn").click(); window.openSettingsTab("ui")`);
    await ui.eval(`(() => { const e = document.getElementById("set-appshot-hotkey"); e.value = "off"; e.dispatchEvent(new Event("change", { bubbles: true })); })()`);
    await until("saved", () => ui.eval(`fetch("/api/settings").then((r) => r.json()).then((d) => d.settings.appshot_hotkey === "off")`));
    await sleep(500);
    shot("23-settings");
    const before = (await chips()).length;
    await byHand(press(ALT_L, ALT_R));
    await sleep(2500);
    assert((await chips()).length === before, "taken although it is off");
    // Alt alone opens the menu of a window; the app must not hang in it.
    const wide = await ui.eval("innerWidth");
    await key("+", 0xbb, 2);
    await until("the app still reacts", async () => (await ui.eval("innerWidth")) < wide, 10000);
    await key("0", 0x30, 2);
  });
  await check("the app reacts after both Alt keys in its own window", async () => {
    ps(`(New-Object -ComObject WScript.Shell).AppActivate((Get-Process PrimeCortex | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1).Id)`);
    await sleep(500);
    await byHand(press(ALT_L, ALT_R));
    await sleep(500);
    shot("25-after-alt");
    const wide = await ui.eval("innerWidth");
    await key("+", 0xbb, 2);
    await until("zoom", async () => (await ui.eval("innerWidth")) < wide, 10000);
    await key("0", 0x30, 2);
  });
  await check("one icon beside the clock", async () => {
    const n = ps(`@(Get-Process PrimeCortex -ErrorAction SilentlyContinue | Where-Object { $_.Path -notlike '*sidecar*' }).Count`);
    assert(n === "1", `${n} app processes`);
    shot("24-tray");
  });
}
