#!/usr/bin/env python3
"""FastAlloc-rs benchmark verdict tool (port of benchmarks/benchsuite/bench_compare.py).

Runs the bench_suite matrix (11 workloads x threads x allocators, one
allocator per process, median of N reps, checksum-guarded) plus the memory
stress benchmark, then prints a per-category verdict with the exact
multiplier for every cell and writes:

    bench_report.md            - the human verdict report
    bench_report_data.json     - chart-ready results
    results/raw.jsonl          - the raw JSONL records

Usage:
    python3 bench_compare.py [--workloads tiny,churn,...] [--threads 1,2,4]
                             [--reps 5] [--quick] [--bins BIN] [--out DIR]

Allocator modes (one per process, like the C++ tool):
    fast        - bench_suite --alloc fast
    glibc       - bench_suite --alloc std           (no preload)
    jemalloc    - bench_suite --alloc std  + LD_PRELOAD=libjemalloc.so.2
    mimalloc    - bench_suite --alloc std  + LD_PRELOAD=libmimalloc.so
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
# bench_suite lives in the workspace target dir (or beside the script).
CANDIDATE_BINS = [
    HERE.parent.parent / "target" / "release" / "bench_suite",
    HERE.parent.parent / "target" / "release" / "bench_memory",
    HERE / "bench_suite",
    HERE / "bench_memory",
]


def find_bin(name: str) -> Path:
    for cand in CANDIDATE_BINS:
        if cand.name == name and cand.exists():
            return cand
    found = shutil.which(name)
    if found:
        return Path(found)
    sys.exit(f"error: {name} not found; build it with `cargo build --release --bins`")


BENCH_SUITE = find_bin("bench_suite")
BENCH_MEMORY = find_bin("bench_memory")

# Smaller op counts for the --quick smoke preset (like the C++ tool's preset).
QUICK_OPS = {
    "tiny": 2_000_000,
    "small-mixed": 1_000_000,
    "random-1-4096": 500_000,
    "ramp": 1_000_000,
    "churn": 1_000_000,
    "cache-thrash": 500_000,
    "cross-thread": 400_000,
    "thread-churn": 200_000,
    "large": 2_000,
    "realloc-grow": 500_000,
    "overhead": 250_000,
}

ALL_WORKLOADS = [
    "tiny",
    "small-mixed",
    "random-1-4096",
    "ramp",
    "churn",
    "cache-thrash",
    "cross-thread",
    "thread-churn",
    "large",
    "realloc-grow",
    "overhead",
]

# Throughput cells compared head-to-head (the overhead workload is a memory
# accounting report, not a throughput cell).
THROUGHPUT_WORKLOADS = [w for w in ALL_WORKLOADS if w != "overhead"]


def detect_preload(name: str, env, bin_path: Path):
    """Detect an LD_PRELOAD-able allocator. Returns (label, env) or None when
    the allocator is not installed; the caller then skips the optional
    column instead of failing the whole matrix (the build of an optional
    comparison allocator is itself continue-on-error upstream)."""
    probes = {
        "jemalloc": ("libjemalloc.so.2", "libjemalloc.so"),
        "mimalloc": ("libmimalloc.so.2", "libmimalloc.so"),
    }
    if name not in probes:
        return name, env
    for so in probes[name]:
        found = shutil.which(so) or (Path("/lib/x86_64-linux-gnu") / so)
        if os.path.exists(found):
            env = dict(env)
            env["LD_PRELOAD"] = str(found)
            return name, env
    print(f"bench_compare: {name} not found on this system - skipping its "
          "column (install it or fix its build step to include it)")
    return None


def run_cell(alloc: str, workload: str, threads: int, reps: int, quick: bool,
             jsonl_path: Path, seed: int) -> dict:
    """Run one (allocator, workload, threads) cell; returns the median record."""
    env = dict(os.environ)
    label = "FastAlloc-rs" if alloc == "fast" else alloc
    if alloc != "fast":
        probed = detect_preload(alloc, env, BENCH_SUITE)
        if probed is None:
            return {}  # optional allocator missing: cell skipped
        label, env = probed
    args = [
        str(BENCH_SUITE),
        "--alloc", "fast" if alloc == "fast" else "std",
        "--label", label,
        "--workload", workload,
        "--threads", str(threads),
        "--reps", str(reps),
        "--warmup", "1",
        "--seed", str(seed),
        "--json", str(jsonl_path),
    ]
    if quick and workload in QUICK_OPS:
        args += ["--ops", str(QUICK_OPS[workload])]
    t0 = time.time()
    proc = subprocess.run(args, env=env, capture_output=True, text=True)
    dt = time.time() - t0
    if proc.returncode not in (0,):
        sys.exit(
            f"error: bench_suite failed for {label}/{workload}/T={threads}\n"
            f"{proc.stdout}\n{proc.stderr}"
        )
    # parse this cell's records from the JSONL
    records = []
    with jsonl_path.open() as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            rec = json.loads(line)
            if (
                rec.get("workload") == workload
                and rec.get("threads") == threads
                and rec.get("label") == label
            ):
                records.append(rec)
    if not records:
        sys.exit(f"error: no JSONL records for {label}/{workload}/T={threads}")
    last = records[-1]
    return {"record": last, "wall_s": dt, "reps": last["reps"]}


def median_ns_per_op(cell: dict) -> float:
    reps = cell["record"]["reps"]
    vals = [r["ns_per_op"] for r in reps]
    return statistics.median(vals)


def verdict(fast: float, other: float) -> str:
    """Exact multiplier verdict: 'FastAlloc wins by Nx' / '<name> wins by Nx' / tie."""
    if fast == other:
        return "tie"
    if fast < other:
        return f"FastAlloc wins by {other / fast:.2f}x"
    return f"std wins by {fast / other:.2f}x"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                  formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--workloads", default=",".join(ALL_WORKLOADS),
                    help="comma-separated workload list")
    ap.add_argument("--threads", default="1,2,4", help="comma-separated thread counts")
    ap.add_argument("--reps", type=int, default=5)
    ap.add_argument("--quick", action="store_true", help="smoke preset (smaller op counts)")
    ap.add_argument("--allocs", default="fast,glibc",
                    help="comma-separated allocators: fast,glibc,jemalloc,mimalloc")
    ap.add_argument("--bin", default=None, help="bench_suite binary (default: auto-detect)")
    ap.add_argument("--out", default=".", help="output directory")
    ap.add_argument("--seed", type=int, default=0x9E3779B97F4A7C15)
    args = ap.parse_args()

    global BENCH_SUITE, BENCH_MEMORY
    if args.bin:
        BENCH_SUITE = Path(args.bin)

    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    jsonl = out / "results" / "raw.jsonl"
    jsonl.parent.mkdir(parents=True, exist_ok=True)
    jsonl.write_text("")  # fresh session

    workloads = [w.strip() for w in args.workloads.split(",") if w.strip()]
    threads_list = [int(t) for t in args.threads.split(",") if t.strip()]
    allocs = [a.strip() for a in args.allocs.split(",") if a.strip()]

    print(f"bench_compare: bench_suite={BENCH_SUITE}")
    print(f"  workloads={workloads}")
    print(f"  threads={threads_list} reps={args.reps} allocs={allocs} quick={args.quick}")
    print()

    # ---- run the matrix ----
    cells = {}  # (alloc, workload, threads) -> cell
    for alloc in allocs:
        for workload in workloads:
            for threads in threads_list:
                key = (alloc, workload, threads)
                label = "FastAlloc-rs" if alloc == "fast" else alloc
                print(f"  running {label} / {workload} / T={threads} ...", flush=True)
                cells[key] = run_cell(alloc, workload, threads, args.reps, args.quick,
                                      jsonl, args.seed)

    # ---- verdicts ----
    lines = []
    data = {"cells": {}, "memory": {}, "generated": time.strftime("%Y-%m-%d %H:%M:%S")}
    lines.append("# FastAlloc-rs benchmark report\n")
    lines.append(
        f"_generated {data['generated']} | reps={args.reps} | quick={args.quick} "
        f"| workloads: {', '.join(workloads)}_\n"
    )

    other_allocs = [a for a in allocs if a != "fast"]
    lines.append("\n## Throughput verdicts (median ns/op; lower is better)\n")
    win = tie = lose = 0
    for workload in workloads:
        if workload not in THROUGHPUT_WORKLOADS:
            continue
        lines.append(f"\n### {workload}\n")
        lines.append("| threads | FastAlloc | " + " | ".join(other_allocs) + " | verdict vs glibc |")
        lines.append("|---|---|---|" + "---|" * max(len(other_allocs) - 1, 0))
        for threads in threads_list:
            fast = cells.get(("fast", workload, threads))
            if not fast:
                continue
            fast_ns = median_ns_per_op(fast)
            row = [f"{threads}", f"{fast_ns:.2f}"]
            for other in other_allocs:
                oc = cells.get((other, workload, threads))
                row.append(f"{median_ns_per_op(oc):.2f}" if oc else "n/a")
                if other == "glibc" and oc:
                    v = verdict(fast_ns, median_ns_per_op(oc))
                    row.append(v)
                    if v.startswith("FastAlloc"):
                        win += 1
                    elif v == "tie":
                        tie += 1
                    else:
                        lose += 1
            lines.append("| " + " | ".join(row) + " |")
            data["cells"][f"{workload}/T={threads}"] = {
                "fast_ns_per_op": fast_ns,
                **{
                    a: median_ns_per_op(cells[(a, workload, threads)])
                    for a in other_allocs
                    if cells.get((a, workload, threads))
                },
            }
    lines.append(
        f"\n**Throughput summary: FastAlloc wins {win} cells, ties {tie}, loses {lose} "
        f"vs glibc.**\n"
    )

    # ---- latency percentiles (single thread) ----
    lines.append("\n## Latency percentiles (T=1, ns/op)\n")
    lines.append("| workload | p50 | p99 | p99.9 |")
    lines.append("|---|---|---|---|")
    for workload in workloads:
        c = cells.get(("fast", workload, 1))
        if not c:
            continue
        reps = c["record"]["reps"]
        p50 = statistics.median([r["p50"] for r in reps if r["p50"] > 0] or [0])
        p99 = statistics.median([r["p99"] for r in reps if r["p99"] > 0] or [0])
        p999 = statistics.median([r["p999"] for r in reps if r["p999"] > 0] or [0])
        if p50 > 0:
            lines.append(f"| {workload} | {p50:.2f} | {p99:.2f} | {p999:.2f} |")
            data["cells"][f"{workload}/T=1"].update(
                {"p50": p50, "p99": p99, "p999": p999}
            )

    # ---- memory accounting ----
    lines.append("\n## Memory accounting (overhead workload)\n")
    for threads in threads_list:
        c = cells.get(("fast", "overhead", threads))
        if not c:
            continue
        rec = c["record"]["reps"][-1]
        lines.append(f"\nFastAlloc T={threads}: {rec['note']}\n")
        data["memory"][f"fast/T={threads}"] = rec
    for other in other_allocs:
        c = cells.get((other, "overhead", threads_list[0]))
        if c:
            rec = c["record"]["reps"][-1]
            lines.append(f"\n{other} T={threads_list[0]}: {rec['note']}\n")
            data["memory"][f"{other}"] = rec

    # ---- memory stress benchmark ----
    lines.append("\n## Memory stress (bench_memory)\n")
    for alloc in ("fast", "glibc"):
        mode = "fast" if alloc == "fast" else "std"
        proc = subprocess.run(
            [str(BENCH_MEMORY), "--threads", "4", "--allocs", "20000",
             "--size", "4096", "--cycles", "2", "--alloc", mode],
            capture_output=True, text=True,
        )
        tail = proc.stdout.strip().splitlines()[-1] if proc.stdout.strip() else "(failed)"
        lines.append(f"- **{alloc}**: `{tail}`\n")
        data["memory"][f"stress/{alloc}"] = tail

    # ---- write outputs ----
    report = out / "bench_report.md"
    report.write_text("\n".join(lines) + "\n")
    with (out / "bench_report_data.json").open("w") as f:
        json.dump(data, f, indent=2)

    print("\n".join(lines))
    print(f"\nwrote {report}, {out / 'bench_report_data.json'}, {jsonl}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
