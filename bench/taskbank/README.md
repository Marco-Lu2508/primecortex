# Neutral harness bench bank (v2)

Shared task set for same-model cross-harness comparison (T18).
`bank.toml` lists 12 tasks: 6 artifact, 3 browser, 3 shell. Check
types mirror the rig-v2 vocabulary (`file_exists`, `file_contains`,
`file_not_exists`, `file_not_contains`, `glob_matches`,
`command_exit0`, trace checks). Seeds are synthetic files only.

Version history (every v1 → v2 change):
- (T25) `multi-file-output`: the `out/b.txt` check is now
  `text = "B"` instead of `"B\n"`, because the prompt
  (`content: B`) never asks for a trailing newline.
- (T25 add-on) Browser tasks now actually require a browser:
  each browser task's page moved from `seed/` to a separate
  `site/` dir (`site = "tasks/<id>/site"` in `bank.toml`) that
  the fixture server serves and that is never copied into the
  workspace; the loader rejects a browser task whose seed
  contains any `.html`. The answer text is rendered by inline
  JS after load (assembled from char codes), so the literal
  answer appears nowhere in the served HTML/JS bytes — a raw
  HTTP fetch cannot solve the task. Every browser task gained
  a `tool_used` trace check (`prefix = "browser."`), so a pass
  requires an executed browser tool, not just `answer.txt`.
v1 rows are not comparable for multi-file-output or any
browser task.

Browser prompts contain `__BENCH_URL__`; the PrimeCortex runner
substitutes a `http://127.0.0.1:<port>/<page>` URL served from the
task seed. Manual arms (see `docs/BENCHMARK-HERMES-ARM.md`) serve
the same seed the same way and substitute the same token.

Run offline: `primecortex bench harness --bank bench/taskbank --out <dir>`
(default is the fake provider). Results are `BenchRow` JSONL (see
`crates/primecortex-eval/src/harness_bench/schema.rs`).
