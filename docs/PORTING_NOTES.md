# FastAlloc-rs Porting Notes

This document records the deliberate deviations between the Rust port and
the C++ original, and why each one exists. Everything not listed here is a
line-by-line port: the same size classes (512, 16-byte steps), the same
cache limits, the same 16 arenas, the same slab geometries, the same
page-cache caps and admission protocol, the same MPSC pending-queue
protocol, the same state-stamp scheme, the same debug instrumentation.

## TLS management (`src/tls_cache.rs`)

- **C++:** `__thread TLSCache* fast_path_cache` for the fast path, plus a
  `pthread_key_t` (POSIX) / `FlsAlloc` slot (Windows) whose destructor
  flushes the cache at thread exit.
- **Rust:** the fast path is a const-initialized `thread_local!` `Cell`
  (direct TLS access, no destructor registration, no allocation); the
  authoritative registration is a `pthread_key_create` key (POSIX) / FLS
  slot (Windows) with the same destructor, exactly as the original. The
  key is created once via a `OnceLock`, mirroring the C++'s
  function-local `static bool key_init` guard.
- The `TlsCache` object itself lives in page-rounded `mmap`/`VirtualAlloc`
  storage and is initialized field-by-field through raw pointers (the
  equivalent of the C++ placement new), never through the Rust allocator.

## errno (`src/fast_alloc.rs`)

- **C++:** `errno = ENOMEM` / `errno = EINVAL` (POSIX), `_set_errno`
  equivalent on Windows.
- **Rust:** `set_errno()` writes `*libc::__errno_location()` on POSIX and
  calls the MSVCRT `_set_errno` FFI on Windows. The function signatures
  otherwise return null exactly like the C++ API (a Rust-idiomatic
  `Result`-based wrapper is intentionally NOT provided: the port mirrors
  the C API contract).

## Violation reporting (`src/debug_aid.rs`)

- `FAST_RETURN_ADDRESS` (`__builtin_return_address(0)`): Rust has no stable
  portable intrinsic for the caller's return address, so the report's
  `caller` line shows null. The `std::backtrace::Backtrace` captured by
  the default violation handler carries strictly more information than
  the C++ `backtrace_symbols_fd` output, so no diagnostic value is lost.
- The C++ GTest *death tests* (forked children) are ported as
  in-process tests that install the violation handler (the public
  `SetViolationHandler` seam) and unwind out of the violation site with
  `catch_unwind`; the handler contract ("terminate or unwind") is the
  same one the C++ tests rely on.
- `reset_for_testing`, `live_count` and `live_bytes` of the debug registry
  look at the calling thread's records only; `live_count_all_threads` and
  `live_bytes_all_threads` cover every thread (a statistics snapshot uses
  those). The C++ suite resets one process-wide registry between its
  sequential tests; the Rust harness runs its tests in parallel, each on
  its own worker thread, and a process-wide reset or lookup there erases or
  mixes the records of other tests, so that a live block reads as freed.

## Page record (`src/config.rs`)

- The free and realloc entry guards use `is_recorded_user_ptr` instead of
  the C++ range check alone (`is_plausible_user_ptr`, kept and exported).
  The range `[floor, ceiling)` also covers whatever lies between two of the
  allocator's mappings (thread stacks, libraries, the C library's heap), and
  on Linux the kernel places new mappings below the existing ones, so a
  worker thread's stack regularly falls inside it. A stack address then
  passed the range check and the guard read a block header through it,
  which AddressSanitizer reports as a stack-buffer-underflow.
- The port keeps a record of the pages the allocator holds: a two-level
  bitmap with one bit per 4 KiB page, fed by `note_heap_mapping` and, for
  memory that goes back to the operating system, by
  `forget_heap_mapping` (called before the release). A pointer is the
  allocator's only if it and its header lie in recorded pages. Regions the
  record cannot cover fall back to the range check.

## Atomics and locks

- `std::atomic_flag` spinlocks → `core::sync::atomic::AtomicBool` with the
  same acquire/release protocol and the same exponential backoff
  (64 spins with `pause`/`yield` hints; `core::hint::spin_loop` is the
  `FAST_CPU_PAUSE` port).
- `FAST_CPU_PAUSE` on aarch64 (`asm volatile("yield")`) → `core::hint::
  spin_loop()`, which the compiler maps to the right instruction per
  architecture.
- `__builtin_prefetch(curr, 0, 1)` → a small inline-asm helper
  (`prefetcht0` on x86, `prfm pldl1strm` on aarch64, a no-op elsewhere).

## Windows support (`src/os_memory.rs`)

- The reservation registry is ported in full (per-span `MEM_DECOMMIT`,
  whole-reservation `MEM_RELEASE` when the last live span goes, recommit of
  the first page as a zero page, `MAP_FIXED_NOREPLACE` emulation). The
  `std::map` with the C-library allocator becomes a malloc-backed sorted
  vector (`libc::malloc`/`realloc`), preserving the "never allocate
  through FastAlloc itself" re-entrancy contract.
