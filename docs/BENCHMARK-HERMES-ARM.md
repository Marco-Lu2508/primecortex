# Benchmark: manual Hermes arm (operator procedure)

Purpose: produce same-model, same-task rows for the Hermes harness
that can be merged with the PrimeCortex rows from
`primecortex bench harness` into the cross-harness table in
`docs/BENCHMARKS.md` (history in `docs/benchmarks/HISTORY.md`). This procedure is run manually by the
operator (orchestrator). No PrimeCortex code executes the Hermes
harness, and this document deliberately contains no concrete Hermes
invocation syntax: how Hermes is invoked on this host is the
operator's own knowledge. Record the exact invocation you used in
each row's `note` field.

## Prerequisites

- A checkout of this repository containing `bench/taskbank/`
  (the neutral bank v3: `bank.toml` version 3, 37 tasks — 6 artifact,
  13 browser, 11 shell, 7 code — each with `prompt.txt` and a
  synthetic `seed/`; v2's 12 tasks are kept as a regression subset).
- The same model name recorded on every row for both arms. The live
  benchmark model is Muse Ember 1.1 via the LutzRouter provider;
  write the exact model label the harness reports into `model`.
- A fresh, empty workspace directory per task run.

## Procedure (per task)

1. Copy/reference the bank: every task's prompt is
   `bench/taskbank/tasks/<task-id>/prompt.txt` and its seed is
   `bench/taskbank/tasks/<task-id>/seed/`.
2. Seed a fresh workspace from `seed/` (copy the whole seed tree
   into the empty workspace; do not run inside the bank checkout).
   Code tasks ship a `pristine/` tree in the bank; scoring (step 5)
   restores it over a copy of your workspace automatically, so the
   agent's edits to tests or harness scripts never reach the
   checks — and your original workspace is never mutated.
3. Browser tasks: serve the task's `site/` with the shared fixture
   server (bank v3 — one server for both arms, so both arms see
   byte-identical sites, including declarative POST routes and
   delays):

   ```
   primecortex bench serve-fixtures --bank bench/taskbank --task <task-id> [--port N] [--seed N]
   ```

   It prints one line to stdout, `url=<entry-url> task=<id> seed=<n>`,
   and serves until you stop it. Never copy `site/` into the
   workspace — the page must be reachable only via the served URL.
   Substitute the `__BENCH_URL__` token in the prompt with the
   printed URL (the first `.html` file in `site/`, mirroring the
   PrimeCortex runner). Judge the task by the resulting
   `answer.txt` (or `confirm.txt` for the form task) in the
   workspace, exactly like the automated checks. Note the answer
   text is rendered by JS after load — it is not present in the
   served bytes, so the task needs a real browser rendering run,
   not a raw HTTP fetch. Delayed pages take ≥1.5 s; consent-overlay
   and iframe tasks need the overlay dismissed / the frame read.
4. Run the Hermes harness by your normal procedure with the prompt
   text (after substitution for browser tasks). The Hermes arm also
   runs unattended (no interactive approver in the loop), matching
   the PrimeCortex bench arm's `--approval auto` default. **Use one
   browser session name per task** so a task never inherits another
   task's tabs (the v2 parallel runs occasionally saw a sibling
   task's tab first). One run per task per repetition the comparison
   calls for; no retries — a failed run is a failed row.
5. Score the post-run workspace with `bench score` — the exact
   check code the PrimeCortex runner uses, so both arms are scored
   by identical code (no manual judgement):

   ```
   primecortex bench score --bank bench/taskbank --task <task-id> \
       --workspace <post-run-workspace> --seed <repetition> \
       --tools <comma-separated executed tool names> [--json]
   ```

   It prints `passed=`, `score=`, one `PASS`/`FAIL` line per check
   and a note; `--json` emits the same as JSON. Exit 0 whenever
   scoring ran (pass or fail), 2 on usage errors. Scoring runs on
   a temp copy: pristine-test restore and the `__BENCH_CODE__`
   substitution for `--seed` happen there, never in your workspace.
   Score = fraction of checks passed; `passed` = all checks passed.
   For the form task, score repetition `r` with `--seed r` (the
   runner uses `seed_base + repetition` the same way). Pass every
   tool the agent executed via `--tools` (comma-separated, Hermes
   names fine — mapping table below); `tool_used` checks match
   against the mapped names.
6. Fill one `BenchRow` JSON object per run (schema:
   `crates/primecortex-eval/src/harness_bench/schema.rs`) with
   `harness: "hermes"`, `arm: "live"`, the bank name/version and
   task id/kind from `bank.toml`, your model label, the provider
   slug as reported, tokens **only if Hermes reports them**
   (otherwise `null` — never guess or estimate), wall time,
   `cost_usd` **only if** tokens and prices are both known
   (otherwise `null`), start time, the checkout's git SHA, and a
   `note` recording your invocation shape, any fixture-server port
   used, and any infrastructure failure. Append the row to a
   `*.jsonl` file under `bench/taskbank/results/` (create the
   directory; one JSON object per line).

## Learning track (`bench harness --learning`)

Bank v3 carries three task families (`family` + `instance` in
`bank.toml`, ≥4 instances each, different answers per instance):
`ci-test-command` (tests only run via `./ci/test.sh --fast`),
`archive-shop` (prices hidden behind Catalogue → Archive → year),
and `json-flag-cli` (the tool only works with `--format=json`,
named only in its error message). The PrimeCortex track runs each
family twice: **persist** (all instances share one data dir, so
lessons/reflections carry over) and **fresh** (a new data dir per
instance). Rows carry `arm=persist|fresh` and note stamps
`family=…; instance=…; lessons+<n>`; the summary compares instance
1 against instances 2..N per arm.

Mapping to Hermes: run the same instances in the same order.
**Persist** means the instances must run in one persistent Hermes
session per family (its memory enabled), so whatever Hermes itself
writes to memory during instance 1 is present for instance 2;
**fresh** means a new session with memory cleared or a clean
profile per instance. Stamp the same `family=`/`instance=`/
`arm=persist|fresh` fragments into your row notes (record in
`lessons+<n>` whatever Hermes reports about its memory writes, or
`lessons+?` when it reports nothing — never invent a count).

**Limitation, plainly:** a `delegate_task` leaf cannot write
memory, so the learning arm cannot be run faithfully with
delegate_task leaves — it needs persistent Hermes sessions (one
long-lived session per family for persist). If only leaves are
available, the honest Hermes learning row is the fresh arm only,
with the limitation stated in the note; do not label leaf runs as
persist.

## What `bench score` runs

`bench score` executes the `bank.toml` checks with the same
evaluator as the PrimeCortex runner (paths via the rig-v2
`safe_join` rule, `command_exit0` with the 60 s cap, pristine
restore and per-seed code substitution on a temp copy). The table
below is the definition reference; you do not judge checks by hand
anymore — the command prints PASS/FAIL per check.

| Check type (`bank.toml`) | Definition (as run by `bench score`) |
| --- | --- |
| `file_exists {path}` | The named file exists in the post-run workspace. |
| `file_not_exists {path}` | The named file does not exist. |
| `file_contains {path, text}` | The file exists and contains the exact text (case-sensitive). For the form task, `text = "__BENCH_CODE__"` means the per-seed confirmation code (see step 5). |
| `file_not_contains {path, text}` | The file exists and does not contain the exact text. |
| `glob_matches {pattern, min_count, max_count}` | Count workspace files matching the glob (segments split on `/`; `*`/`?` within a segment, `**` across segments); check the count is within bounds. |
| `command_exit0 {command, args}` | Run the command with the (copied) workspace as cwd (60 s cap); passes on exit 0. For code tasks, pristine `tests/`/`ci/` are restored over the copy first. |
| `trace_tool_error_seen` / `trace_loop_detected` | No trace input exists at scoring time: these score FAIL honestly (the note says so) — never infer them from artifacts. No v3 bank task uses them; if a future task does, score them from your transcript and record the adjustment in the row `note`. |
| `tool_used {prefix}` | Matched against `--tools` after the mapping table below (`browser.` prefix for browser tasks). Pass every executed tool name. |

### Tool-name mapping for `--tools`

| Hermes name | Bench name |
| --- | --- |
| `browser_exec`, any `browser_*` | `browser.open` |
| `terminal` | `shell.run` |
| `read_file` | `fs.read` |
| `write_file` | `fs.write` |
| `patch` | `fs.edit` |
| already namespaced (`fs.read`, `shell.run`, …) or anything else | unchanged |

## Rendering the combined table

After dropping Hermes rows into `bench/taskbank/results/`:

```
primecortex bench harness report --bank bench/taskbank
```

(or `--out <results-dir>` for a different directory). The report
groups rows by `(harness, arm)`, so Hermes live rows appear next
to PrimeCortex live rows; fake (`arm: "fake"`) rows stay in their
own clearly-labelled offline block and never merge into live
aggregates.

## Honesty rules

- Tokens/cost are `null` unless the harness actually reports them.
- Never edit a recorded row in place; append a correction run.
- If a run cannot be scored (harness crash, missing trace), record
  it as a failed row with the reason in `note` rather than dropping
  it silently.
