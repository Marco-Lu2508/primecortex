# Design System: PrimeCortex

## Bewusste Abweichung von der Basis-Datenbank (Pass 2, `frontend-design` / `design-system-rollout`)

Die Rohsuche aus `ui-ux-pro-max` lieferte `#020617` + `#22C55E` (Acid-Grün) + Google-Fonts-CDN-Import.
Beides wurde im zweiten Durchgang bewusst verworfen:

1. **Offline-System-Fonts statt Google Fonts:** PrimeCortex läuft lokal und in isolierten Docker-Umgebungen ohne garantierten Internetzugang. Verwendet wird der System-Stack (`-apple-system, BlinkMacSystemFont, "IBM Plex Sans", "Inter", system-ui, sans-serif` sowie `"JetBrains Mono", "Cascadia Mono", "SF Mono", ui-monospace, monospace`).
2. **Material-Akzent Kupfer statt Acid-Grün / generischem Tailwind-Amber:** PrimeCortex ist eine 100%-Rust-Engine. Der primäre Akzent ist Oxid-Kupfer (`#a94f28` für WCAG-AA-Weißkontrast auf Buttons, Hover `#bd5b30`, aktiver Rail-Text `#e28d66`), Signalfarben (`#3fb950` Erfolg, `#e5534b` Fehler) bleiben ausschließlich Zuständen vorbehalten.
3. **Neutrale Graphit-Flächen statt Blau-Tint-Schwarz:** Vier fein abgestufte neutrale Stufen (`#0d0f12` Rail, `#12151a` Drawer/Topbar, `#161a20` Canvas, `#1c2129` erhöhte Flächen) ersetzen `#020617`/`#0f172a`.
4. **Satzschreibung ohne Eyebrow-Caps und ohne `·`-Ketten:** Labels nutzen normale Satzschreibung (`Sessions`, `Teams`) ohne `text-transform: uppercase`, Listen/Hints nutzen Kommas oder separate Controls statt `A · B · C`.
5. **Keine Emojis im UI:** Alle Icons sind inline 1.75px-Stroke-SVGs (Web-GUI) bzw. schlichte ASCII/Box-Zeichen (Terminal-TUI).

## Tokens

| Rolle | Wert | CSS-Variable |
|---|---|---|
| Rail-Grund | `#0d0f12` | `--bg-rail` |
| Drawer / Leiste | `#12151a` | `--bg-drawer` |
| Hauptfläche | `#161a20` | `--bg` |
| Erhöhte Fläche | `#1c2129` | `--bg-elev` |
| Hover-Fläche | `#232933` | `--bg-hover` |
| Text primär | `#e8eaed` | `--text` |
| Text sekundär | `#bcc4d0` | `--text-dim` |
| Text gedämpft | `#a0a8b7` | `--muted` |
| Haarlinie | `rgba(255, 255, 255, 0.08)` | `--border` |
| Akzent (Kupfer) | `#a94f28` | `--accent` |
| Akzent-Text | `#ffffff` | `--on-accent` |
| Erfolg | `#3fb950` | `--green` |
| Fehler | `#e5534b` | `--red` |
| Fokusring | `rgba(232, 234, 237, 0.45)` | `--focus` |
