# Benchmark: manual Hermes arm (operator procedure)

Purpose: produce same-model, same-task rows for the Hermes harness
that can be merged with the PrimeCortex rows from
`primecortex bench harness` into the cross-harness table in
`docs/BENCHMARKS.md`. This procedure is run manually by the
operator (orchestrator). No PrimeCortex code executes the Hermes
harness, and this document deliberately contains no concrete Hermes
invocation syntax: how Hermes is invoked on this host is the
operator's own knowledge. Record the exact invocation you used in
each row's `note` field.

## Prerequisites

- A checkout of this repository containing `bench/taskbank/`
  (the neutral bank: `bank.toml`, 12 tasks — 6 artifact, 3 browser,
  3 shell — each with `prompt.txt` and a synthetic `seed/`).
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
3. Browser tasks: serve the task's `site/` directory (bank v2;
   never copy it into the workspace — the page must be reachable
   only via the served URL) on `127.0.0.1` with any static file
   server, and substitute the
   `__BENCH_URL__` token in the prompt with
   `http://127.0.0.1:<port>/<page>` (the first `.html` file in
   `site/`, mirroring the PrimeCortex runner). Judge the task by the
   resulting `answer.txt` in the workspace, exactly like the
   automated checks. Note the answer text is rendered by JS after
   load — it is not present in the served bytes, so the task needs
   a real browser rendering run, not a raw HTTP fetch.
4. Run the Hermes harness by your normal procedure with the prompt
   text (after substitution for browser tasks). The Hermes arm also
   runs unattended (no interactive approver in the loop), matching
   the PrimeCortex bench arm's `--approval auto` default. One run per task
   per repetition the comparison calls for; no retries — a failed
   run is a failed row.
5. Score the post-run workspace with the same check definitions
   from `bank.toml` (mapping below). Score = fraction of checks
   passed; `passed` = all checks passed.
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

## Check-type mapping (manual judgement)

| Check type (`bank.toml`) | Manual judgement |
| --- | --- |
| `file_exists {path}` | The named file exists in the post-run workspace. |
| `file_not_exists {path}` | The named file does not exist. |
| `file_contains {path, text}` | The file exists and contains the exact text (case-sensitive). |
| `file_not_contains {path, text}` | The file exists and does not contain the exact text. |
| `glob_matches {pattern, min_count, max_count}` | Count workspace files matching the glob (segments split on `/`; `*`/`?` within a segment, `**` across segments); check the count is within bounds. |
| `command_exit0 {command, args}` | Run the command with the workspace as cwd (60 s cap); passes on exit 0. |
| `trace_tool_error_seen` / `trace_loop_detected` | Judge from your harness's own trace/log for the run; if it keeps no such trace, mark the check failed and say so in `note` — never invent a trace. |
| `tool_used {prefix}` | Score it yourself from the subagent transcript: the check passes only if the transcript shows an executed tool whose name starts with `prefix` (for browser tasks, `browser.` — e.g. your `browser_exec` calls count when they actually ran a browser tool). State how you scored it in the row's `note` field (e.g. "tool_used(browser.) scored from subagent transcript browser_exec calls"). Never infer it from `answer.txt` alone. |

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
