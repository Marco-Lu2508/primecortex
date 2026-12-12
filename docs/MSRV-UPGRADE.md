# MSRV-Upgrade: durchgeführt (Rust 1.85 → 1.89)

> **Status: DURCHGEFÜHRT (Stand 2026-12-10, feat/pc5-msrv).** Workspace-MSRV
> ist 1.89; rmcp 3.13, rusqlite 0.41 (bundled SQLite ≥ 3.54), ratatui 0.30,
> crossterm 0.29. Die drei Advisories unten sind behoben — in `deny.toml`
> steht jetzt ein RESOLVED-Vermerk statt des OFFEN-Blocks, ohne zusätzliche
> Ignores. `cargo deny check` ist grün. Die untenstehende Schrittfolge ist
> der nachvollziehbare Vollzugspfad; als Ist-Doku bleibt der Status.
>
> | Advisory | Betrifft | Gefixt in | Benötigt |
> |---|---|---|---|
> | RUSTSEC-2026-0457 | rmcp 2.2.0 | rmcp 3.7.0 | rustc ≥ 1.88 |
> | RUSTSEC-2026-0462 | rmcp 2.2.0 | rmcp 3.9.0 | rustc ≥ 1.88 |
> | RUSTSEC-2026-0459 | libsqlite3-sys via rusqlite 0.32 (< SQLite 3.54.0) | rusqlite 0.41 | rustc ≥ 1.89 |
>
> `cargo deny check` wurde **grün** (MSRV-1.89-Welle, 2026-12-10):
> 0457/0462/0459 sind weg, keine Vuln-Ignores eingetragen. Die zwei
> chrono/unmaintained-Ignores bleiben unverändert, bis der Ersatz landet.

## Durchgeführte API-Anpassungen (rmcp 2.2 → 3.13)

- Serverseitig (`fake_server.rs`): `ServerHandler::call_tool` gibt jetzt
  `CallToolResponse::Complete(CallToolResult)` zurück (statt direkt
  `CallToolResult`); `get_info` liefert `ServerConfig` (Alias von
  `InitializeResult`) statt des deprecated `ServerInfo`. Clientseitig
  bleibt `Peer::call_tool` bei `CallToolResult` — kein Bruch.
- Streamable-HTTP-Test-Fixture (`mcp_bridge/mod.rs`):
  `StreamableHttpServerConfig::with_stateful_mode(false)` → Feld
  `legacy_session_mode = false` via `.with_legacy_session_mode(false)`.
- Zusätzlich 26× `clippy::collapsible_if` (rustc-1.100-Lint, entfällt auf
  älteren Toolchains) auf Let-Chains (`if let … && …`) zusammengefasst —
  verhaltensneutral, MSRV 1.89 trägt Let-Chains.

## Warum 1.89 (nicht 1.88)

- rmcp 3.13.0 (crates.io-Stand, geprüft 2026-12-09) braucht rustc 1.88.
- rusqlite 0.41 braucht rustc **1.89** — das ist der limitierende Crate.
- Zusätzlich angepinnt gegen die alte MSRV:
  - `ratatui = "=0.29.0"` — 0.30.2 braucht rustc 1.88; mit 1.89 darf es auf
    die neueste Linie (prüfen: `cargo update -p ratatui --dry-run`).
  - `crossterm = "=0.28.1"` — folgt der ratatui-Linie; Version mitziehen,
    wenn ratatui sie wechselt.

## Schrittfolge

Alle Schritte in einem eigenen Branch/Worktree, nie direkt auf `main`.
Vor jedem `cargo` mit eigenem Target-Dir ggf. das lokale Build-Environment-Skript sourcen.

### 1. MSRV anheben (Workspace ist die einzige Wahrheit)

Die Crate-Manifeste nutzen ausnahmslos `rust-version.workspace = true`
(alle 10 Crates unter `crates/`). Es gibt **keine** Einzel-Pins zu ändern:

```sh
# Root-Cargo.toml, [workspace.package]:
#   rust-version = "1.85"  ->  rust-version = "1.89"
grep -rn 'rust-version' Cargo.toml crates/*/Cargo.toml   # Kontrolle: nur Workspace-Eintrag + .workspace=true
rustc --version   # muss >= 1.89 sein (Toolchain im Env prüfen); sonst toolchain pinnen/installieren
```

### 2. Crate-Pins im Workspace-Cargo.toml lösen

```toml
# vorher:
# rmcp    = { version = "=2.2.0",  ... }
# rusqlite= { version = "0.32", features = ["bundled"] }
# ratatui = "=0.29.0"
# crossterm = { version = "=0.28.1", features = ["event-stream"] }

# nachher (Versionen gegen crates.io revalidieren, nicht blind kopieren):
rmcp     = { version = "3.13", default-features = false, features = [...] }  # Feature-Liste unten prüfen
rusqlite = { version = "0.41", features = ["bundled"] }   # oder neuer, falls verfügbar
ratatui  = "0.30"                                          # nur wenn MSRV-ok & API passt
crossterm= "0.29"                                          # Linie von ratatui übernehmen
```

