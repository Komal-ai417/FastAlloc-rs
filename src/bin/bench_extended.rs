//! Port of `benchmarks/bench_extended.cpp` (the second Google-Benchmark
//! micro suite) to the dependency-free timing harness style of
//! `bench_micro`: gbench's adaptive minimum-time loop becomes calibrated
//! iteration counts with a median-of-5 report, and gbench's
//! PauseTiming/ResumeTiming becomes per-thread timed-segment accumulation
//! (the reported time is the slowest thread's busy time — gbench's
//! "excluded only while all threads are paused" semantics).
//!
//! Families (registration order of the C++ original):
//!   BM_MallocOnly       batch=64 mallocs timed, frees untimed
//!   BM_FreeOnly         batch=500: allocs untimed, frees timed
//!   BM_RandomSize       batch=500, mt19937(42+thread) sizes 1..4096,
//!                       whole alloc+free loop timed
//!   BM_ScopedAlloc      malloc + first-byte touch + free, timed
//!   BM_LargeAlloc       malloc + free of 64KB..1MB blocks, timed
//!   BM_Realloc          grow to base*2 then shrink back (2 reallocs/op)
//!   BM_Calloc           calloc(count, 64) + free, timed
//!   BM_HeavyContention  batch=200 alloc+free, threads 1..16
//!
//! USAGE (gbench's --benchmark_min_time analogue):
//!   bench_extended [--target-ms N]     (default 120 ms per run)
//!
//! `ops` counts elementary allocator calls (the SetItemsProcessed analogue);
//! where the C++ original reported whole iterations, the per-call figure is
//! the comparable form. `std` uses libc malloc/free (so an LD_PRELOAD
//! allocator intercepts it exactly as in the C++ suite).

use core::ffi::c_void;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use fastalloc::{fast_calloc, fast_free, fast_malloc, fast_realloc};

// ---------------------------------------------------------------------------
// mt19937 (reference implementation; identical output to std::mt19937 —
// the same 32-bit stream tests/common/mod.rs ports for the audit files).
// ---------------------------------------------------------------------------
struct Mt19937 {
    state: [u32; 624],
    index: usize,
}

impl Mt19937 {
    fn new(seed: u32) -> Self {
        let mut state = [0u32; 624];
        state[0] = seed;
        for i in 1..624usize {
            state[i] = (state[i - 1] ^ (state[i - 1] >> 30))
                .wrapping_mul(1812433253)
                .wrapping_add(i as u32);
        }
        Mt19937 { state, index: 624 }
    }

    fn next(&mut self) -> u32 {
        if self.index >= 624 {
            self.generate();
        }
        let mut y = self.state[self.index];
        y ^= y >> 11;
        y ^= (y << 7) & 0x9D2C_5680;
        y ^= (y << 15) & 0xEFC6_0000;
        y ^= y >> 18;
        self.index += 1;
        y
    }

    fn generate(&mut self) {
        for i in 0..624usize {
            let y = (self.state[i] & 0x8000_0000) | (self.state[(i + 1) % 624] & 0x7FFF_FFFF);
            let mut next = y >> 1;
            if y & 1 != 0 {
                next ^= 0x9908_B0DF;
            }
            self.state[i] = self.state[(i + 397) % 624] ^ next;
        }
        self.index = 0;
    }
}

