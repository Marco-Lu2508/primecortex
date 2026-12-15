# Neutral harness bench bank (v2)

Shared task set for same-model cross-harness comparison (T18).
`bank.toml` lists 12 tasks: 6 artifact, 3 browser, 3 shell. Check
types mirror the rig-v2 vocabulary (`file_exists`, `file_contains`,
`file_not_exists`, `file_not_contains`, `glob_matches`,
`command_exit0`, trace checks). Seeds are synthetic files only.

Version history: v2 (T25) fixes the `multi-file-output` check —
`out/b.txt` is now checked for `text = "B"` instead of `"B\n"`,
because the prompt (`content: B`) never asks for a trailing
newline. v1 rows are not comparable for multi-file-output.

Browser prompts contain `__BENCH_URL__`; the PrimeCortex runner
substitutes a `http://127.0.0.1:<port>/<page>` URL served from the
task seed. Manual arms (see `docs/BENCHMARK-HERMES-ARM.md`) serve
the same seed the same way and substitute the same token.

Run offline: `primecortex bench harness --bank bench/taskbank --out <dir>`
(default is the fake provider). Results are `BenchRow` JSONL (see
`crates/primecortex-eval/src/harness_bench/schema.rs`).
