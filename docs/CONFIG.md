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
