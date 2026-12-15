# Neutral harness bench bank (v3)

Shared task set for same-model cross-harness comparison (T18; v3 in
T30). `bank.toml` lists 37 tasks: 6 artifact, 13 browser, 11 shell,
7 code. Check types mirror the rig-v2 vocabulary (`file_exists`,
`file_contains`, `file_not_exists`, `file_not_contains`,
`glob_matches`, `command_exit0`, trace checks). Seeds are synthetic
files only.

Version history (every v1 → v2 → v3 change):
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
- (T30) Bank v3: 25 harder tasks added (6 browser multi-page /
  form-POST / delayed / consent / iframe / table, 3 Python code
  tasks with pristine-restored tests, 2 recovery, 2 multi-step)
  plus 3 learning families × 4 instances (`ci-test-command`,
  `archive-shop`, `json-flag-cli`). All v2 tasks kept as the
  regression subset. The answer-leak gate now covers every
  kind (prompt only; browser seeds too): case/whitespace
  normalized, digit-grouping aware, with per-check
  `allow_in_prompt = true` for instructional literals.
  `shell-count-files`, `shell-name-report` and
  `shell-grep-errors` prompts were rewritten to stop stating
  their answers. Fixture serving is unified behind
  `primecortex bench serve-fixtures` (static + declarative
  POST routes + delays + per-seed codes from `site/routes.toml`).
  `bench harness --learning` runs the persist-vs-fresh
  learning-effect track over the families.

v1 rows are not comparable for multi-file-output or any
browser task; v2 rows are not comparable for shell-count-files,
shell-name-report or shell-grep-errors (prompts rewritten).

Browser prompts contain `__BENCH_URL__`; the PrimeCortex runner
substitutes a `http://127.0.0.1:<port>/<page>` URL served from the
task's `site/` (the same code path as `bench serve-fixtures`).
Manual arms (see `docs/BENCHMARK-HERMES-ARM.md`) run
`bench serve-fixtures` and substitute the same token.

Run offline: `primecortex bench harness --bank bench/taskbank --out <dir>`
(default is the fake provider). Learning track:
`primecortex bench harness --bank bench/taskbank --learning`.
Results are `BenchRow` JSONL (see
`crates/primecortex-eval/src/harness_bench/schema.rs`).
