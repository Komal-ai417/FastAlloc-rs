//! Port of `benchmarks/bench_main.cpp` (the Google-Benchmark micro suite) to
//! a dependency-free timing harness: BM_MallocFree_{Std,FastAlloc} over
//! sizes 8..8192 x threads {1,4,8}, median-of-runs, ops/s, plus the
//! store-time plausibility guard of the original.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use fastalloc::{fast_free, fast_malloc};

// ---------------------------------------------------------------------------
// GuardedSlots port: the batch pointer array with store-time plausibility
// checking (the mmap/mprotect guard-page machinery of the C++ original is
// exercised by the audit tests; the benchmark keeps the pointer-integrity
// checks that gate the free sweep).
// ---------------------------------------------------------------------------
const BATCH: usize = 500;

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn median(v: &mut [u64]) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

fn run_std(size: usize, threads: usize, iters: usize) -> (u64, bool) {
    let mut ok = true;
    let go = AtomicBool::new(false);
    let total_pairs = AtomicU64::new(0);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for t in 0..threads {
            let go = &go;
            let ok_ptr = &mut ok;
            let _ = ok_ptr;
            let total_pairs = &total_pairs;
            handles.push(s.spawn(move || {
                let _ = t;
                while !go.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                let mut ptrs: Vec<*mut core::ffi::c_void> = Vec::with_capacity(BATCH);
                for _ in 0..iters {
                    unsafe {
                        ptrs.clear();
                        for _ in 0..BATCH {
                            let p = libc::malloc(size);
                            std::hint::black_box(p);
                            ptrs.push(p);
                        }
                        for p in &ptrs {
                            libc::free(*p);
                        }
                    }
                    total_pairs.fetch_add(BATCH as u64, Ordering::Relaxed);
                }
            }));
        }
        go.store(true, Ordering::Release);
        for h in handles {
            let _ = h.join();
        }
    });
    (total_pairs.load(Ordering::Relaxed), ok)
}

fn run_fast(size: usize, threads: usize, iters: usize) -> (u64, bool) {
    let mut ok = true;
    let go = AtomicBool::new(false);
    let total_pairs = AtomicU64::new(0);
    let guard_violations = AtomicU64::new(0);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for t in 0..threads {
            let go = &go;
            let total_pairs = &total_pairs;
            let guard = &guard_violations;
            handles.push(s.spawn(move || {
                let _ = t;
                while !go.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                let mut rng = Rng(0x9E3779B9u64 ^ (size as u64));
                let _ = rng.next();
                let mut ptrs: Vec<*mut core::ffi::c_void> = Vec::with_capacity(BATCH);
                let mut witness: Vec<*mut core::ffi::c_void> = Vec::with_capacity(BATCH);
                for _ in 0..iters {
                    unsafe {
                        ptrs.clear();
                        witness.clear();
                        for _i in 0..BATCH {
                            let ptr = fast_malloc(size);
                            std::hint::black_box(ptr);
                            // Store-time provenance: verify the pointer
                            // satisfies the user-pointer plausibility
                            // predicate immediately after allocation.
                            if !ptr.is_null()
                                && !fastalloc::plausibility::is_plausible_user_ptr(ptr)
                            {
                                guard.fetch_add(1, Ordering::Relaxed);
                            }
                            ptrs.push(ptr);
                            witness.push(ptr);
                        }
                        for i in 0..BATCH {
                            let p = ptrs[i];
                            if p.is_null() {
                                continue; // legitimate OOM (skipped)
                            }
                            // Witness-match + plausibility before freeing.
                            if p != witness[i] || !fastalloc::plausibility::is_plausible_user_ptr(p)
                            {
                                guard.fetch_add(1, Ordering::Relaxed);
                                continue; // dropped, not freed
                            }
                            fast_free(p);
                        }
                    }
                    total_pairs.fetch_add(BATCH as u64, Ordering::Relaxed);
                }
            }));
        }
        go.store(true, Ordering::Release);
        for h in handles {
            let _ = h.join();
        }
    });
    if guard_violations.load(Ordering::Relaxed) > 0 {
        ok = false;
    }
    (total_pairs.load(Ordering::Relaxed), ok)
}

fn bench_one(alloc: &str, size: usize, threads: usize, target_ms: u64) -> (f64, bool) {
    // Calibrate the iteration count, then time runs and take the median.
    let cal_iters = 20usize;
    let t0 = Instant::now();
    let (pairs, ok) = if alloc == "fast" {
        run_fast(size, threads, cal_iters)
    } else {
        run_std(size, threads, cal_iters)
    };
    let _ = pairs;
    let per_iter_us = t0.elapsed().as_micros() as f64 / cal_iters as f64;
    let iters = ((target_ms as f64 * 1000.0) / per_iter_us).ceil().max(5.0) as usize;
    let iters = iters.min(200_000);

    let mut runs: Vec<u64> = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = now_ns();
        let (pairs, ok) = if alloc == "fast" {
            run_fast(size, threads, iters)
        } else {
            run_std(size, threads, iters)
        };
        let t1 = now_ns();
        let _ = ok;
        runs.push(t1 - t0);
        let _ = pairs;
    }
    let med_ns = median(&mut runs);
    let total_pairs = (iters * BATCH * threads) as f64;
    (total_pairs / (med_ns as f64 / 1e9), ok)
}

fn main() {
    let sizes: [usize; 11] = [8, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 8192 + 137];
    let thread_counts = [1usize, 4, 8];
    println!(
        "{:<8} {:>8} {:>8} {:>14} {:>14} {:>7}",
        "alloc", "size", "threads", "ops/s", "ns/op", "guard"
    );
    for &size in &sizes {
        for &threads in &thread_counts {
            for alloc in ["std", "fast"] {
                let (ops, ok) = bench_one(alloc, size, threads, 120);
                println!(
                    "{:<8} {:>8} {:>8} {:>14.0} {:>14.2} {:>7}",
                    alloc,
                    size,
                    threads,
                    ops,
                    1e9 / ops,
                    if ok { "ok" } else { "VIOLATED" }
                );
            }
        }
    }
}
