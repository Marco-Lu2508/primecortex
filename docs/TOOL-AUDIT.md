# Tool- und Prompt-Audit (Opus-Masterplan 1.7)

Stand: Branch `feat/pc14-audit`, Basis `0f8c635`; Gesamtzählung und Summen
nachgeführt 2026-12-15 (W3 T15, Basis `d0491b1`, AUDIT-Snapshot unten).
Datenbasierter Audit:
keine Streichung ohne Messung. **In diesem Vorgang wurde nichts
gestrichen** (Begründung unten, STOP-Regel 1: keine Änderung ohne
Eval-Δ). Entfernen eines Tools oder Prompt-Abschnitts ist ein eigener
Vorgang mit Eval-Beleg.

## 1. Methode (reproduzierbar)

- **Tool-Liste:** die 51 in `builtin_registry()`
  (`crates/primecortex-tools/src/lib.rs`) registrierten Namen;
  `mutates` / `requires_approval` / Definition-Größe kommen aus einem
  Runtime-Snapshot der `ToolDefinition`s (Test
  `builtin_registry_names_are_unique`, Lauf mit `--nocapture` druckt
  je Tool `AUDIT <name> mutates=… requires_approval=… desc_chars=…
  params_chars=…`). Druckgrößen unten sind `desc_chars+params_chars`,
  Token-Schätzung = Zeichen/4 (Heuristik, kein Tokenizer).
- **Test-Aufrufe (grep-basiert):** gezählt werden String-Literal-
  Vorkommen `"<tool>"` in `crates/**/*.rs`, getrennt in
  Test-Code (`*_tests.rs`, `*/tests/*` sowie der Teil ab dem ersten
  `#[cfg(test)]` einer Datei) und Nicht-Test-Code. Reproduzierbar mit:

  ```python
  import pathlib
  root = pathlib.Path(".")  # Worktree-Root
  def test_hits(tool):
      lit, hits = f'"{tool}"', 0
      for p in root.glob("crates/**/*.rs"):
          rel = str(p.relative_to(root))
          txt = p.read_text(errors="ignore")
          if "_tests.rs" in rel or "/tests/" in rel:
              hits += txt.count(lit)
          else:
              idx = txt.find("#[cfg(test)]")
              if idx != -1:
                  hits += txt[idx:].count(lit)
      return hits
  ```

- **Produktionspfad:** ein Tool hat einen Produktionspfad, wenn es in
  `builtin_registry()` registriert ist — das Default-Profil `Rich`
  bietet alle 51 bei jedem Modellaufruf an
  (`tools.definitions()`, `agent.rs` Request-Bau; Registry-Verdrahtung
  u. a. CLI-`main`, Orchestrate-Delegation). `Minimal` bietet nur die
  10 Coding-Core-Builtins an (siehe †), `BashOnly` nur `shell.run`.

### Ampel-Regel (Heuristik — explizite Grenze)

- 🔴 **kandidat-streichen**: 0 Test-Aufrufe **und** kein Produktionspfad.
- 🟢 **keep**: sonst.

Grenzen dieser Heuristik, ehrlich benannt:

