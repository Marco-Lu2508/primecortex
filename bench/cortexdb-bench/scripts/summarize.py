#!/usr/bin/env python3
"""Compact per-row summary for cortexdb-bench A/B samples (T29).

Reads raw sample JSONL (one object per sample, as written by
`scripts/ab.sh` per-run files or a merged `samples.jsonl`) or an
older `summary.json` carrying a raw `rows` array, and writes a
compact summary: one entry per
(row, value_size, engine, variant, arm) with n, median/min/max
ms_per_op and the load1 range. Raw samples stay out of git; this
summary is what gets committed (well under 50 KB per round).

Usage: summarize.py <samples.jsonl|summary.json>... <out.json>
       summarize.py --check <summary.json>   # validate shape only
"""

import json
import statistics
import sys


def load_rows(paths):
    rows = []
    for path in paths:
        with open(path) as fh:
            text = fh.read()
        stripped = text.strip()
        if not stripped:
            continue
        if stripped.startswith("{"):
            # Could be one JSONL line or a whole summary document;
            # try the document first when it parses as one object
            # with a rows array.
            try:
                doc = json.loads(stripped)
            except json.JSONDecodeError:
                doc = None
            if isinstance(doc, dict) and isinstance(doc.get("rows"), list):
                rows.extend(doc["rows"])
                continue
        for line in stripped.splitlines():
            line = line.strip()
            if not line:
                continue
            row = json.loads(line)
            if isinstance(row, dict) and isinstance(row.get("rows"), list):
                rows.extend(row["rows"])
            elif not row.get("meta"):
                rows.append(row)
    return rows


def summarize(rows):
    groups = {}
    loads = []
    for row in rows:
        key = (
            row.get("row"),
            row.get("value_size"),
            row.get("engine"),
            row.get("variant"),
            row.get("_bin", "single"),
        )
        groups.setdefault(key, []).append(row)
        if isinstance(row.get("load1"), (int, float)):
            loads.append(row["load1"])
    summaries = []
    for (name, size, engine, variant, arm), items in sorted(
        groups.items(), key=lambda kv: (str(kv[0][0]), kv[0][1] or 0, str(kv[0][2]), str(kv[0][3]), str(kv[0][4]))
    ):
        vals = sorted(r["ms_per_op"] for r in items if isinstance(r.get("ms_per_op"), (int, float)))
        row_loads = [r["load1"] for r in items if isinstance(r.get("load1"), (int, float))]
        if not vals:
            continue
        summaries.append(
            {
                "row": name,
                "value_size": size,
                "engine": engine,
                "variant": variant,
                "arm": arm,
                "n": len(vals),
                "median_ms_per_op": round(statistics.median(vals), 6),
                "min_ms_per_op": round(min(vals), 6),
                "max_ms_per_op": round(max(vals), 6),
                "load1_min": round(min(row_loads), 2) if row_loads else None,
                "load1_max": round(max(row_loads), 2) if row_loads else None,
            }
        )
    return {
        "load1": {
            "min": round(min(loads), 2) if loads else None,
            "median": round(statistics.median(loads), 2) if loads else None,
            "max": round(max(loads), 2) if loads else None,
        },
        "summaries": summaries,
    }


def main(argv):
    if len(argv) >= 2 and argv[1] == "--check":
        doc = json.load(open(argv[2]))
        assert isinstance(doc.get("summaries"), list) and doc["summaries"], "no summaries"
        for entry in doc["summaries"]:
            for field in ("row", "value_size", "engine", "variant", "arm", "n",
                          "median_ms_per_op", "min_ms_per_op", "max_ms_per_op",
                          "load1_min", "load1_max"):
                assert field in entry, f"missing {field}"
        print(f"ok: {len(doc['summaries'])} summaries in {argv[2]}")
        return 0
    if len(argv) < 3:
        print(__doc__.strip().splitlines()[-2:], file=sys.stderr)
        return 2
    out_path, in_paths = argv[-1], argv[1:-1]
    rows = load_rows(in_paths)
    doc = summarize(rows)
    with open(out_path, "w") as fh:
        json.dump(doc, fh, indent=1, sort_keys=False)
        fh.write("\n")
    print(f"wrote {out_path}: {len(doc['summaries'])} summaries from {len(rows)} samples")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
