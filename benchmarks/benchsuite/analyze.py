#!/usr/bin/env python3
"""FastAlloc-rs benchmark analyzer (port of benchmarks/benchsuite/analyze.py).

Reads the raw JSONL written by bench_suite (directly or via bench_compare)
and prints per-workload medians, throughput multipliers and the memory
accounting tables.

Usage:
    python3 analyze.py results/raw.jsonl [--baseline fast|glibc|...]
"""

import argparse
import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path


def load(path: Path):
    cells = defaultdict(list)
    with path.open() as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            rec = json.loads(line)
            cells[(rec["label"], rec["workload"], rec["threads"])].append(rec)
    return cells


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("jsonl", type=Path, help="raw JSONL from bench_suite")
    ap.add_argument("--baseline", default="fast",
                    help="the baseline label for multipliers (default: fast)")
    args = ap.parse_args()

    cells = load(args.jsonl)
    if not cells:
        sys.exit("no records found")

    labels = sorted({k[0] for k in cells})
    workloads = sorted({k[1] for k in cells})
    threads = sorted({k[2] for k in cells})
    print(f"records: {sum(len(v) for v in cells.values())}  "
          f"labels: {labels}  threads: {threads}\n")

    # The multiplier column is baseline vs the fastest non-baseline
    # allocator in the same cell (best-other / baseline: >1 means the
    # baseline is that many times faster than the best other).
    print(f"{'workload':<14} {'T':>2} " + " ".join(f"{l:>14}" for l in labels)
          + "   mult (best-other/baseline)")
    print("-" * (20 + 16 * len(labels)))
    for w in workloads:
        for t in threads:
            row = []
            base = None
            others = []
            for l in labels:
                recs = cells.get((l, w, t))
                if recs:
                    med = statistics.median(r["ns_per_op"] for r in recs[-1]["reps"])
                    row.append(f"{med:>14.2f}")
                    if l == args.baseline:
                        base = med
                    else:
                        others.append(med)
                else:
                    row.append(f"{'n/a':>14}")
            mult = f"{min(others) / base:.2f}x" if base and others else ""
            print(f"{w:<14} {t:>2} " + " ".join(row) + f"   {mult}")

    # memory accounting (overhead workload notes)
    print("\nMemory accounting (overhead workload):")
    for (l, w, t), recs in sorted(cells.items()):
        if w != "overhead":
            continue
        rep = recs[-1]["reps"][-1]
        print(f"  {l:<10} T={t}: {rep.get('note', '')}")

    # checksum integrity
    bad = [(k, r) for k, v in cells.items() for r in v if not r.get("checksum_ok", True)]
    if bad:
        print(f"\nWARNING: {len(bad)} cells with checksum failures!")
        return 1
    print("\nall checksums OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
