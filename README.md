<div align="center">
  <h1>FastAlloc-rs</h1>
  <p><b>A High-Performance, Thread-Safe Memory Allocator — a faithful Rust port of FastAlloc</b></p>

  [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
  [![Rust](https://img.shields.io/badge/Rust-1.82%2B-orange.svg)]()
  [![Platform: Windows | Linux](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux-lightgray.svg)]()
</div>

<br>

**FastAlloc-rs** is a Rust port of the C++ [FastAlloc](https://github.com/Komal-ai417/FastAlloc)
allocator — an ultra-low-latency, drop-in replacement for standard `malloc`
and `free`. Every algorithm, constant and data structure of the original is
ported file-by-file; only the language changes. It ships with the C-style
API **and** a Rust `GlobalAlloc` implementation (the equivalent of the C++
global `new`/`delete` override), a test suite of **209 cases in release
builds / 148 under `debug-mode`** (the port of the C++ GTest suite), the
full benchmark port (micro suites, memory stress, the audit benchmark,
the cross-allocator bench_suite and its Python verdict tool), and a fuzz
harness.

---

## Key Features & Architecture (identical to the C++ original)

- **Wait-Free Fast Path:** thread-local per-size-class caches let the vast
  majority of allocations and frees bypass locks completely.
- **Adaptive Slab Sizing:** 512 size classes (16 B .. 8 KB, 16-byte steps),
  slabs scale 64 KB → 2 MB by class.
- **Lock-Free Memory Handoff:** cross-thread frees go through isolated,
  lock-free MPSC pending-return queues (`compare_exchange_weak`), one per
  (arena, class) stripe — 16 arenas.
- **Aggressive Memory Unmapping:** empty slabs return to the OS through a
  page-span cache with capped retention (2 MB per bin / 64 MB global,
  tunable via `FASTALLOC_PAGE_CACHE_MB`); `fast_alloc_purge()` drops it all.
- **Exponential Spinlock Backoff** with hardware pause hints
  (`core::hint::spin_loop`).
- **Memory-Safety Instrumentation (cargo feature `debug-mode`):** front
  canaries, rear red zones, freed-block poisoning (use-after-free
  detection), slab/large-header magic validation, an exact allocation
  registry with double-free/invalid-free/leak detection, statistics API and
  level-gated logging — all compiled out of release builds.
- **Deterministic OOM Behaviour:** allocation failure returns null cleanly
  and sets `errno = ENOMEM` (POSIX); the allocator stays usable.
- **Aligned Allocation:** `fast_aligned_alloc` for alignments up to 4096 B;
  `fast_realloc` preserves them.
- **In-Place Large Realloc:** large blocks grow via `mremap` (Linux) and
  shrink by releasing/decommitting tail pages.
- **Windows + Linux:** the reservation-registry `VirtualAlloc` path
  (Windows) and the mmap/madvise span-pool path (Linux), plus the
  `winva-emulation` feature that runs the Windows code path on Linux for
  testing.

```mermaid
flowchart TD
    User[Thread Allocations] -->|Wait-Free| TLS[Native TLS Cache]
    User -->|Size > 8KB| OS

    subgraph FastAlloc Core
        TLS -->|Batch Fetch & Evict| GH{Global Heap\n16 Arenas}
        GH -.->|Lock-Free Handoff| TLS

        GH <-->|Small Classes| S1[Slab 64KB - 256 blocks]
        GH <-->|Medium Classes| S2[Slab 128KB - 128 blocks]
        GH <-->|Large Classes| S3[Slab 128KB - 32 blocks]
    end

    S1 <-->|Map / Unmap| OS[OS Virtual Memory]
    S2 <-->|Map / Unmap| OS
    S3 <-->|Map / Unmap| OS
```

## Quick Start

```bash
git clone https://github.com/Komal-ai417/FastAlloc-rs.git
cd FastAlloc-rs
cargo build --release

# run the full suite (validate + audit + probes + file-access: 209 cases
# in the default release configuration)
cargo test --release

# run the instrumentation suite (148 debug-mode cases: canaries, poisoning,
# registry death tests via the violation-handler hook)
cargo test --release --features debug-mode
```

## Usage — the two APIs

**C-style functions** (mirror of the C++ `FastAlloc::` namespace):

```rust,ignore
use fastalloc::{fast_malloc, fast_free};

unsafe {
    let my_data = fast_malloc(128);
    // ... use the memory ...
    fast_free(my_data);
}
```

**Rust `GlobalAlloc`** (the `FAST_ALLOC_OVERRIDE_NEW` equivalent — routes
every `Box`/`Vec`/`String` through FastAlloc):

```rust,ignore
#[global_allocator]
static ALLOC: fastalloc::FastAlloc = fastalloc::FastAlloc;
```

The full API mirrors the C++ one: `fast_malloc`, `fast_free`,
`fast_free_sized`, `fast_calloc`, `fast_realloc`, `fast_aligned_alloc`,
`fast_alloc_stats`, `fast_alloc_dump_leaks`, `fast_alloc_purge`,
`fast_alloc_purge_thread_cache`, `fast_alloc_audit_pointers`,
`fast_alloc_log_set_level` — with identical zero-size semantics, OOM
behaviour, alignment guarantees and the documented `[fastalloc-invariant]`
rejection policy for foreign pointers (dropped safely in every build;
fatal under `debug-mode`).

## Feature flags

| Cargo feature | C++ equivalent |
|-----------------------|--------------------------|
| `debug-mode` (implies `logging`) | `FASTALLOC_DEBUG` |
| `logging` | `FASTALLOC_LOGGING` |
| `winva-emulation` (Linux test tool) | `FASTALLOC_WINVA_EMULATION` |

## Command reference

Everything runs from the repo root. Rust 1.82+.

### Build

```bash
cargo build --release                         # library + every binary
cargo build --release --features debug-mode   # instrumentation build
cargo build --release --examples              # examples/smoke.rs
```

### Test — the full verification matrix (what CI runs)

```bash
cargo test --release                               # 209 cases: validate + audit + probes + file-access
cargo test --release --features debug-mode         # 148 cases: canaries/poison/registry death tests (audit tier excluded)
cargo test --release --features logging            # 209 cases
cargo test --release --features winva-emulation    # 209 cases (Linux: Windows VA registry on mmap)
cargo test                                         # dev profile (unoptimized, overflow checks on)
cargo test --release --test test_api               # any single suite (see tests/test_*.rs)
```

### Probe programs (the `scripts/probe_*.cpp` ports; also driven by `tests/test_probes.rs`, including the `FASTALLOC_PAGE_CACHE_MB` arg variants)

```bash
for p in aligned boundary calloc env_overflow realloc_overflow remaining sibling_sizes split_cap stats stats4; do
  cargo run --release --bin probe_$p   # prints PROBE-DONE (exit 0) or PROBE-FAILED (exit 2)
done
cargo run --release --bin file_access_probe    # the --wrap=fopen/open/openat file-access probe
```

### Benchmarks

```bash
# cross-allocator workload suite (tag-verified on every free; rc=42 on any
# checksum mismatch)
cargo run --release --bin bench_suite -- --alloc fast --label FastAlloc \
    --workload churn --threads 4 --ops 30000 --reps 1
#   --alloc std|fast  --workload NAME  --threads N  --ops N  --reps R
#   --warmup N  --seed S  --json FILE
#   workloads: tiny small-mixed random-1-4096 ramp churn cache-thrash
#              cross-thread thread-churn large realloc-grow overhead

# the 8 gbench families of bench_extended.cpp, std vs fast
cargo run --release --bin bench_extended -- --target-ms 120
#   families: malloc-only free-only random-size scoped-alloc large-alloc
#             realloc calloc heavy-contention

# latency percentiles (warm/cold), throughput scaling, realistic workloads
cargo run --release --bin bench_audit -- --alloc fast --reps 20

# MallocFree micro suite (bench_main.cpp), std vs fast
cargo run --release --bin bench_micro

# memory stress: alloc storms with time + peak RSS
cargo run --release --bin bench_memory -- --threads 4 --allocs 20000 --size 4096 [--alloc fast|std]

# one-command cross-allocator verdict tool (drives bench_suite + bench_memory;
# writes bench_report.md, bench_report_data.json, results/raw.jsonl)
python3 benchmarks/benchsuite/bench_compare.py --reps 5 --threads 1,2,4 \
        [--allocs fast,glibc,jemalloc,mimalloc] [--quick] [--out DIR]

# summarize raw JSONL records (per-cell tables vs a baseline)
python3 benchmarks/benchsuite/analyze.py benchmarks/results/raw.jsonl --baseline fast
```

jemalloc/mimalloc columns require the preload library to be findable
(`libjemalloc.so.2` / `libmimalloc.so.2` on the loader path).

### Fuzzing

```bash
cargo run --release --bin fuzz_standalone -- --seconds 60 [--iters N] [--seed S]
cargo run --release --features debug-mode --bin fuzz_standalone -- --iters 50 --seconds 60
cargo +nightly fuzz run fuzz_ops -- -max_total_time=60   # the cargo-fuzz target
```

### Lint / format

```bash
cargo fmt --all -- --check        # verify formatting
cargo fmt --all                   # apply formatting

# clippy across the four feature configurations (zero warnings each)
cargo clippy --release --all-targets -- -D warnings
cargo clippy --release --all-targets --features debug-mode -- -D warnings
cargo clippy --release --all-targets --features logging -- -D warnings
cargo clippy --release --all-targets --features winva-emulation -- -D warnings
```

### Environment variables

| Variable | Meaning |
| :--- | :--- |
| `FASTALLOC_PAGE_CACHE_MB` | global page-span cache cap in MB (default 64; per-bin cap stays 2 MB) |
| `FASTALLOC_LOG_LEVEL` | log verbosity under the `logging`/`debug-mode` features |
| `FASTALLOC_DEBUG` / `FASTALLOC_LOGGING` | the C++ build-mode switches become the cargo features `debug-mode` / `logging` |

### Example

```bash
cargo run --release --example smoke   # small/large allocs + cross-thread frees
```

## Module map (C++ → Rust)

| C++ | Rust |
|----------------------|--------------------|
| `src/fast_alloc_config.h` | `src/config.rs` |
| `src/os_memory.{h,cpp}`   | `src/os_memory.rs` |
| `src/slab.{h,cpp}`        | `src/slab.rs` |
| `src/page_cache_limit.h` | `src/page_cache_limit.rs` |
| `src/debug_aid.{h,cpp}`   | `src/debug_aid.rs` |
| `src/global_heap.{h,cpp}` | `src/global_heap.rs` |
| `src/tls_cache.{h,cpp}`   | `src/tls_cache.rs` |
| `src/fast_alloc.cpp`      | `src/fast_alloc.rs` |
| `include/fast_alloc.h`   | `src/lib.rs` (public API) |
| `FAST_ALLOC_OVERRIDE_NEW`| `src/global_alloc.rs` (GlobalAlloc) |
| `tests/test_*.cpp`        | `tests/test_*.rs` |
| `benchmarks/bench_main.cpp` (gbench `fast_alloc_bench`) | `src/bin/bench_micro.rs` |
| `benchmarks/bench_extended.cpp` (gbench `fast_alloc_bench_extended`) | `src/bin/bench_extended.rs` |
| `benchmarks/bench_audit.cpp` (`fast_alloc_bench_audit`, both build variants) | `src/bin/bench_audit.rs` |
| `benchmarks/benchsuite/bench_suite.cpp` | `src/bin/bench_suite.rs` |
| `benchmarks/bench_memory.cpp`           | `src/bin/bench_memory.rs` |
| `fuzz/fuzz_core.h` + drivers            | `fuzz/fuzz_core.rs` + `src/bin/fuzz_standalone.rs` + `fuzz/fuzz_targets/fuzz_ops.rs` |

See [docs/PORTING_NOTES.md](docs/PORTING_NOTES.md) for the deliberate
language-level deviations (TLS key management, `errno`, backtraces, …) and
their rationale.

## Test suites (1:1 with the C++ repo)

Every one of the 197 C++ GTest cases has a Rust counterpart — the full
case-by-case mapping lives in [docs/TEST_PARITY.md](docs/TEST_PARITY.md).

| Suite | C++ original | Rust port | Cases |
| :--- | :--- | :--- | :--- |
| Validate | `tests/test_*.cpp` (12 files) | `tests/test_*.rs` (12 files; `test_override_new.cpp` → `test_global_allocator.rs` with `#[global_allocator]`) | 122 |
| Audit — functional | `tests/audit/test_audit_functional.cpp` | `tests/test_audit_functional.rs` | 15 |
| Audit — property (shadow model, mt19937) | `tests/audit/test_audit_property.cpp` | `tests/test_audit_property.rs` | 6 |
| Audit — differential vs libc + misuse guards | `tests/audit/test_audit_differential.cpp` | `tests/test_audit_differential.rs` | 31 |
| Audit — concurrency | `tests/audit/test_audit_concurrency.cpp` | `tests/test_audit_concurrency.rs` | 11 |
| Audit — slab/OOM/fragmentation | `tests/audit/test_audit_slab_oom_frag.cpp` | `tests/test_audit_slab_oom_frag.rs` | 11 |
| Probes (standalone, incl. env-tunable arg variants) | `scripts/probe_*.cpp` (10 programs, 16 ctest entries) | `src/bin/probe_*.rs` + `tests/test_probes.rs` | 10 |
| File-access (`--wrap=fopen/open/openat`) | `tests/test_file_access.cpp` | `src/bin/file_access_probe.rs` + `tests/test_file_access.rs` (build.rs links the wrap) | 1 |
| Fuzz smoke | `fuzz/fuzz_standalone.cpp` campaign | `fuzz_standalone` + cargo-fuzz target | — |

The audit suite is excluded under `--features debug-mode`, exactly like the
C++ ctest registration under `FASTALLOC_DEBUG` (its heavy tiers are
calibrated for release semantics). The probe programs and the file-access
probe run in every configuration.

## Verification Matrix

| Configuration | Tests | Status |
| :--- | :--- | :--- |
| Linux Release (`--release`) | 209 | all pass |
| Linux Debug instrumentation (`--features debug-mode`) | 148 (incl. canary/poison/registry death tests; audit tier excluded) | all pass |
| Linux `logging` feature | 209 | all pass |
| Linux `winva-emulation` (Windows VA registry on mmap) | 209 | all pass |
| Dev profile (unoptimized, overflow checks on) | 209 | all pass |
| AddressSanitizer (nightly, `-Zsanitizer=address`, leaks on) | suite subset + differential + probes | clean |
| ThreadSanitizer (nightly, `-Zsanitizer=thread`) | concurrency + audit-concurrency suites | clean |
| `#[global_allocator]` override binary (Box/Vec/String/over-aligned/channels) | 10 | all pass |
| Fuzz harness (`fuzz_standalone`, 2.7M+ ops/seed, release + debug-mode) | — | clean |
| Benchmark checksums (11 workloads x threads x allocators, tag-verified) | — | zero failures |

CI runs on every push: build + test on ubuntu-latest and windows-latest
across the four feature configurations, the dev profile on both OSes,
ASan + TSan sanitizer jobs (the Rust analog of the C++ sanitizers matrix,
with leaks on), the fuzzing job (standalone release + debug-semantics
campaigns plus a libFuzzer campaign over `fuzz_ops`), the full benchmarks
job (bench_micro, bench_extended, bench_audit fast+std, bench_memory
threads x sizes x std+fast, bench_suite every workload x std+fast x
threads 1/2/4 — checksum-gated, crash-retried, corruption-indicator
gated, logs uploaded), and — on pushes to main and manual dispatch — the
cross-allocator benchmark matrix (glibc + jemalloc + mimalloc + FastAlloc
via the verdict tool). See `.github/workflows/ci.yml`.

## License

MIT — see [LICENSE](LICENSE). Derived from the C++
[FastAlloc](https://github.com/Komal-ai417/FastAlloc) project by Karyampudi
Komal.