/// libstdc++-compatible `std::uniform_int_distribution<int>(1, 4096)` (the
/// stream of a distribution is stdlib-defined; matching the platform the
/// C++ CI runs on — glibc's libstdc++ — keeps the size sequence identical
/// to the Linux C++ runs).
fn uniform_1_4096(rng: &mut Mt19937) -> usize {
    const A: u64 = 1;
    const URANGE: u64 = 4096 - A; // 4095
    let urngrange = u32::MAX as u64;
    let scaling = urngrange / (URANGE + 1); // 1_048_325
    let past = (URANGE + 1) * scaling; // 4_294_963_200
    loop {
        let u = rng.next() as u64;
        if u < past {
            return (u / scaling + A) as usize;
        }
    }
}

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------
fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Allocator dispatch (std = libc, exactly like bench_suite's std path)
// ---------------------------------------------------------------------------
#[derive(Clone, Copy)]
enum Api {
    Std,
    Fast,
}

impl Api {
    fn label(self) -> &'static str {
        match self {
            Api::Std => "std",
            Api::Fast => "fast",
        }
    }

    unsafe fn malloc(self, size: usize) -> *mut c_void {
        match self {
            Api::Std => libc::malloc(size),
            Api::Fast => fast_malloc(size),
        }
    }

    unsafe fn free(self, p: *mut c_void) {
        match self {
            Api::Std => libc::free(p),
            Api::Fast => fast_free(p),
        }
    }

    unsafe fn calloc(self, num: usize, size: usize) -> *mut c_void {
        match self {
            Api::Std => libc::calloc(num, size),
            Api::Fast => fast_calloc(num, size),
        }
    }

    unsafe fn realloc(self, p: *mut c_void, new_size: usize) -> *mut c_void {
        match self {
            Api::Std => libc::realloc(p, new_size),
            Api::Fast => fast_realloc(p, new_size),
        }
    }
}

// ---------------------------------------------------------------------------
// Harness: each family body returns (elementary ops, accumulated timed ns)
// for one thread; run_par fans it out over `threads` with a start barrier
// and combines ops = sum, timed = slowest thread's busy time.
// ---------------------------------------------------------------------------
fn run_par(
    api: Api,
    threads: usize,
    iters: usize,
    body: impl Fn(Api, usize, usize) -> (u64, u64) + Sync + Send,
) -> (u64, u64) {
    if threads == 1 {
        return body(api, iters, 0);
    }
    let go = AtomicBool::new(false);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for tid in 0..threads {
            let go = &go;
            let body = &body;
            handles.push(s.spawn(move || {
                while !go.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                body(api, iters, tid)
            }));
        }
        go.store(true, Ordering::Release);
        let mut ops = 0u64;
        let mut timed = 0u64;
        for h in handles {
            if let Ok((o, t)) = h.join() {
                ops += o;
                timed = timed.max(t);
            }
        }
        (ops, timed)
    })
}

fn median(v: &mut [u64]) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

/// Calibrate the iteration count against a target, then time 5 runs and
/// report the median (bench_micro's gbench-replacement methodology).
fn bench_one(mut run: impl FnMut(usize) -> (u64, u64), target_ms: u64) -> (f64, f64) {
    const CAL_ITERS: usize = 20;
    let (_, timed_cal) = run(CAL_ITERS);
    let per_iter_ns = timed_cal as f64 / CAL_ITERS as f64;
    let iters = if per_iter_ns > 0.0 {
        ((target_ms as f64 * 1e6) / per_iter_ns).ceil() as usize
    } else {
        200_000
    }
    .clamp(5, 200_000);

    let mut samples: Vec<u64> = Vec::with_capacity(5);
    let mut ops = 0u64;
    for _ in 0..5 {
        let (o, timed) = run(iters);
        ops = o;
        samples.push(timed);
    }
    let med_ns = median(&mut samples);
    let ops_per_s = ops as f64 / (med_ns as f64 / 1e9);
    (ops_per_s, 1e9 / ops_per_s)
}

// ---------------------------------------------------------------------------
// 1. BM_MallocOnly — batch of 64 mallocs timed; the frees are untimed.
// ---------------------------------------------------------------------------
const BATCH_MALLOC_ONLY: usize = 64;

