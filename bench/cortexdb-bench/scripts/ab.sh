#!/usr/bin/env bash
# Interleaved A/B of two cortexdb-bench binaries (T1G item 5).
#
# Usage: scripts/ab.sh BASE_BIN HEAD_BIN [OUT_DIR] [ROUNDS] [GROUPS]
#   BASE_BIN / HEAD_BIN  release cortexdb-bench binaries to compare
#   OUT_DIR              where per-run JSONL + summary.json go
#                        (default: results/ab)
#   ROUNDS               outer interleaved rounds (default 3; each
#                        bench invocation already runs 3 internal
#                        ABAB repeats, so 3 rounds = 9 samples/row)
#   GROUPS               comma list (default:
#                        single,bulk,gets,scan,fts,open,contention)
#
# Build the two binaries first, e.g.:
#   git worktree add ../pc-base 5415cad   # integ base
#   (cd ../pc-base/bench/cortexdb-bench && \
#     CARGO_TARGET_DIR=<own-target-dir> \
#     cargo build --release --bin cortexdb-bench)
#   (cd bench/cortexdb-bench && \
#     CARGO_TARGET_DIR=<own-target-dir> \
#     cargo build --release --bin cortexdb-bench)
# (with the usual dirigent-env.sh prefix per PC-BRIEF), then run
# this script from bench/cortexdb-bench. Release builds only;
# load1 is recorded per row and in summary.json. Rounds alternate
# execution order and rotate starting binary so host load drift
# does not favour either side. summary.json merges across calls
# sharing an OUT_DIR, so group subsets can run in batches.
set -u
BASE_BIN="${1:?usage: ab.sh BASE_BIN HEAD_BIN [OUT_DIR] [ROUNDS] [GROUPS]}"
HEAD_BIN="${2:?usage: ab.sh BASE_BIN HEAD_BIN [OUT_DIR] [ROUNDS] [GROUPS]}"
OUT_DIR="${3:-results/ab}"
ROUNDS="${4:-3}"
AB_GROUPS="${5:-single,bulk,gets,scan,fts,open,contention}"
python3 - "$BASE_BIN" "$HEAD_BIN" "$OUT_DIR" "$ROUNDS" "$AB_GROUPS" <<'PYEOF'
import json, os, statistics, subprocess, sys

base, head, outdir, rounds, groups_csv = sys.argv[1:6]
rounds = int(rounds)
groups = [g for g in groups_csv.split(",") if g]
os.makedirs(outdir, exist_ok=True)
bins = [os.path.abspath(base), os.path.abspath(head)]
labels = ["base", "head"]
summary_path = os.path.join(outdir, "summary.json")
all_rows = []
if os.path.exists(summary_path):
    try:
        all_rows = json.load(open(summary_path)).get("rows", [])
    except Exception:
        all_rows = []

for group in groups:
    for rnd in range(rounds):
        order = list(range(2))
        shift = (rnd + (0 if group < "m" else 1)) % 2
        if shift:
            order = order[::-1]
        if rnd % 2 == 1:
            order = order[::-1]
        for bi in order:
            binpath = bins[bi]
            label = labels[bi]
            out = os.path.join(outdir, f"{group}-{label}-r{rnd}.jsonl")
            env = dict(os.environ, CDB_BENCH_GIT_SHA=label)
            r = subprocess.run([binpath, "--only", group, "--out", out],
                               capture_output=True, text=True, env=env, cwd="/tmp")
            if r.returncode != 0:
                print(f"FAIL {group} {label} round {rnd}: {r.stderr[-800:]}")
                sys.exit(1)
            n = 0
            for line in open(out):
                d = json.loads(line)
                if d.get("meta"):
                    continue
                d["_bin"] = label
                d["_group"] = group
                d["_round"] = rnd
                all_rows.append(d)
                n += 1
            last = all_rows[-1] if all_rows else {"load1": 0}
            print(f"{group} round{rnd} {label}: {n} rows load1={last.get('load1', 0):.2f}",
                  flush=True)

def stats(vals):
    return {
        "n": len(vals),
        "median_ms_per_op": round(statistics.median(vals), 6),
        "min_ms_per_op": round(min(vals), 6),
        "max_ms_per_op": round(max(vals), 6),
    }

loads = [r["load1"] for r in all_rows]
summary = {
    "binaries": {"base": bins[0], "head": bins[1]},
    "rounds_per_group": rounds,
    "load1": {
        "min": round(min(loads), 2) if loads else None,
        "median": round(statistics.median(loads), 2) if loads else None,
        "max": round(max(loads), 2) if loads else None,
    },
    "rows": all_rows,
    "table": [],
}
keys = sorted({(r["row"], r["value_size"]) for r in all_rows})
arms = sorted({(r["engine"], r["variant"]) for r in all_rows})
for rowname, size in keys:
    for eng, var in arms:
        entry = {"row": rowname, "value_size": size, "engine": eng, "variant": var}
        ok = True
        for label in labels:
            vals = [r["ms_per_op"] for r in all_rows
                    if r["_bin"] == label and r["row"] == rowname
                    and r["value_size"] == size and r["engine"] == eng
                    and r["variant"] == var]
            if not vals:
                ok = False
                break
            entry[label] = stats(vals)
        if ok:
            summary["table"].append(entry)
json.dump(summary, open(summary_path, "w"), indent=1)
print(f"LOAD1 min={summary['load1']['min']} med={summary['load1']['median']} "
      f"max={summary['load1']['max']}")
for e in summary["table"]:
    line = (f"{e['row']} sz={e['value_size']} {e['engine']:<8} {e['variant']:<15} "
            f"base={e['base']['median_ms_per_op']:.4f} head={e['head']['median_ms_per_op']:.4f}")
    if e["engine"] == "cortexdb":
        line += f"  head/base={e['head']['median_ms_per_op'] / e['base']['median_ms_per_op']:.3f}x"
    print(line)
print(f"wrote {summary_path} ({len(all_rows)} rows)")
PYEOF
