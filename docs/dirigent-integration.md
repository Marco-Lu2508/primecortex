# Dirigent-Integration: PrimeCortex als ACP-Agent

Stand: 2026-12-15, PrimeCortex v0.11.0 (W3; stdio-Transport, Cancel bis in
den Core, Permission-Bridge, CortexDB-Session-Store). Dirigent-Fakten unten stammen aus dem
Dirigent-Repo (`crates/dirigent-acp`, `crates/dirigent-drivers`,
`crates/dirigent-server/src/agents_config.rs`, führt `agent-client-protocol` 5.6.1).
In Dirigent wird **nichts** geändert — die Verdrahtung macht der Parent.

## Startkommando

```sh
primecortex acp        # alias: primecortex serve
```

Der Prozess spricht **newline-delimited JSON-RPC 2.0** (ACP v1) auf
stdin/stdout. stdout ist ausschließlich der Wire; **alle Logs gehen nach
stderr**. Pro Session startet Dirigent einen eigenen Prozess
(`AcpDriver`: *one agent process per session*).

Handshake (Dirigent-Seite, `dirigent-acp` `connection.rs`):

1. Client → `initialize` (`protocolVersion: 1`, fs read/write, compact, terminal-auth)
2. Agent → `InitializeResponse`:
   - `protocolVersion: 1`
   - `agentCapabilities`:
     - `loadSession: true` → Dirigent darf `session/load` nutzen
     - `promptCapabilities: { image: false, audio: false, embeddedContext: true }`
       (Text-Anhänge werden als eingebettete Ressourcen geschickt)
     - `mcpCapabilities: { http: false, sse: false }`
     - `sessionCapabilities: { resume: {}, additionalDirectories: {} }`
       → Resume-Pfad in Dirigent: erst `session/resume`, sonst `session/load`
   - `authMethods: []` (Fake-/Env-Key-Betrieb braucht keinen Login-Flow)
   - `agentInfo: { name: "PrimeCortex", title: "PrimeCortex", version }`
   - `_meta.primecortex: { transport: "stdio", protocol: "acp-v1" }`
3. Client → `session/new { cwd, mcpServers: [] }` → `{ sessionId }`
   (IDs in-memory; `pc-session-<n>` ohne Wunsch-ID, `pc-<id>` mit `sessionId`)

Prompt-Zyklus (`session/prompt` mit Content-Blocks), Agent streamt laufend
`session/update`-Notifications:

| PrimeCortex sendet | Wert |
|---|---|
| `agent_message_chunk { content: {type:"text", text} }` | Text-Deltas live |
| `tool_call { toolCallId, title, kind, status:"in_progress", rawInput }` | Tool-Karte (Dirigent zeigt sie) |
| `tool_call_update { toolCallId, status:"completed"\|"failed" }` | Tool-Ergebnis |
| `session/request_permission` (agent→client **Request**) | gated Tool (`shell.run`, `requires_approval`) — Optionen `allow_once` / `reject_once` |

Prompt-Antwort: `{ sessionId, stopReason, … }` mit `stopReason` ∈
`end_turn` | `cancelled` | `max_turn_requests` (ACP-Pflichtfeld;
Dirigent mappt es auf seinen `StopReason`).

**Cancel:** `session/cancel` ist in ACP v1 eine **Notification**
(`{ sessionId }`, keine Antwort). Das Token propagiert bis in den Core
(`Agent::run_turn_cancellable`): Streaming, Approval-Warten und
Tool-Dispatch brechen ab; der Turn endet mit `stopReason: "cancelled"`,
die History bleibt resume-fähig (abgebrochene Calls bekommen Fehler-
Results). Als **Request** (In-Process/Tests) antwortet dieselbe Methode
zusätzlich `{ sessionId, cancelled: bool }`.