fn malloc_only(api: Api, size: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ptrs: Vec<*mut c_void> = Vec::with_capacity(BATCH_MALLOC_ONLY);
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                for _ in 0..BATCH_MALLOC_ONLY {
                    let p = api.malloc(size);
                    black_box(p);
                    ptrs.push(p);
                }
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            unsafe {
                for &p in &ptrs {
                    api.free(p);
                }
            }
            ptrs.clear();
            ops += BATCH_MALLOC_ONLY as u64;
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 2. BM_FreeOnly — batch of 500: the allocs are untimed, the frees timed.
// ---------------------------------------------------------------------------
const BATCH_FREE_ONLY: usize = 500;

fn free_only(api: Api, size: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ptrs: Vec<*mut c_void> = Vec::with_capacity(BATCH_FREE_ONLY);
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            unsafe {
                for _ in 0..BATCH_FREE_ONLY {
                    ptrs.push(api.malloc(size));
                }
            }
            let t0 = now_ns();
            unsafe {
                for &p in &ptrs {
                    api.free(p);
                }
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ptrs.clear();
            ops += BATCH_FREE_ONLY as u64;
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 3. BM_RandomSize — batch of 500 random sizes (1..4096, mt19937(42+tid));
// the whole alloc+free loop is timed.
// ---------------------------------------------------------------------------
const BATCH_RANDOM: usize = 500;

fn random_size(api: Api, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, tid| {
        let mut rng = Mt19937::new(42 + tid as u32);
        let sizes: Vec<usize> = (0..BATCH_RANDOM)
            .map(|_| uniform_1_4096(&mut rng))
            .collect();
        let mut ptrs: Vec<*mut c_void> = Vec::with_capacity(BATCH_RANDOM);
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                for &sz in &sizes {
                    let p = api.malloc(sz);
                    black_box(p);
                    ptrs.push(p);
                }
                for &p in &ptrs {
                    api.free(p);
                }
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ptrs.clear();
            ops += (BATCH_RANDOM * 2) as u64; // alloc + free per element
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 4. BM_ScopedAlloc — malloc, touch the first byte, free (all timed).
// ---------------------------------------------------------------------------
fn scoped_alloc(api: Api, size: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                let p = api.malloc(size);
                black_box(p);
                if !p.is_null() {
                    std::ptr::write_volatile(p as *mut u8, 1);
                    black_box(std::ptr::read_volatile(p as *const u8));
                }
                api.free(p);
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ops += 2; // malloc + free
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 5. BM_LargeAlloc — 64KB..1MB malloc + free (mmap territory), timed.
// ---------------------------------------------------------------------------
fn large_alloc(api: Api, size: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                let p = api.malloc(size);
                black_box(p);
                api.free(p);
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ops += 2; // malloc + free
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 6. BM_Realloc — grow to base*2 then shrink back; one untimed setup malloc
// and one untimed final free; two timed reallocs per iteration.
// ---------------------------------------------------------------------------
fn realloc_bench(api: Api, base: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ops = 0u64;
        let mut timed = 0u64;
        unsafe {
            let mut ptr = api.malloc(base);
            for _ in 0..iters {
                let t0 = now_ns();
                ptr = api.realloc(ptr, base * 2);
                black_box(ptr);
                ptr = api.realloc(ptr, base);
                black_box(ptr);
                let t1 = now_ns();
                timed += t1.saturating_sub(t0);
                ops += 2;
            }
            api.free(ptr);
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 7. BM_Calloc — calloc(count, 64) + free, timed.
// ---------------------------------------------------------------------------
fn calloc_bench(api: Api, count: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                let p = api.calloc(count, 64);
                black_box(p);
                api.free(p);
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ops += 2; // calloc + free
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// 8. BM_HeavyContention — batch of 200 alloc+free on one size class,
// threads 1..16 (the whole loop is timed).
// ---------------------------------------------------------------------------
const BATCH_CONTENTION: usize = 200;

fn heavy_contention(api: Api, size: usize, threads: usize, iters: usize) -> (u64, u64) {
    run_par(api, threads, iters, |api, iters, _| {
        let mut ptrs: Vec<*mut c_void> = Vec::with_capacity(BATCH_CONTENTION);
        let mut ops = 0u64;
        let mut timed = 0u64;
        for _ in 0..iters {
            let t0 = now_ns();
            unsafe {
                for _ in 0..BATCH_CONTENTION {
                    ptrs.push(api.malloc(size));
                }
                for &p in &ptrs {
                    api.free(p);
                }
            }
            let t1 = now_ns();
            timed += t1.saturating_sub(t0);
            ptrs.clear();
            ops += (BATCH_CONTENTION * 2) as u64;
        }
        (ops, timed)
    })
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------
fn print_row(family: &str, api: Api, size: &str, threads: usize, ops: f64, ns: f64) {
    println!(
        "{:<16} {:<5} {:>9} {:>8} {:>14.0} {:>9.2}",
        family,
        api.label(),
        size,
        threads,
        ops,
        ns
    );
}

fn main() {
    let mut target_ms: u64 = 120;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--target-ms" => {
                if let Some(v) = args.next() {
                    match v.parse::<u64>() {
                        Ok(n) if n > 0 => target_ms = n,
                        _ => {
                            eprintln!("invalid --target-ms value: {v}");
                            std::process::exit(2);
                        }
                    }
                } else {
                    eprintln!("--target-ms needs a value");
                    std::process::exit(2);
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("usage: bench_extended [--target-ms N]");
                std::process::exit(2);
            }
        }
    }

    println!(
        "{:<16} {:<5} {:>9} {:>8} {:>14} {:>9}",
        "family", "alloc", "size", "threads", "ops/s", "ns/op"
    );

    // 1. malloc-only: 16..8192 bytes, threads 1/4/8
    for size in [16usize, 64, 256, 1024, 4096, 8192] {
        for threads in [1usize, 4, 8] {
            for api in [Api::Std, Api::Fast] {
                let (ops, ns) =
                    bench_one(|iters| malloc_only(api, size, threads, iters), target_ms);
                print_row("malloc-only", api, &size.to_string(), threads, ops, ns);
            }
        }
    }

    // 2. free-only: 16..4096 bytes, threads 1/4/8
    for size in [16usize, 64, 256, 1024, 4096] {
        for threads in [1usize, 4, 8] {
            for api in [Api::Std, Api::Fast] {
                let (ops, ns) = bench_one(|iters| free_only(api, size, threads, iters), target_ms);
                print_row("free-only", api, &size.to_string(), threads, ops, ns);
            }
        }
    }

    // 3. random-size: 1..4096 uniform, threads 1/4/8
    for threads in [1usize, 4, 8] {
        for api in [Api::Std, Api::Fast] {
            let (ops, ns) = bench_one(|iters| random_size(api, threads, iters), target_ms);
            print_row("random-size", api, "1..4096", threads, ops, ns);
        }
    }

    // 4. scoped-alloc: 32/128/512 bytes, threads 1/4/8
    for size in [32usize, 128, 512] {
        for threads in [1usize, 4, 8] {
            for api in [Api::Std, Api::Fast] {
                let (ops, ns) =
                    bench_one(|iters| scoped_alloc(api, size, threads, iters), target_ms);
                print_row("scoped-alloc", api, &size.to_string(), threads, ops, ns);
            }
        }
    }

    // 5. large-alloc: 64KB/256KB/1MB, threads 1/4
    for size in [64 * 1024usize, 256 * 1024, 1024 * 1024] {
        for threads in [1usize, 4] {
            for api in [Api::Std, Api::Fast] {
                let (ops, ns) =
                    bench_one(|iters| large_alloc(api, size, threads, iters), target_ms);
                print_row("large-alloc", api, &size.to_string(), threads, ops, ns);
            }
        }
    }

    // 6. realloc: base 64/512/4096, single-threaded
    for base in [64usize, 512, 4096] {
        for api in [Api::Std, Api::Fast] {
            let (ops, ns) = bench_one(|iters| realloc_bench(api, base, 1, iters), target_ms);
            print_row("realloc", api, &base.to_string(), 1, ops, ns);
        }
    }

    // 7. calloc: count 10/100/1000 x 64 bytes, single-threaded
    for count in [10usize, 100, 1000] {
        for api in [Api::Std, Api::Fast] {
            let (ops, ns) = bench_one(|iters| calloc_bench(api, count, 1, iters), target_ms);
            print_row("calloc", api, &format!("{count}x64"), 1, ops, ns);
        }
    }

    // 8. heavy-contention: 32/64/128/256 bytes, threads 1/2/4/8/16
    for size in [32usize, 64, 128, 256] {
        for threads in [1usize, 2, 4, 8, 16] {
            for api in [Api::Std, Api::Fast] {
                let (ops, ns) = bench_one(
                    |iters| heavy_contention(api, size, threads, iters),
                    target_ms,
                );
                print_row("heavy-contention", api, &size.to_string(), threads, ops, ns);
            }
        }
    }
}