### 3. Lockfile erneuern

```sh
cargo update -p rmcp -p rusqlite -p libsqlite3-sys -p ratatui -p crossterm
# oder (wenn Pins gelöst): cargo update
cargo tree -i rmcp -i rusqlite   # genau eine rmcp-/rusqlite-Linie im Graph?
```

### 4. API-Brüche beheben (erwartet, vorab einplanen)

- **rmcp 2.2 → 3.13** ist ein Major-Sprung. Betroffen sind vor allem
  `crates/primecortex-tools/src/mcp/` (stdio-Client: `transport-child-process`,
  `transport-async-rw`, `transport-io`) und der Fake-Server für Tests
  (`src/bin/primecortex-mcp-fake.rs`). Zu erwarten: umbenannte/verschobene
  Traits und Transport-Typen, geänderte Builder-/Service-Signaturen,
  ggf. Feature-Gates. Arbeitsweise: `cargo check -p primecortex-tools`,
  Fehler von außen nach innen abarbeiten, MCP-Integrationstests
  (`cargo test -p primecortex-tools mcp`) als Abnahme.
- **rusqlite 0.32 → 0.41**: über `primecortex-core::session_store` und
  `primecortex-memory` genutzt. Die gängige API (`Connection`, `params!`,
  `query_map`, PRAGMAs) ist stabil; Bundled-SQLite (libsqlite3-sys) wechselt
  seine Version mit — Checkliste: Bundled-Build kompiliert (C-Toolchain),
  Session-Store- und Memory-Tests grün, DB-Dateien aus 0.32 öffnen sich
  unter 0.41 ohne Migration (SQLite-Dateiformat ist stabil).
- **ratatui 0.29 → 0.30**: TUI-Rendering (`crates/primecortex-cli/src/tui/`)
  kann Widget-API-Änderungen sehen. Abnahme: `cargo test -p primecortex-cli tui`.
- **chrono/chrono-tz** (`RUSTSEC-2026-0543/0555`, unmaintained, keine Vuln):
  unabhängig vom MSRV-Upgrade. Ignores in `deny.toml` erst entfernen, wenn
  Ersatz (jiff/time) gelandet ist oder ein Advisory zur Vuln wird.

### 5. Verifikation (alles muss grün sein)

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check        # MUSS grün werden: 0457/0462/0459 sind weg, keine neuen Ignores nötig
```

### 6. `deny.toml` aufräumen

- Den OFFEN-Block (RUSTSEC-2026-0457/0462/0459_Narrativ) entfernen und durch
  einen kurzen „behoben in MSRV-1.89-Welle“-Vermerk ersetzen.
- Die zwei chrono/unmaintained-Ignores bleiben unverändert (Begründung steht
  im File), bis der Ersatz landet.
- Falls `cargo deny check` neue Advisories auf neueren Linien meldet:
  **keine** Ignores hinzufügen, ohne die Vuln zu verstehen — erst fixen,
  dann dokumentieren.

### 7. Commit

- Ein Commit (oder getrennte Commits je Crate-Linie: `deps(rmcp): …`,
  `deps(rusqlite): …`, `chore(msrv): raise workspace MSRV to 1.89`).
  Vor dem Merge: vollständiger Workspace-Test + Deny-Lauf im
  selben Worktree protokollieren.

## Was bricht voraussichtlich (ehrliche Liste)

| Stelle | Risiko | Gegenmittel |
|---|---|---|
| rmcp-Client (tools/mcp) | Mittel–hoch: Major-API-Änderungen | Schrittweise portieren, MCP-Tests als Abnahme |
| MCP-Fake-Binary (Tests) | Mittel: Server-API | Mitportieren, sonst keine lokale MCP-Abdeckung |
| TUI (ratatui 0.30) | Niedrig–mittel: Widget-API | Render-Tests; ggf. ratatui-Pin erst separat heben |
| rusqlite/bundled SQLite | Niedrig: stabile API, C-Build | Store-Tests + Alt-DB-Öffnungstest |
| MSRV 1.89 selbst | Niedrig: 10 Crates erben via Workspace | `grep rust-version` Kontrolle (Schritt 1) |
| CI-Toolchains < 1.89 | Mittel: Jobs mit alter toolchain brechen | CI-`toolchain`-Pin auf ≥1.89 heben (außerhalb dieses Repos prüfen) |

## Nicht tun

- Keine Advisory-Ignores für 0457/0462/0459 in `deny.toml` eintragen, um den
  Deny-Lauf „grün zu machen“ — der rote Lauf ist die ehrliche Anzeige des
  offenen Risikos, bis dieses Upgrade landet.
- rmcp/rusqlite nicht einzeln über die MSRV heben (z. B. `cargo update -p rmcp`
  auf 3.x bei MSRV 1.85) — das Lockfile würde für Maintainer mit 1.85 unbaubar.
- Die `=2.2.0`/`=0.29.0`-Exact-Pins nicht stillschweigend lockern, ohne
  die MSRV-Frage im selben Commit zu beantworten.
