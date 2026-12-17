# Configuration

Runtime configuration for PrimeCortex invocations: agent-building
surfaces (`run`, `repl`, `batch`, `wave`, ACP, eval) all resolve
through the same flag/env/config layering. This page covers the
per-call output cap (W5 T33); provider/model selection lives in
`docs/PROVIDER-MATRIX.md`.

## Per-call output cap (`max_output_tokens`)

Every model call is sent a `max_tokens` cap. Two failure modes are
bounded by it:

- **Length truncation.** A step that hits the cap ends with
  `finish_reason = length` (or `max_tokens` on Anthropic-shaped
  wires). If the batch was cut inside tool calls, nothing is
  executed: each call is closed with a tool error telling the
  model its output was cut and to split large writes into smaller
  calls. Plain text is kept and the model is nudged (as a user
  message) to continue concisely or act. At most 2 recoveries per
  turn; after that the turn stops honestly with stop reason
  `output_truncated` (see `docs/TROUBLESHOOTING.md`).
- **Degenerate repetition.** While streaming, a repetition guard
  watches the text and thinking channels separately: the same
  4-word n-gram more than 10 times in the last 400 words, the
  same line (8+ chars) more than 10 times among the last 40
  lines, a run of 128 identical characters, or 256 whitespace
  characters. On a trip the stream is aborted, the degenerate
  tail discarded, and the step retried once with a corrective
  system note. A second trip in the same step stops the turn
  with stop reason `degenerate_output`. Tool-call arguments are
  not guarded (they arrive assembled); the cap bounds them.

### Default and rationale

Default: **16384 tokens** per call
(`AgentConfig::max_output_tokens`, core
`DEFAULT_MAX_OUTPUT_TOKENS`).

Rationale: live bank rows showed single steps generating
65,809-68,795 output tokens against the provider default (no cap
was sent), each runaway step costing roughly 200-280 s of wall
time; normal rows use 1.5-3k output tokens per turn. 16384 is an
order of magnitude above a normal step and still carries roughly
64k characters of text, so legitimate large tool arguments (big
file writes, long generated documents) fit comfortably, while one
runaway step can no longer burn a provider-default 64k+
generation. Repeated recoveries let a genuinely large answer
continue across calls instead of being cut once and lost.

**Thinking-budget invariant.** On Anthropic-shaped wires
`max_tokens` must exceed the thinking `budget_tokens`. The cap
never raises the wire value: the thinking budget is clamped to
leave headroom under the caller cap (see `anthropic_thinking` in
the provider crate), and is omitted entirely when it cannot fit
— the body stays valid at every cap/effort combination.

### Overrides (precedence)

Highest first; the first layer with an opinion wins:

| Layer | Setting | Provider-default opt-out |
|---|---|---|
| CLI flag | `--max-output-tokens N` | `0` |
| Environment | `PRIMECORTEX_MAX_OUTPUT_TOKENS=N` | `0`, `none`, `off` |
| Routing config | `max_output_tokens = N` in the `--config` / `$PRIMECORTEX_CONFIG` TOML | `0` |
| Core default | 16384 | — |

`None` (flag/env/config layer) means "send no cap; the provider
default applies" and is available explicitly on every layer.
Programmatic use: `AgentConfig { max_output_tokens: None, .. }`
for provider default, `Some(n)` for a cap.

### Telemetry

Every turn outcome carries runaway telemetry
(`TurnOutcome::runaway`), rendered into bench row notes and the
`primecortex run --mode json` `done` event:

- `max_step_output_tokens` — largest provider-reported completion
  tokens of any single step (`0` when no step reported any).
- `finish_length` — steps ending in a length finish.
- `degenerate_aborts` — streaming guard aborts.
- `truncation_recoveries` — length recoveries applied (max 2).

Aborted partial output (no `Done` usage arrives for an aborted
stream) is folded into turn/session token budgets as a chars/4
estimate — the same estimator the compaction budget uses — so a
budgeted turn cannot hide aborted spend. Provider-reported
counts elsewhere are never estimated.

## Continuing a session with `run` (`--session` / `--continue`)

`primecortex run "<prompt>" --session <id>` continues an
existing session non-interactively (W6 T49): the REPL resume
path (`SessionStore::resume`) loads the history, the prompt
runs as the next turn, and the turn persists into the same
session id. The text `session:` line and the JSON `done`
line both report that id, so scripts can chain turns.
Without `--session`, plain `run` starts a fresh session, as
before.

- Unknown or unparseable id: exit 2 naming `--session` and
  the id (try `sessions list`); nothing is created. The
  command never silently starts a fresh session instead.
