//! Port of `scripts/probe_stats.cpp` — what the allocator reports about
//! live memory is the truth before and after a mixed battery.
//!
//! Every allocation and every free counts the same quantity, the usable
//! size of its block, on both sides, whatever entry point was used: an
//! over-aligned block is returned through the raw block it was carved
//! from, a large block through its header, a reallocated block once at
//! its old size and once at its new one. After aligned, plain and
//! reallocated blocks have all been returned, the live block and byte
//! counts are back at their starting values.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use fastalloc::{
    fast_aligned_alloc, fast_alloc_stats, fast_free, fast_malloc, fast_realloc, FastAllocStats,
};

fn main() {
    unsafe {
        // Warm the thread cache first so refill batches don't skew counts.
        let mut warm: Vec<_> = (0..64usize).map(|_| fast_malloc(1000)).collect();
        for p in warm.drain(..) {
            fast_free(p);
        }

        let a: FastAllocStats = fast_alloc_stats();

        // Aligned allocations across all alignments and sizes.
        let mut align = 32usize;
        while align <= 4096 {
            for sz in [16usize, 100, 1000, 8100, 20000] {
                let p = fast_aligned_alloc(align, sz);
                if p.is_null() {
                    println!("FAIL aligned({align},{sz})");
                    std::process::exit(1);
                }
                fast_free(p);
            }
            align <<= 1;
        }
        // Plain large/small alloc/free pairs.
        for sz in [100usize, 8176, 8177, 100000, 3000000] {
            let p = fast_malloc(sz);
            if p.is_null() {
                std::process::exit(1);
            }
            fast_free(p);
        }
        // realloc churn: grow/shrink.
        for sz in [100usize, 9000, 3000000] {
            let mut p = fast_malloc(sz);
            if p.is_null() {
                std::process::exit(1);
            }
            p = fast_realloc(p, sz * 2 + 5);
            if p.is_null() {
                std::process::exit(1);
            }
            p = fast_realloc(p, sz / 2 + 1);
            if p.is_null() {
                std::process::exit(1);
            }
            fast_free(p);
        }

        let b = fast_alloc_stats();
        println!(
            "small_allocs delta={} small_frees delta={}",
            b.small_allocs - a.small_allocs,
            b.small_frees - a.small_frees
        );
        println!(
            "large_allocs delta={} large_frees delta={}",
            b.large_allocs - a.large_allocs,
            b.large_frees - a.large_frees
        );
        println!(
            "live_blocks before={} after={}",
            a.current_live_blocks, b.current_live_blocks
        );
        if b.current_live_blocks != a.current_live_blocks
            || b.current_live_bytes != a.current_live_bytes
        {
            println!(
                "PROBE-FAILED: live bytes delta={} blocks delta={}",
                b.current_live_bytes as i64 - a.current_live_bytes as i64,
                b.current_live_blocks as i64 - a.current_live_blocks as i64
            );
            std::process::exit(2);
        }
    }
    println!("PROBE-DONE");
}