1. **Es gibt keine echte Nutzungs-Telemetrie.** Ob ein Modell ein Tool
   im Einsatz je aufruft (Opus-Kriterium „<1 % Share"), ist aus dem
   Repo nicht messbar. Die Ampel misst nur Test-Abdeckung im Code —
   ein Tool mit 0 Test-Treffern könnte produktiv genutzt sein und
   umgekehrt.
2. Die grep-Zählung zählt Literale (auch Definitions-Assertions),
   nicht Dispatches. Umgekehrt zählen direkte Struct-Aufrufe
   (`ShellOpenTool.run(…)` in `*_tests.rs`) nicht mit, weil dort kein
   Tool-Name-Literal steht. Die 1-Treffer-Tools unten sind tatsächlich
   per Struct direkt getestet (`pty_shell_tests.rs`: 19 `.run(`-Stellen,
   `computer_tests.rs`: 9, `media_tests.rs`: 4).
3. „kein Produktionspfad" ist hier als „nicht in `builtin_registry`"
   operationalisiert. Ein registriertes, aber nie vom Modell
   gewähltes Tool fällt nicht durch diese Regel.

## 2. Tool-Tabelle (57 Builtins; 36 Zeilen pc14-Snapshot + T12-Browser-Zeilen + parity additions)

Definition = `ToolDefinition`-Literale in der genannten Datei.
Test-Treffer = Methode oben (Stand dieser Revision; der Audit-Test
pinnt Anzahl 57 und Eindeutigkeit). 13 seither registrierte Builtins
haben keine eigene Tabellenzeile (`repo.map`, `shell.list`, `shell.wait`,
`todo.list`, `lsp.diagnostics`, `codemode.search`, `codemode.execute`,
`image.edit`, `music.generate`, `video.generate`, `video.edit`,
`video.extend`, `video.upscale`) — ihre Definitionen stecken in den
Summen unten (AUDIT-Snapshot 2026-12-15).

| Tool | Definition | mutates | requires_approval | Test-Treffer | Prod.-Pfad | Def.-Zeichen (≈Tok.) | Ampel |
|---|---|---:|---:|---:|---|---:|---|
| browser.close | browser_session.rs:2382 | nein | nein | 1 | ja (Rich) | 158 (≈40) | 🟢 keep |
| browser.cua | browser_cua.rs:1119 | ja | ja | 6 | ja (Rich) | 6895 (≈1724) | 🟢 keep |
| browser.eval | browser_session.rs:2261 | ja | ja | 2 | ja (Rich) | 423 (≈106) | 🟢 keep |
| browser.fetch | browser_cdp.rs:122 | nein | nein | 13 | ja (Rich) | 1201 (≈300) | 🟢 keep |
| browser.find | browser_session/find.rs | nein | nein | 5 | ja (Rich+Smart-Prefetch) | 1683 (≈420) | 🟢 keep |
| browser.history_search | browser_session/site_tools.rs | ja | nein | 1 | ja (Rich) | ~450 (≈115) | 🟢 keep |
| browser.site_tools | browser_session/site_tools.rs | ja | ja | 2 | ja (Rich) | ~700 (≈175) | 🟢 keep |
| browser.open | browser_session.rs:2004 | ja | nein | 5 | ja (Rich) | 1312 (≈328) | 🟢 keep |
| browser.open_profile | browser_session.rs:2095 | ja | ja | 4 | ja (Rich) | 812 (≈203) | 🟢 keep |
| browser.run | browser_session/run.rs | ja | ja | 30 | ja (Rich+Smart-Prefetch) | 2069 (≈517) | 🟢 keep |
| browser.screenshot | browser_session.rs:2315 | nein | nein | 3 | ja (Rich) | 474 (≈119) | 🟢 keep |
| browser.snapshot | browser_session.rs:2148 | nein | nein | 1 | ja (Rich) | 1171 (≈293) | 🟢 keep |
| browser.wait | browser_session/wait.rs | nein | nein | 15 | ja (Rich+Smart-Prefetch) | 1226 (≈307) | 🟢 keep |
| code.exec | code_exec.rs:344 | nein | ja | 13 | ja (Rich) | 1217 (≈305) | 🟢 keep |
| computer.click | computer.rs:652 | ja | ja | 2 | ja (Rich) | 752 (≈188) | 🟢 keep |
| computer.screenshot | computer.rs:478 | ja | ja | 1 | ja (Rich) | 852 (≈213) | 🟢 keep |
| computer.type | computer.rs:784 | ja | ja | 1 | ja (Rich) | 616 (≈154) | 🟢 keep |
| diff.view | diff_view.rs:26 | nein | nein | 4 | ja (Rich) | 539 (≈135) | 🟢 keep |
| fs.delete | fs_manage.rs:78 | ja | nein | 11 | ja (Rich+Smart) | 417 (≈104) | 🟢 keep |
| fs.edit † | edit.rs:20 | ja | nein | 8 | ja (Rich+Minimal) | 487 (≈122) | 🟢 keep |
| fs.grep | fs.rs:182 | nein | nein | 3 | ja (Rich) | 839 (≈210) | 🟢 keep |
| fs.ls † | fs.rs:73 | nein | nein | 5 | ja (Rich+Minimal) | 442 (≈111) | 🟢 keep |
| fs.move | fs_manage.rs:126 | ja | nein | 11 | ja (Rich+Smart) | 537 (≈134) | 🟢 keep |
| fs.read † | fs.rs:41 | nein | nein | 118 | ja (Rich+Minimal) | 150 (≈38) | 🟢 keep |
| fs.write † | write.rs:21 | ja | nein | 53 | ja (Rich+Minimal) | 364 (≈91) | 🟢 keep |
| git.commit † | git.rs:450 | ja | ja | 9 | ja (Rich+Minimal) | 836 (≈209) | 🟢 keep |
| git.diff † | git.rs:271 | nein | nein | 4 | ja (Rich+Minimal) | 458 (≈115) | 🟢 keep |
| git.log | git.rs:366 | nein | nein | 2 | ja (Rich) | 353 (≈89) | 🟢 keep |
| git.status † | git.rs:219 | nein | nein | 5 | ja (Rich+Minimal) | 135 (≈34) | 🟢 keep |
| image.generate | media.rs:121 | ja | ja | 1 | ja (Rich) | 782 (≈196) | 🟢 keep |
| image.read | image.rs:217 | nein | nein | 7 | ja (Rich) | 564 (≈141) | 🟢 keep |
| programmatic | programmatic.rs:290 | ja | ja | 2 | ja (Rich) | 1101 (≈276) | 🟢 keep |
| shell.kill | pty_shell.rs:522 | nein | nein | 1 | ja (Rich) | 312 (≈78) | 🟢 keep |
| shell.open | pty_shell.rs:310 | ja | ja | 1 | ja (Rich) | 461 (≈116) | 🟢 keep |
| shell.read | pty_shell.rs:430 | nein | nein | 1 | ja (Rich) | 539 (≈135) | 🟢 keep |
| shell.run † | shell.rs:42 | ja | ja | 56 | ja (Rich+Minimal+BashOnly) | 512 (≈128) | 🟢 keep |
| shell.write | pty_shell.rs:378 | ja | ja | 1 | ja (Rich) | 388 (≈97) | 🟢 keep |
| tool_search | mcp_bridge/deferred.rs:199 | nein | nein | 6 | ja (Rich) | 609 (≈153) | 🟢 keep |
| vision.analyze | media.rs:372 | nein | nein | 1 | ja (Rich) | 687 (≈172) | 🟢 keep |
| voice.speak | voice.rs:612 | ja | nein | 2 | ja (Rich) | 926 (≈232) | 🟢 keep |
| voice.transcribe | voice.rs:383 | nein | nein | 2 | ja (Rich) | 613 (≈154) | 🟢 keep |
| web.fetch † | web.rs:81 | nein | nein | 17 | ja (Rich+Minimal) | 801 (≈201) | 🟢 keep |
| web.search | web.rs:198 | nein | nein | 8 | ja (Rich) | 650 (≈163) | 🟢 keep |

† = im `Minimal`-Profil enthalten (10 Builtins; `memory.recall` steht
zusätzlich in `MINIMAL_PROFILE_TOOLS`, ist aber kein Builtin und wird
aus der Builtin-Registry herausgefiltert).

Summen (AUDIT-Snapshot 2026-12-15, alle 51 Builtins): 51 Tools,
Definitionen zusammen 39.865 Zeichen
(Beschreibungen 16.601 + Parameter 23.264) ≈ 9.966 Tokens (Zeichen/4,
ohne Namen/Flags-Overhead) im stabilen Tool-Prefix des `Rich`-Profils;
das `Minimal`-10er-Subset kostet 6.653 Zeichen ≈ 1.663 Tokens. (Die
pc14-Summen 18.010 / 4.185 Zeichen oben im Snapshot-Text sind durch
diese Nachzählung ersetzt.)

### Befund

- **Kandidaten nach der Regel: keine.** Jedes Tool hat ≥1
  Test-Treffer *und* einen Produktionspfad (`builtin_registry`).
  Die acht 1-Treffer-Tools (`computer.screenshot`, `computer.type`,
  `image.generate`, `vision.analyze`, `shell.kill`, `shell.open`,
  `shell.read`, `shell.write`) sind darüber hinaus per Struct direkt
  in ihren `*_tests.rs` ausgeführt (siehe Grenze 2) — auch unter der
  weiteren Lesart „Aufrufe" kein Kandidat.
- **Keine Duplikat-Registrierung:** 51 `registry.register(…)`-Aufrufe
  in `builtin_registry()`, 51 eindeutige Namen (runtime-gepinnt durch
  `builtin_registry_names_are_unique`; die Registry ist eine
  `HashMap<Name, Tool>`, ein Duplikat würde still überschreiben statt
  zu fehlschlagen). Die zwei weiteren `ToolDefinition`-Literale mit
  Namen `web.fetch`/`web.search` in `agent.rs` sind `#[cfg(test)]`-Fakes
  (`FakeUntrustedTool`/`FakeEgressTool` für die Lethal-Trifecta-Tests)
  — keine Produktions-Duplikate, daher **kein Dedup** (Entfernen würde
  diese Tests brechen). (Zählung pc14: 29 — durch die Nachzählung
  2026-12-15 ersetzt; der Kandidaten-Befund oben bleibt Snapshot-Aussage.)
- Beobachtungen ohne Streichvorschlag (Definitionen außerhalb der in
  diesem Vorgang erlaubten Dateien): `code.exec` ist
  `mutates=false` trotz `approval=true`; `voice.speak` ist
  `mutates=true` ohne Approval; `fs.write`/`fs.edit` mutieren ohne
  Approval (Checkpoints sind default an). Ob diese Flags stimmen,
  ist eine Semantik-Frage für einen eigenen, getesteten Vorgang —
  hier nur protokolliert.
- Nachtrag (W5 T38, außerhalb des obigen Snapshots; die
  Zeichen-Zahlen sind Snapshot-Stand): `fs.write`/`fs.edit` tragen
  im Ergebnis `content_preview` (erste ≤240 Zeichen des realen
  Dateiinhalts nach dem Schreiben, bei Binärinhalt `null` mit
  `binary: true`), `lines` und bei `fs.edit` das `edited_region`
  (ersetzte Spanne ±1 Zeile) — die Verifikation eines Writes
  braucht keinen Folge-`fs.read` mehr. Die Tool-Beschreibungen
  sagen das ausdrücklich.

## 3. Prompt-Audit

### Default-Systemprompt (Universal-rho0, pc11)

`AgentConfig::default().system` in `crates/primecortex-core/src/agent.rs`,
1.320 Zeichen ≈ 330 Tokens (Zeichen/4), byte-stabil
(`profile.rs`-Test `default_system_prompt_is_universal_rho0_and_turn_stable`:
kein `{`-Platzhalter, definierte Opening-Zeile). Vier Abschnitte:

| Abschnitt | Zeichen | Art | Hot-Path | Urteil |
|---|---:|---|---|---|
| Opening („You are PrimeCortex, an autonomous, tool-using assistant.") | 57 | statisch, unbedingt | jeder Turn | 🟢 keep — Identitätsanker, Test-gepinnt |
| Language & style (3 Bullets) | 322 | statisch, unbedingt | jeder Turn | 🟢 keep — Sprachregel + „never invent" per Test assertiert |
| Execution & verification (5 Bullets) | 576 | statisch, unbedingt | jeder Turn | 🟢 keep — größter Abschnitt (44 %), aber Kern-Verhaltensregeln (read-before-edit, parallel reads, verify-not-plan); Streichung braucht Eval-Δ |
| Trust boundaries & memory (3 Bullets) | 359 | statisch, unbedingt | jeder Turn | 🟢 keep — Secrets-/Injection-Regeln; „Never expose or log secrets" per Test assertiert |

### Assembly-Pfade (statisch vs. dynamisch)

- **Stabiler System-Prefix** (`effective_system_prompt`,
  `context.rs`): Personality-Präfix — `default`: der obige
  Default-Prompt unverändert; benanntes Preset: Datei
  (`PRIMECORTEX_PERSONALITY_FILE` bzw. XDG/`~/.config/primecortex/personality.md`),
  auf 8 KiB gekappt, bei Fehler Fallback auf Default — plus
  `SessionContext.prompt_section()`: `SOUL.md`, `AGENTS.md`,
  `CLAUDE.md`, `.hermes.md` (nächster Treffer aufwärts, je ≤8 KiB,
  gesamt ≤24 KiB). Wird je Turn frisch aus dem cwd gesammelt,
  ist also pro cwd stabil, nicht absolut eingefroren.
- **Tool-Definitionen:** `definitions()` sortiert je Modellaufruf;
  `memory.page_in`-Definitionen nur bei gesetztem `paging_budget`
  (bedingter, erreichbarer Pfad in `agent.rs`).
- **Dynamischer Block (nie im System-Prompt):** Profile-Präferenzen >
  Skills > Recall (Memory + „Prior episodes in a similar state") >
  Harness-Notes/Playbook > Reflections, per `assemble_dynamic_context`
  auf 6.000 Zeichen hart gedeckelt (≈1.500 Tokens), budget-geplant
  und per `inject_dynamic_context` als Suffix der User-Message des
  Request-Klons injiziert — die persistierte History und der
  System-Prefix bleiben sauber (Test
  `dynamic_skill_context_keeps_system_prefix_identical_across_turns`).
  Alle vier Renderer geben bei leerer Eingabe `""` zurück, leere
  Blöcke überspringt `assemble_dynamic_context` — kein toter Block.

### Hot-Path-Check

Kein toter oder unerreichbarer Abschnitt gefunden: Der gesamte
Default-Prompt wird im Default-Preset unbedingt bei jedem
Provider-Call gesendet; jede Assembly-Bedingung (Personalität,
Kontextdateien, Paging, Budget-Plan, leere Renderer) ist über Tests
oder Konfiguration erreichbar. Daher **kein Abschnitt gestrichen und
`agent.rs` unverändert** — Streichen nur mit Beleg wäre hier
Meinung ohne Messung (die Eval-Ablation dazu ist Phase 3.5).

## 4. Was NICHT gestrichen wurde — und warum

- **Kein Tool entfernt:** nach der dokumentierten Regel gibt es
  0 Kandidaten; jede Entfernung wäre eine Änderung ohne Eval-Δ
  (STOP-Regel 1) und würde Registry-/Profil-Tests brechen.
- **Keine Prompt-Sektion entfernt:** kein toter Abschnitt
  nachweisbar; Universal-rho0 ist per Test byte-gepinnt.
- **Kein Dedup:** keine doppelt registrierte Definition in
  `builtin_registry()`; die `web.fetch`/`web.search`-Fakes in
  `agent.rs` sind beabsichtigte Test-Doubles. Neu ist nur der
  Eindeutigkeits-/Zähl-Test in `primecortex-tools`.

## 5. Verifikation

- `cargo test -p primecortex-tools --lib builtin_registry_names_are_unique -- --nocapture`
  (51 eindeutige Namen; `AUDIT`-Snapshot oben — pc14 pinnt 29).
- `cargo test -p primecortex-tools`, `cargo clippy -p primecortex-tools -p primecortex-core`,
  `cargo fmt --check` (Ergebnisse im Commit-Bericht).

> Sync note (pc16): `repo.map` was added after this audit (30 builtins). The table below is the pc14 snapshot; re-audit required before any removal decision.
> Sync note (W3 T12+G1): the browser surface is consolidated to the 8 rows above
> (`browser.open/open_profile/snapshot/cua/screenshot/eval/close/fetch`); `browser.click`,
> `browser.type`, `browser.goto`, `browser.act`, `browser.tabs`, `browser.new_tab`,
> `browser.switch_tab` and `browser.close_tab` were removed (folded into
> `browser.cua` / internal `web_browser_*`). Row values measured with this doc's
> method (AUDIT snapshot + literal count) at T12; the total recount is T15's.
> Sync note (T25, 2026-12-15): `fs.delete`/`fs.move` added (51 builtins);
> sums above updated (desc 16.601 + params 23.264 = 39.865 chars ≈ 9.966
> tokens). The W3 T15 note below is the previous recount.
> Sync note (W5 T31, 2026-12-16): `browser.run` (mutates, approval-gated
> like `browser.cua`) and `browser.wait` (read-only bounded poll) added —
> 53 builtins, pinned by `builtin_registry_names_are_unique` (54 since T34) and
> `browser_surface_is_the_consolidated_eleven`. AUDIT recount: 45.235 chars
> total (desc+params). Guards are shared with the single tools (navigation
> allowlist, consent policy, irreversible-label gate, redaction); see
> `docs/BROWSER.md` for the digest budgets and the Smart URL-turn prefetch
> (W5 T34 sync: `browser.find` added — read-only GET-only same-origin
> search, `mutates: false`, no approval, Smart-prefetch; serialized
> schema 1 683 chars ≈ 420 tokens. `browser.wait` gained `change` +
> honest event-based `network_idle` flags)
> (8 browser tools, 14.599 chars, still ≈30.636 chars deferred vs Rich).
> Sync note (W3 T15, 2026-12-15): total recount done — 49 builtins, sums above
> (desc 16.241 + params 22.670 = 38.911 chars ≈ 9.728 tokens; Minimal-10 subset
> 6.653 chars), AUDIT snapshot at `d0491b1`. The pc16 30-count note above is
> superseded by this recount.
> Browser security residuals (W3 T12, verified 2026-12-15): the CDP Fetch
> interception (`browser_guard::fetch_verdict`, enabled on every tab after
> `Network.enable`) re-decides every HTTP(S) request inside Chromium —
> including redirects and subresources — and blocks non-http(s) requests.
> Not covered: WebSocket connections opened by page JavaScript, and DNS
> rebinding (a public name resolving to a private IP is not pinned; Chromium
> resolves DNS itself). Persistent profiles require approval via
> `browser.open_profile` (1–64 chars `[A-Za-z0-9_-]`) and are confined to
> named profiles under `<data-dir>/browser-profiles/`; `browser.open` is
> ephemeral-only and rejects `profile_dir`.