- `run "<prompt>" --continue`: same, for the newest session
  for the current `--cwd` in the data dir (newest activity
  first, as `sessions list` orders). No session for the cwd:
  exit 2 naming `--continue`.
- `--session` and `--continue` compose with `--autonomous`,
  `--fake`, `--mode json` and `--data-dir`; when both are
  given, `--session` wins.
- Compaction/truncation and token budgets apply to the
  loaded history exactly as in an interactive resume, and
  lesson injection/attribution treat the continued turn as
  a new turn of the same session. A `learning verdict
  --session <id>` therefore covers the whole (possibly
  continued) session, once — subsequent continuations do
  not re-attribute it (T46 idempotence).

## Related budgets

`AgentBudget` (`max_turn_tokens` / `max_session_tokens`) bounds
cumulative provider-reported usage per turn/session and is
checked after every model call, including guard retries and
recoveries. `--max-context-tokens` bounds compaction context,
not output; the two knobs are independent.

The shipped CLI and ACP builders never run uncapped: when a
budget field is unset they fill the documented defaults — 2M
tokens per turn and 10M per session (the core library default
stays unlimited for embedders who set their own budgets) — and
unset per-call output caps resolve to 16384 tokens (see
`--max-output-tokens` above). On the ACP surface an unset output
cap therefore also resolves to 16384; pass an explicit cap in
the agent config to choose differently.

## Independent review at completion (`review`)

Before a clean final answer is accepted, a turn that changed
the workspace may run one **fresh-context critic call**: same
model, no tools, no history. The critic sees only the original
task, the changed files (unified diffs against turn-start
content, truncated to ~6k estimated tokens with the truncation
recorded), and the executed commands with exit codes and the
last 20 output lines. The agent's own prose, claims and
confidence never reach it. It replies
`{"verdict":"ok"|"issues","issues":[{"file","problem","evidence"}]}`
with at most 3 issues; anything malformed counts as `ok`. On
`issues`, the findings enter the agent's context as one
system-style note and the agent gets one more round (a second
critic→revision cycle only with `review_rounds = 2`); after
that the answer is accepted as-is.

### Keys and overrides (precedence)

Highest first; the first layer with an opinion wins:

| Layer | Setting | Default |
|---|---|---|
| CLI flag | `--review off\|auto\|on`, `--review-rounds N` | `auto`, `1` |
| Environment | `PRIMECORTEX_REVIEW`, `PRIMECORTEX_REVIEW_ROUNDS` | — |
| Routing config | `review = "auto"`, `review_rounds = 1` in the `--config` / `$PRIMECORTEX_CONFIG` TOML | — |
| harness.json | `review`, `review_rounds` in `<data_dir>/harness.json` (top-level or nested `review.mode` / `review.rounds`) | — |
| Core default | `ReviewMode::Auto`, 1 round | — |

`review_rounds` is clamped to 1..=2. Unknown values on any
layer are ignored (the next layer applies).

### Exact trigger rule

The critic runs at a clean final-answer acceptance only:

- `off`: never.
- `on`: whenever the turn changed the workspace (an
  `fs.write`/`fs.edit`/`fs.delete`/`fs.move` call, or a
  shell-like command — diffs come from turn-start snapshots of
  every touched path).
- `auto`: as `on`, **unless** a verification command passed
  after the last edit (the turn's verification evidence), or
  the change is limited to one newly created output file with
  no other edits, no shell commands and no tool errors (the
  pure answer-task shape).

A turn that changed nothing, did not finish cleanly, or was
cancelled never runs the critic in any mode.

### Telemetry

Critic tokens fold into the turn/session usage and bench
token totals like any other model call. Every run (and skip)
is recorded as a `review` trace event
(`{verdict, issues, tokens, truncated, skipped_reason}`):
eval trace records carry it in their `reviews` list,
`primecortex run --mode json` emits a `review` line and the
`done` line's `review` object, and session exports list the
revision notes that intervened (`review_events` in
transcript-json; the note itself is a system message in every
format).

## Store retention, decay cadence, and read-only opens

These defaults live in code (no flag/env override today); the
constants are named so embedders and tests can pin them.

| Store | Cap | Enforcement |
|---|---|---|
| Lessons (`primecortex_memory::MAX_LESSONS`) | 10,000 non-force rows (+ 50 per scope glob) | Lowest-ranked rows evict inside every lesson prune — hence on every file-backed memory open. `force` lessons never evict by cap. |
| Reflections (`MAX_REFLECTIONS_PER_SESSION`) | 200 per session | Oldest reflections of that session delete in the inserting transaction. |
| Memory entries (`MAX_ENTRIES`) | 100,000 rows | Oldest insertion sequences evict on file-backed memory open. |
| ExpeL pool (`MAX_POOL_ENTRIES`) | 1,000 pool entries | Oldest pool entries evict after every pool add. |

- **Decay cadence.** Confidence decay (`decay_stale`, absolute
  semantics) runs once per file-backed `MemoryStore::open`, after
  the lesson prune: 30-day half-life, entries unused for under
  7 days untouched, floor 0.0. Reopening inside the window is a
  no-op (idempotent).
- **Ledger retention.** `sessions delete <id>` retains the
  session's tool-effect ledger rows for the audit chain (the
  default, deliberate). `sessions purge <id> --with-ledger`
  deletes the session and then deliberately removes its ledger
  rows; without `--with-ledger` the purge command refuses and
  deletes nothing.
