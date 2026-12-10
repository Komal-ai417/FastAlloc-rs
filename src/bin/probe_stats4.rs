//! Port of `scripts/probe_stats4.cpp` — a block that is grown and then
//! shrunk leaves no trace in the live counters once it has been returned.
//!
//! For a small, a large and a very large request: allocate, grow by realloc,
//! shrink by realloc, free. Nothing is live between one such cycle and the
//! next, so the live block and byte counts read the same before and after
//! each cycle: the bytes added by the growth are removed by the shrink and
//! the free to the byte.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use fastalloc::{fast_alloc_stats, fast_free, fast_malloc, fast_realloc};

fn warm() {
    unsafe {
        let warm: Vec<_> = (0..64usize).map(|_| fast_malloc(1000)).collect();
        for p in warm {
            fast_free(p);
        }
    }
}

fn main() {
    let mut failures = 0u32;
    warm();
    let mut a = fast_alloc_stats();
    for sz in [100usize, 9000, 3000000] {
        unsafe {
            let mut p = fast_malloc(sz);
            p = fast_realloc(p, sz * 2 + 5);
            p = fast_realloc(p, sz / 2 + 1);
            fast_free(p);
        }
        let b = fast_alloc_stats();
        let d_bytes = b.current_live_bytes as i64 - a.current_live_bytes as i64;
        let d_blocks = b.current_live_blocks as i64 - a.current_live_blocks as i64;
        println!("sz={sz}: d_live_bytes={d_bytes} d_blocks={d_blocks}");
        if d_bytes != 0 || d_blocks != 0 {
            failures += 1; // Live byte or block drift
        }
        a = b;
    }
    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILED");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
