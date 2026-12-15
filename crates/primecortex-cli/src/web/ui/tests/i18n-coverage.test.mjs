// F2 coverage test: every data-i18n key in the HTML shell and every
// static t("key") in the JS modules must resolve in en, de and fr
// (es/ja/zh fall back to en), and no German-only literal may remain
// in en-rendered code (HTML fragments and JS outside the catalogs).
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { describe, test } from "node:test";

const UI = new URL("../", import.meta.url).pathname;
const read = (rel) => readFileSync(UI + rel, "utf8");

const catalogFiles = [
  "js/i18n-strings-settings.js",
  "js/i18n-strings-views-a.js",
  "js/i18n-strings-views-b.js",
  "js/i18n-strings-dyn-a.js",
  "js/i18n-strings-dyn-b.js",
];
const merged = { en: {}, de: {}, fr: {} };
for (const rel of catalogFiles) {
  const mod = await import(`../${rel}`);
  const part = Object.values(mod)[0];
  for (const lang of ["en", "de", "fr"]) {
    assert.deepEqual(
      Object.keys(part[lang]).sort(),
      Object.keys(part.en).sort(),
      `${rel}: ${lang} key set differs from en`,
    );
    Object.assign(merged[lang], part[lang]);
  }
}

// Keys from the hand-written I18N table in js/i18n.js (en/de/fr blocks).
const i18nSrc = read("js/i18n.js");
for (const lang of ["en", "de", "fr"]) {
  const m = redbBlock(lang);
  function redbBlock(l) {
    const mm = i18nSrc.match(new RegExp(`\\n  ${l}: \\{([\\s\\S]*?)\\n  \\},`));
    assert.ok(mm, `i18n.js ${l} block found`);
    return mm[1];
  }
  for (const km of m.matchAll(/(\w+):\s*"/g)) merged[lang][km[1]] = true;
}
for (const lang of ["en", "de", "fr"]) {
  for (const key of Object.keys(merged.en)) {
    assert.ok(merged[lang][key] !== undefined, `merged ${lang} missing key ${key}`);
  }
}

const htmlFiles = readdirSync(UI + "html").filter((f) => f.endsWith(".html"));
const jsFiles = readdirSync(UI + "js").filter((f) => f.endsWith(".js"));

describe("data-i18n coverage (HTML shell)", () => {
  test("every data-i18n/-ph/-title/-aria key exists in en/de/fr", () => {
    const missing = [];
    for (const f of htmlFiles) {
      const src = read(`html/${f}`);
      for (const m of src.matchAll(/data-i18n(?:-ph|-title|-aria)?="([a-z0-9_]+)"/g)) {
        for (const lang of ["en", "de", "fr"]) {
          if (!(m[1] in merged[lang])) missing.push(`${f}: ${m[1]} missing in ${lang}`);
        }
      }
    }
    assert.deepEqual(missing, []);
  });
});

describe("t() coverage (dynamic strings)", () => {
  test("every static t() key in JS modules exists in en/de/fr", () => {
    const missing = [];
    for (const f of jsFiles) {
      if (f === "i18n.js" || f.startsWith("i18n-strings")) continue;
      const src = read(`js/${f}`);
      for (const m of src.matchAll(/\bt\("([a-z0-9_]+)"/g)) {
        for (const lang of ["en", "de", "fr"]) {
          if (!(m[1] in merged[lang])) missing.push(`${f}: t("${m[1]}") missing in ${lang}`);
        }
      }
    }
    assert.deepEqual(missing, []);
  });
  test("effort level keys exist for every level", () => {
    for (const lvl of ["off", "none", "on", "minimal", "low", "medium", "high", "xhigh", "max"]) {
      assert.ok(`dyn_effort_${lvl}` in merged.en, `dyn_effort_${lvl}`);
    }
  });
});

const GERMAN_RE = /\b(Speichere|Gespeichert|Fehler|Einstellungen|Oberfläche|Anmelden|Abmelden|Hinweis|Zurücksetzen|Bearbeiten|Schließen|Verbindung|Dateien|Suche|Antworten|automatisch|verbunden|abgebrochen|fehlgeschlagen|eingeben|prüfen|Ausführen|Gelesen|Öffne|Arbeite|Gearbeitet|Kein|Noch|Warte|Freigegeben|Abgelehnt|Bitte|Alle|Neue|Neuer|Löschen|Speichern|Verwalten|Trennen|Beliebt|Kategorie|Anmeldung|Zugangsdaten)\b|[äöüß]/;
describe("no German-only literals outside the catalogs", () => {
  test("HTML fragments and JS modules are clean (en renders no German)", () => {
    const hits = [];
    const files = [
      ...htmlFiles.map((f) => `html/${f}`),
      ...jsFiles.filter((f) => f !== "i18n.js" && !f.startsWith("i18n-strings")).map((f) => `js/${f}`),
    ];
    for (const rel of files) {
      read(rel).split("\n").forEach((line, i) => {
        if (GERMAN_RE.test(line)) hits.push(`${rel}:${i + 1}: ${line.trim().slice(0, 120)}`);
      });
    }
    assert.deepEqual(hits, []);
  });
});