**Resume (E2E-Pfad):** `session/resume { sessionId, cwd }` re-attacht eine
bekannte In-Memory-Session ohne Replay; `session/load` registriert sie
neu und replayt die History als `session/update` **vor** der Antwort.
Unbekannte IDs → `-32002` (Session Not Found, ACP-Shape;
Dirigent fällt dann auf `session/new` zurück
und zeigt „fresh context"). Persistenz über Prozess-Neustart hinweg:
ist ein `SessionStore` attached (`AcpServer::with_session_store`; der
CLI-`acp`-Pfad hängt ihn an), persistiert jeder fertige Turn dorthin
(seit W3/T11 ein CortexDB-Store) und `session/load`/`session/resume`
seedet die History auch für nur im Store bekannte Wire-IDs. Ohne
attached Store bleibt der Prozess-State rein in-memory und Dirigent
degradiert auf Fresh (`ResumeOutcome::Fresh`).

## Fehlercodes

| Code | Bedeutung | Wann |
|---|---|---|
| `-32700` | Parse Error | Zeile ist kein JSON (Transport antwortet `id: null`, läuft weiter) |
| `-32601` | Method Not Found | unbekannte Methode |
| `-32602` | Invalid Params | fehlende/falsche `sessionId`/`prompt` (malformed params) |
| `-32002` | Session Not Found | wohlgeformte, aber unbekannte Session bei load/resume (`data.sessionId`) |
| `-32603` | Internal Error | Provider-/Agent-Fehler im Turn |

## `agents.toml`-Fragment (Dirigent, Operator-Datei)

Dirigent liest `<data-dir>/agents.toml` (Default) bzw. die Datei aus
`DIRIGENT_AGENTS`. Das aktzeptierte Schema ist **nicht** die
Catalog-JSONL-Form, sondern die flache `RawEntry`-Form
(`dirigent-server/src/agents_config.rs`, `#[serde(deny_unknown_fields)]`):

```toml
[[agent]]
id = "primecortex"
name = "PrimeCortex"
protocol = "acp"
command = "primecortex"
args = ["acp"]
description = "PrimeCortex: Rust agent harness (ACP over stdio)."
[agent.env]
# Werte NICHT ins Repo committen — nur Namen hier, Werte kommen aus der
# Dirigent-Umgebung / Secret-Resolver (DIRIGENT_SECRET_PRIMECORTEX_*).
PRIMECORTEX_PROVIDER = "openrouter"
PRIMECORTEX_MODEL = "anthropic/claude-sonnet-4"
PRIMECORTEX_REASONING = "max"
# PRIMECORTEX_API_KEY / PRIMECORTEX_BASE_URL: per Secret-Env setzen, nie literal.
```

Erlaubte Keys in `[[agent]]` (alles andere → Parse-Fehler):
`id`, `name`, `protocol` (`acp`|`hermes`|`prime`), `command`, `args`,
`env`, `description` (+ hermes-/prime-spezifische Keys, hier irrelevant).
`protocol = "acp"` → Dirigent startet `command args…` als Child mit
gepipes stdio, `DIRIGENT_*`-Vars werden aus der Umgebung entfernt
(`PRIMECORTEX_*` bleibt erhalten), `env` aus der Datei wird appliziert.

Alternativ ohne Datei: Dirigent-UI „Command line"-Tab mit Programm
`primecortex`, Argumenten `acp` und denselben Env-Namen — Ergebnis ist
derselbe `AcpDriver`-Pfad.

### Erforderliche Env-Variablen (`PRIMECORTEX_*`)

| Variable | Default | Zweck |
|---|---|---|
| `PRIMECORTEX_API_KEY` | — (ohne Key: deterministischer FakeProvider) | API-Key des OpenAI-kompatiblen Providers |
| `PRIMECORTEX_BASE_URL` | `https://openrouter.ai/api/v1` | Endpoint (z. B. eigener Router) |
| `PRIMECORTEX_MODEL` | `anthropic/claude-sonnet-4` | Modell-ID |
| `PRIMECORTEX_PROVIDER` | `openrouter` | Provider-Slug (`openai`, `anthropic`, …) |
| `PRIMECORTEX_REASONING` | `max` | Reasoning-Effort |

## `_meta`-Erweiterungen (Prime-Extra)

Blueprint-Vorgabe „Prime-Extra als `_meta`": PrimeCortex meldet in der
Prompt-Antwort unter `result._meta.primecortex`:

```jsonc
{
  "usage": { "promptTokens": 1, "completionTokens": 1, "totalTokens": 2, "turnsReported": 1 },
  "toolsRun": ["shell.run"],
  "finishedCleanly": true,
  "sessionTree": { "sessionId": "pc-session-1", "parentSessionId": null, "depth": 0, "steps": 1 }
}
```

Dirigent ignoriert fremde `_meta`-Keys heute (SDK-Verhalten) — Anzeige
(Usage-Chip, Tool-Liste, Session-Baum) wäre ein separater Dirigent-Patch
und ist hier **nicht** umgesetzt; die Daten liegen bereit.

## E2E-Testplan (Prompt → Tool-Card → Permission → Cancel → Resume)

Manuell/semi-automatisch gegen echten Dirigent-Prozess; deterministische
Stufe = FakeProvider (ohne `PRIMECORTEX_API_KEY`), Live-Stufe = mit Key.

1. **Prompt + Streaming:** Session in Dirigent starten → `initialize` +
   `session/new` ok → Prompt schicken → `agent_message_chunk`-Text
   erscheint live, Antwort endet mit `stopReason: end_turn`.
2. **Tool-Card:** Prompt, der ein Tool auslöst (Fake stopt text-only —
   daher Live-Modell oder skripteten Provider nutzen) →
   `tool_call`-Karte erscheint (`in_progress`), danach
   `tool_call_update completed`.
3. **Permission:** Prompt „run a shell command" (Live) →
   Dirigent zeigt Permission-Karte mit Optionen aus
   `session/request_permission` → **Allow once** → Tool läuft;
   **Reject** → Tool-Ergebnis ist der Fehler „not approved", Turn endet
   sauber. Cancel während der offenen Permission-Karte → Karte wird
   `cancelled` aufgelöst.
4. **Cancel:** Langer Prompt (hängendes Modell / `sleep`-Shell) →
   Cancel in Dirigent → Turn endet mit `stopReason: cancelled`,
   Session wird `Idle`, neuer Prompt geht wieder.
5. **Resume:** Session schließen (Prozess lebt) → Session erneut öffnen
   (Dirigent versucht `session/resume`, sonst `session/load`) →
   Kontext ist da („Session restored"). Nach **Prozess-Neustart**:
   mit attached `SessionStore` (CLI-`acp`-Pfad) seedet `session/load`
   die History aus dem CortexDB-Store — Kontext ist wieder da;
   ohne Store zeigt Dirigent Fresh-Kontext (erwartet).
6. **Fehlerpfade:** Unbekannte Methode → `-32601`; kaputtes JSON auf
   stdin → `-32700` und Transport lebt; Provider ohne Key → Fake-Antwort
   statt Crash.

Verifikation auf PrimeCortex-Seite (dieser Branch): Unit-Tests in
`primecortex-core` (Cancel im Streaming, AsyncApprover gewinnt gegen
Sync-Approver) und `primecortex-acp` (init-Shape, gated Tool fragt den
Handler, Cancel-Notification, Pipe-Transport) plus Subprozess-Smoke mit
echten Pipes (initialize/prompt/newsession/load-fail/parse-error).

## Was für Dirigent noch fehlt (Parent verdrahtet)

- `agents.toml`-Eintrag oben in die Operator-Datei übernehmen (oder
  Command-Line-Agent in der UI anlegen) + `PRIMECORTEX_API_KEY` als
  Secret setzen.
- Kein Dirigent-Code nötig für den Basis-Pfad (ACP-Driver existiert).
  Optional später: `_meta.primecortex`-Anzeige (usage/toolsRun/sessionTree),
  Model-/Mode-Picker (PrimeCortex meldet heute keine Controls → Dirigent
  zeigt keine Picker, korrekt so).
- Session-Persistenz über Neustarts: umgesetzt — der CLI-`acp`-Pfad
  hängt einen `SessionStore` (CortexDB seit W3/T11) an den Server;
  `session/load`/`session/resume` seedet daraus. Dirigent fällt ohne
  Store (z. B. nacktes In-Process-Embedding) weiter sauber auf Fresh zurück.