- The Windows/FLS FFI is declared directly (no `windows-sys` dependency).
  The Windows path is written and compile-gated but, like the C++
  project's MinGW row in its verification matrix, it is exercised by CI on
  `windows-latest` rather than locally on Linux (the `winva-emulation`
  feature covers the semantics on Linux).

## Statistics

- The counters, the TLS batching (256-op flush), the peak ratcheting with
  the 2^63 sanity ceiling and the no-clamp subtract are all identical.
  The public `FastAllocStats` struct has the same fields, renamed to Rust
  snake_case.
- A batch is published, and a snapshot reads the counters, under one
  publication lock: a batch is several counter updates, and a parallel
  reader must not see its allocations without its frees.
- The part of a batch that a thread cache has not published yet is mirrored
  on every operation into a per-cache pending slot (relaxed stores to a
  cache line only the owning thread writes) and is added to every snapshot.
  In the C++ suite a test that ends with frees has its destructor flush the
  residue before the next test starts; the Rust harness runs each test on
  its own worker thread, and that worker's exit flush can land after the
  next test's `fast_alloc_stats()` calls. The mirror keeps the exact-delta
  assertions of `test_stats_balance.rs` true without a read-modify-write on
  the allocation path.

## Tests

- The C++ GTest suite runs its tests sequentially in one process; the Rust
  harness runs them in parallel. Process-global state (the OOM countdown,
  the stats counters, the violation handler, the page cache) is protected
  accordingly: the OOM-injection tests and the stats-balance tests
  serialize through a mutex inside the binary, exact-delta assertions that
  other tests' thread-exit flushes can perturb are asserted with the
  same exactness under that lock, and cross-binary assertions use
  monotone (>=) forms where the C++ used == (each such spot carries a
  comment). The tests that need a fresh process (the
  `FASTALLOC_PAGE_CACHE_MB` tunables) re-execute themselves as child
  processes with the environment variable set, like the C++ fresh-process
  tests.