- **Read-only CortexDB opens.** Library embedders can open an
  existing database with `Options::default().read_only(true)`:
  shared lock, no file created or modified (no `LOCK`/`COMMITSEQ`
  creation, no manifest rebuild, no torn-tail truncation, no
  sequence reset), reads catch up with peer commits, and every
  write (`put`/`delete`/`write`/`flush`/`snapshot`/`compact`,
  creating a table) returns `Unsupported`. Several read-only
  opens may coexist with one writer. File/directory modes are
  documented in `docs/THREAT-MODEL.md` (new files `0600`; the
  database directory mode belongs to its creator).
- **Legacy SQLite files.** Session, memory, and schedule files
  with a `SQLite format 3` header fail closed on open (backup
  copy preserved at `<path>.pre-cortexdb.bak`, original left in
  place, error names the backup): there is no SQLite importer,
  and the stores never silently start empty over existing data.
  Move the file aside (the backup already holds its bytes) to
  start an empty store.

## Feedback-triggered reflection (`feedback_reflection`)

External verdict feedback (`learning verdict --feedback`,
`run --feedback`, or the documented `Feedback (passed=...
steps=...):` prefix on a continued session) may run one
reviewer call distilling at most 3 typed items (lesson /
environment fact / correction) into the stores. Precedence
(highest first): `--feedback-reflection off|auto|on` flag >
`PRIMECORTEX_FEEDBACK_REFLECTION` env > routing-config
`feedback_reflection = "auto|on|off"` > harness.json
`feedback_reflection` (top-level or nested `mode`) > core
default `auto` (reflect on failed/unknown-outcome verdicts;
passed verdicts need `--needs-reflection`; `--outcome unknown`
records free-text-only feedback with counters untouched). See
`docs/LEARNING-SYSTEM.md` §15.

## Side-call output budgets (`side_call_max_tokens`)

Every side call (reflection, distillation, feedback reflection,
compaction summaries, profile extraction, playbook/ExpeL
distillation, title generation, auto-review) requests the
shared side-call budget instead of a small fixed cap: reasoning
models spend the whole small cap on reasoning tokens and return
empty visible text. Default floor **4096**; override with
`PRIMECORTEX_SIDE_CALL_MAX_TOKENS=<n>` (n >= 256) or the
routing-config/harness.json key `side_call_max_tokens`. Side
calls also send `reasoning_effort = "low"` when unset. When a
reply comes back empty at/near the cap (or finish = length),
the helper retries ONCE at 2x (cap 16384) and logs
`side_call_budget_exhausted {purpose, max_tokens,
completion_tokens, retried}` to stderr. The main agent turn is
unchanged (`max_output_tokens`, default 16384); the T45 critic
rides the main-turn cap already. See
`docs/LEARNING-SYSTEM.md` §16.
`feedback_max_facts` (env `PRIMECORTEX_FEEDBACK_MAX_FACTS`,
default 5) caps facts stored from one passed reflection;
`env_facts_max` (env `PRIMECORTEX_ENV_FACTS_MAX`, default 12)
and `env_facts_tokens` (env `PRIMECORTEX_ENV_FACTS_TOKENS`,
default 1200) bound injected environment facts per turn.
One-off results are refused by the durability gate
(`one_off_result`). See `docs/LEARNING-SYSTEM.md` §15 (T56).
`episodes = off|auto|on` (env `PRIMECORTEX_EPISODES`, default
`auto`), `episodes_k` (default 3) and `episodes_tokens`
(default 1500) are resolved flag > env > routing-config >
harness.json like the other keys; see §15 (T57).
`episodes_recent` (env `PRIMECORTEX_EPISODES_RECENT`, flag
`--episodes-recent`, default 4) sets the recent-episode window
that always injects after a regime change; see the T58
paragraph in `docs/LEARNING-SYSTEM.md` section 15.
