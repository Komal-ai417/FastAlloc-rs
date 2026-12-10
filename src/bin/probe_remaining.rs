//! Port of `scripts/probe_remaining.cpp` — a battery of checks on the
//! release build that the test suite does not exercise in this form, each
//! one cheap enough for every CI job.
//!
//!   - a failed page allocation during a batch refill returns nullptr and
//!     leaves the allocator usable (it has to run first: a warm class is
//!     served from the thread cache without any page allocation);
//!   - fast_free_sized with a hint that does not match the block (zero, a
//!     neighbouring class, a slab-size hint on a small block, a large hint)
//!     still returns exactly that block;
//!   - every size on both sides of every class boundary allocates, is
//!     16-byte aligned, can be written over its full length and is freed;
//!   - the page cache stays within the global cap and is empty after a
//!     purge;
//!   - live counters stay exact while other threads allocate and free and a
//!     further thread reads statistics.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{
    fast_aligned_alloc, fast_alloc_stats, fast_free, fast_free_sized, fast_malloc,
    testing::{page_cache_bytes, purge_page_cache, set_oom_countdown},
    FastAllocStats,
};

fn main() {
    let mut failures = 0u32;

    macro_rules! check {
        ($cond:expr, $msg:expr) => {
            if !$cond {
                println!("FAIL: {}", $msg);
                failures += 1;
            }
        };
    }

    fn live_is(a: &FastAllocStats, b: &FastAllocStats) -> bool {
        a.current_live_blocks == b.current_live_blocks
            && a.current_live_bytes == b.current_live_bytes
    }

    // Allocates, frees with the hint, and requires that the block was
    // really returned: the live counts are back at their value before the
    // allocation. 'aligned' selects an over-aligned block, which carries a
    // stash in front of the user pointer.
    fn check_sized_free(size: usize, hint: usize, aligned: bool) -> u32 {
        let mut failures = 0u32;
        unsafe {
            let before = fast_alloc_stats();
            let p = if aligned {
                fast_aligned_alloc(256, size)
            } else {
                fast_malloc(size)
            };
            if p.is_null() {
                println!("FAIL: allocation for the sized free");
                return 1;
            }
            if fast_alloc_stats().current_live_blocks != before.current_live_blocks + 1 {
                println!("FAIL: live count after the allocation");
                return 1;
            }
            fast_free_sized(p, hint);
            if !live_is(&fast_alloc_stats(), &before) {
                println!(
                    "FAIL: fast_free_sized(hint={hint}) did not return a {size}-byte block{}",
                    if aligned {
                        " that was over-aligned"
                    } else {
                        ""
                    }
                );
                failures += 1;
            }
        }
        failures
    }

    // ---- a failed page allocation during a batch refill ----
    unsafe {
        set_oom_countdown(3);
        let a = fast_malloc(7001); // cold class -> miss -> refill -> OS -> fail
        check!(a.is_null(), "OOM during refill returns null");
        set_oom_countdown(0);
        let b = fast_malloc(4997);
        check!(!b.is_null(), "allocator usable after OOM");
        fast_free(b);
        let c = fast_malloc(63);
        check!(!c.is_null(), "small path after OOM");
        fast_free(c);
    }

    // ---- fast_free_sized with hints that do not match the block ----
    failures += check_sized_free(1000, 1000, false); // the matching hint
    failures += check_sized_free(1000, 0, false); // zero
    failures += check_sized_free(1000, 999, false); // a neighbouring class
    failures += check_sized_free(1000, 8176, false); // the largest small request
    failures += check_sized_free(1000, 8177, false); // a large hint on a small block
    failures += check_sized_free(1000, 100000, false); // a large hint on a small block
    failures += check_sized_free(100000, 100000, false); // a large block with its size
    failures += check_sized_free(100000, 1000, false); // a large block with a small hint
    failures += check_sized_free(1000, 1000, true); // an over-aligned block
    failures += check_sized_free(1000, 100000, true); // an over-aligned block, large hint

    // ---- every size on both sides of every class boundary ----
    unsafe {
        for c in 1..512usize {
            let block = (c + 1) * 16;
            for req in [block - 16 - 1, block - 16, block - 16 + 1] {
                if req == 0 || req > 8176 {
                    continue;
                }
                let p = fast_malloc(req);
                if p.is_null() {
                    println!("FAIL alloc {req}");
                    failures += 1;
                    continue;
                }
                core::ptr::write_bytes(p as *mut u8, 0xAB, req);
                if (p as usize & 15) != 0 {
                    println!("FAIL align {req}");
                    failures += 1;
                }
                fast_free(p);
            }
        }
    }

    // ---- the page cache stays within the global cap; a purge empties it ----
    unsafe {
        let global_cap = 64usize * 1024 * 1024;
        let mut hold = Vec::with_capacity(40);
        for _ in 0..40usize {
            hold.push(fast_malloc(60000));
        }
        for p in hold {
            fast_free(p);
        }
        let cached = page_cache_bytes();
        println!("page-cache bytes after 40x60KB churn: {cached}");
        check!(cached <= global_cap, "cache within global cap");
        purge_page_cache();
        check!(page_cache_bytes() == 0, "purge empties cache");
    }

    // ---- live counters stay exact under concurrent churn and reads ----
    unsafe {
        // One thread started and joined first: whatever the thread support
        // of the runtime allocates for its first thread is then no longer
        // part of the measured window.
        let warmup = std::thread::spawn(|| {});
        warmup.join().unwrap();

        let before = fast_alloc_stats();
        {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_reader = std::sync::Arc::clone(&stop);
            let stats = std::thread::spawn(move || {
                // Reading concurrently must not crash or tear. The value is
                // not judged while the churn runs: the release counters are
                // flushed per thread, so another thread's frees can be
                // counted before its allocations are. Everything is flushed
                // once the threads have exited; the reads below are exact.
                while !stop_reader.load(std::sync::atomic::Ordering::Relaxed) {
                    let _s = fast_alloc_stats();
                }
            });
            let mut churn = Vec::new();
            for _ in 0..2usize {
                churn.push(std::thread::spawn(|| {
                    for i in 0..20000usize {
                        let p = fast_malloc((i % 8000) + 1);
                        if !p.is_null() {
                            fast_free(p);
                        }
                    }
                }));
            }
            for th in churn {
                th.join().unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            stats.join().unwrap();
        }
        let after = fast_alloc_stats();
        if !live_is(&before, &after) {
            println!(
                "FAIL: live blocks {} -> {}, live bytes {} -> {} across the churn",
                before.current_live_blocks,
                after.current_live_blocks,
                before.current_live_bytes,
                after.current_live_bytes
            );
            failures += 1;
        }
        check!(
            after.small_frees - before.small_frees == after.small_allocs - before.small_allocs,
            "small alloc and free counts balance"
        );
        check!(
            after.large_frees - before.large_frees == after.large_allocs - before.large_allocs,
            "large alloc and free counts balance"
        );
    }

    let _: *const c_void = core::ptr::null(); // (link parity with the C++ includes)
    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILURES={failures}");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