- The death tests abort by design in `debug-mode`; the Rust port runs them
  under `#[cfg(feature = "debug-mode")]` with the violation handler. The two
  death cases whose abort unwinds through a mid-walk allocator structure
  (`StaleWriteIntoSlabFreeListIsDetected`, which leaves a corrupted slab
  free list behind, and `BlockNamingAnotherSlabIsRejectedAtFlush`, which
  fires inside the pending-queue drain) instead re-execute this same test
  binary in a child process (`FASTALLOC_TEST_DEATH_CHILD` + `--exact`):
  the child runs the corruption body without any handler, the default
  violation handler aborts it, and the parent asserts on the child's exit
  status and stderr marker — the faithful equivalent of the C++
  `EXPECT_DEATH` forks, which also never return state to the parent.
  `AlignedReallocShrinkUpdatesRegistry` uses the same child pattern for a
  different reason: its exact live-bytes deltas need a process where no
  other test allocates (the C++ asserts them under gtest's serial run).
- The C++ `OomTest.SmallAllocationFailsCleanly` relies on state from
  earlier suites of its single gtest binary (a warm partial slab for the
  1237-byte class; verified against a cold C++ binary, where the first
  arm-and-drain loop yields zero successes). The Rust test binary runs it
  cold, so the port warms the class explicitly before arming the countdown
  — same preconditions, same assertions.
- `OomTest.RefusedAllocationReportsErrno` / `ReallocFailureReportsErrno...`
  are unix-only in the port (errno via `libc::__errno_location`); the
  Windows side of the library reports through `_set_errno`, which the
  Windows CI build exercises through the same library paths.
- The C++ `LogGetLevel` is surfaced as `fast_alloc_log_get_level()` so the
  `LogLevelSetGet` / `LogLevelNoopInRelease` pair ports directly
  (`#[cfg(feature = "logging")]` / its complement).
- The audit suite (functional / property / differential / concurrency /
  slab-OOM-fragmentation) is ported file-for-file, including a bit-exact
  mt19937 so the property and differential streams exercise the same op
  sequences as the C++ originals. Like the C++ ctest registration it is
  excluded under the debug registry (`#![cfg(not(feature = "debug-mode"))]`
  at file level): its heavy tiers are calibrated for release semantics,
  and the debug-registry reaction to the same misuse probes is covered by
  the validate suite's death tests instead.
- The audit files serialize their cases through a per-binary lock that
  also flushes the current thread's batched TLS counters on acquire and
  release. The C++ runs every case on the main gtest thread where each
  case's own `fast_alloc_stats()` calls keep the accumulator flushed; the
  Rust harness runs each `#[test]` on its own worker thread, and a retired
  worker's TLS destructor would otherwise flush its residue into the
  global counters at an arbitrary later moment — inside another case's
  measured window. The flush-on-lock/drop restores the sequential
  semantics the exact-delta assertions are written for. Where a case in
  the C++ relies on process state built by earlier cases in gtest's fixed
  order (e.g. `EmptySlabReturnedToOs`'s "no span ever returned in this
  process"), the Rust case re-establishes that state itself in a balanced
  prologue, since the harness shuffles case order.
- The C++ `sanitizer_defaults.cpp` weak-symbol hooks (ASan/TSan/LSan
  `allocator_may_return_null=1` defaults for the overflow probes) have no
  stable-Rust equivalent; the sanitizer CI job sets the same options
  through `ASAN_OPTIONS`/`TSAN_OPTIONS` (the C++ file itself documents
  env > defaults precedence).
- The differential test's libc overflow probes (`calloc(SIZE_MAX, 3)`,
  `realloc(p, 0)`) go through `#[inline(never)]` wrappers: the request
  sizes are formally UB by the C standard, and rustc/LLVM exploits that to
  constant-fold the call away (the assert then reads a fabricated value —
  verified with an LD_PRELOAD interposer that the bare call never
  executes). The C++ original forces the real call through gtest and
  suppresses `-Walloc-size-larger-than` around the same probe; the
  barrier is the Rust equivalent of that measurement.
- The `--wrap=fopen/open/openat` file-access probe links the same way as
  the C++ CMake target (a `build.rs` emits `-Wl,--wrap=...` for that one
  bin on Linux). Two deliberate deviations: variadic `open`/`openat`
  wrappers are not expressible on stable Rust (`c_variadic` is
  nightly-only), so the wrappers take a fixed mode parameter the SysV ABI
  passes in a register anyway; and the gtest cases become a parent mode
  that re-execs itself per case and checks the exit status, exactly like
  the C++ self-exec pattern.
- The ten probe programs (`scripts/probe_*.cpp`) become `src/bin/probe_*.rs`
  with the same stdout contracts (`PROBE-DONE`/`PROBE-FAILED`, exit 0/2);
  `tests/test_probes.rs` registers the same arg variants CMakeLists.txt
  registers (the four rejected `FASTALLOC_PAGE_CACHE_MB` values and the
  4 MB / 256 MB split-cap runs).

## Benchmarks and fuzzing

- `bench_suite` is a full port: identical workload shapes, identical
  xorshift RNG and size distributions, identical tag/verify protocol,
  identical JSONL field names, identical CLI, identical exit code 42 on
  checksum failure. Google Benchmark is not a Rust dependency, so the
  gbench micro suites become dependency-free timing harnesses with
  median-of-5 calibrated runs (`--target-ms`, the gbench
  `--benchmark_min_time` analogue):
  * `bench_main.cpp` (`fast_alloc_bench`) → `bench_micro` (BM_MallocFree,
    sizes 8..8192 x threads {1,4,8}, store-time plausibility guard);
  * `bench_extended.cpp` (`fast_alloc_bench_extended`) → `bench_extended`
    (all 8 families: malloc-only, free-only, random-size, scoped-alloc,
    large-alloc, realloc, calloc, heavy-contention). gbench's
    PauseTiming/ResumeTiming becomes per-thread timed-segment
    accumulation (the reported time is the slowest thread's busy time);
    BM_RandomSize's `std::mt19937(42+tid)` + libstdc++
    `uniform_int_distribution(1,4096)` are ported bit-for-bit (the same
    mt19937 as tests/common/mod.rs; the distribution stream is
    stdlib-defined, so the libstdc++ algorithm — the platform the C++ CI
    runs on — is the reference);
  * `bench_audit.cpp` (`fast_alloc_bench_audit`) → `bench_audit`. The C++
    binary's two build variants (default and `-DUSE_GLIBC`) become the
    `--alloc fast|std` flag; its fixed 20-rep schedule becomes
    `--reps N` (default 20, the C++ value); the latency clock is a
    monotonic `Instant` (the C++ steady_clock). The glibc variant's
    aligned allocation uses `libc::aligned_alloc` on Unix; MSVC has no
    C11 `aligned_alloc`, so `--alloc std` on Windows goes through the
    Rust system allocator with a provenance-matched free.
- The `fuzz_core` op interpreter keeps the same shape (byte-stream ops, a
  pointer ledger, tag verification) with one semantic difference the C++
  API itself documents: a stale-pointer free after the block has been
  re-handed-out is a program use-after-free the allocator does not
  (and cannot) detect, so the harness never frees stale pointers that
  old; the double-free op instead frees twice *immediately* (same
  thread), which the allocator must reject safely in every build, and
  the debug-mode double-free abort (fatal by design) is verified by the
  test suite instead.

## Sized structure checks

`static_assert(sizeof(FreeBlock) == 24)` etc. become `const _: () =
assert!(core::mem::size_of::<FreeBlock>() == 24);` — the same layout
contracts, enforced at compile time (LP64).

## Public re-exports

The C++ `namespace FastAlloc` becomes the crate root; the internal
headers' test-visible surfaces are exposed through the `testing`,
`plausibility`, `classes`, `instrumentation` and `slab_testing` modules,
mirroring `tests/test_hooks.h`, `tests/test_slab_helpers.h` and the public
parts of `debug_aid.h`.
