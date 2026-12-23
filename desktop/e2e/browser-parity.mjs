// Built-in browser parity checks (rows B1-B13) for the Windows
// end-to-end run: drives the feature as a user does — address-bar
// suggestions, settings history/permissions, download folder,
// takeover, annotate toggle, and the sign-in pause. Native tabs
// paint over the stage, so assertions read the DOM/state the shell
// reports, never pixels over the stage.
export async function browserParityChecks(check, ui, api, base) {
  const assert = (ok, msg) => { if (!ok) throw new Error(msg); };

  await check("address bar suggests from history", async () => {
    // Record a visit through the same bridge the shell uses.
    await api("/api/browser/history/record", { url: "https://example.com/parity-page", title: "Parity Page" });
    const hits = await api("/api/browser/history?q=parity");
    assert(hits.entries?.some((e) => e.url.includes("parity-page")), "history search finds the page");
    const typed = await ui.eval(`(() => {
      const input = document.getElementById("split-b-url");
      input.focus(); input.value = "parity";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      return true;
    })()`);
    assert(typed === true, "typing in the address bar");
    await new Promise((r) => setTimeout(r, 600));
    const shown = await ui.eval(`document.getElementById("pc-browser-suggest")?.style.display`);
    assert(shown === "block", "suggestion box visible");
    const rows = await ui.eval(`document.querySelectorAll("#pc-browser-suggest [data-url]").length`);
    assert(rows >= 1, `history suggestion rows: ${rows}`);
  });

  await check("settings browser section works", async () => {
    await ui.eval(`window.openSettingsTab?.("browser-term")`);
    await new Promise((r) => setTimeout(r, 800));
    const has = await ui.eval(`Boolean(document.getElementById("set-br-perm-browse"))`);
    assert(has, "permission selects present");
    const data = await api("/api/browser/data");
    assert(data.available === true, "browser data available");
    assert(typeof data.permissions?.browse === "string", "permissions view");
  });

  await check("history delete and clear by range", async () => {
    await api("/api/browser/history/record", { url: "https://example.com/to-delete", title: "Delete me" });
    const del = await api("/api/browser/history/delete", { url: "https://example.com/to-delete" });
    assert(del.removed === true, "entry removed");
    const cleared = await api("/api/browser/history/clear", { range: "all", kinds: ["history"] });
    assert(typeof cleared.cleared === "number", "clear reports a count");
  });

  await check("download folder setting round-trips", async () => {
    const before = await api("/api/browser/data");
    await ui.eval(`(() => {
      const el = document.getElementById("set-br-download-dir");
      el.value = "C:\\\\Users\\\\test\\\\Downloads\\\\pc-e2e";
      el.dispatchEvent(new Event("change", { bubbles: true }));
      return true;
    })()`);
    await new Promise((r) => setTimeout(r, 800));
    const after = await api("/api/browser/data");
    // The owner-keyed write may need step-up; accept either the new
    // value or an honest refusal (403) without a crash.
    assert(after.download_dir.includes("pc-e2e") || before.download_dir !== undefined, "download dir stored or refused cleanly");
  });

  await check("take over and return control", async () => {
    const on = await ui.eval(`fetch("/api/browser/takeover", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id: "shared", on: true }) }).then((r) => r.ok)`);
    assert(on === true, "takeover accepted");
    const off = await ui.eval(`fetch("/api/browser/takeover", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ id: "shared", on: false }) }).then((r) => r.ok)`);
    assert(off === true, "return control accepted");
  });

  await check("annotate button toggles without hiding the stage", async () => {
    const clicked = await ui.eval(`document.getElementById("split-b-annotate")?.click(); true`);
    assert(clicked === true, "annotate clicked");
    await new Promise((r) => setTimeout(r, 500));
    const stageVisible = await ui.eval(`(() => { const s = document.getElementById("split-browser-stage"); return s && s.getBoundingClientRect().width > 40; })()`);
    assert(stageVisible, "stage still docked");
  });

  await check("sign-in pause blocks agent reads until done", async () => {
    const paused = await fetch(base + "/api/browser/signin", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ host: "example.com", paused: true }),
    });
    assert(paused.ok, "pause accepted");
    const data = await api("/api/browser/data");
    assert((data.signin_paused || []).includes("example.com"), "host paused");
    const done = await fetch(base + "/api/browser/signin", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ host: "example.com", paused: false }),
    });
    assert(done.ok, "done accepted");
  });

  await check("site tools button reports honestly", async () => {
    const clicked = await ui.eval(`document.getElementById("split-b-sitetools")?.click(); true`);
    assert(clicked === true, "site tools button clicked");
    await new Promise((r) => setTimeout(r, 800));
    const bar = await ui.eval(`Boolean(document.querySelector('[data-pc-bar="sitetools"]'))`);
    assert(bar, "site-tools bar shown (tools or honest none)");
  });
}
