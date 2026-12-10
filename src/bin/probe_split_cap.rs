//! Port of `scripts/probe_split_cap.cpp` — the parked bytes of the page
//! cache never exceed the global limit while cached spans are split.
//!
//! A request that finds no span of its size takes the smallest cached span
//! that is large enough and parks the unused tail in the bin of its own
//! size. The tail is an insertion like any other: when its bin has reached
//! its cap the tail goes back to the operating system. Since a tail is
//! always smaller than the span it came from, a split can only lower the
//! parked total; the probe pins that down. It parks 2 MB spans, then asks
//! for 64 KB spans again and again, so that the cached 2 MB spans are
//! consumed by splitting, and reads the parked bytes after every step.
//!
//! FASTALLOC_PAGE_CACHE_MB is read once per process; the probe runs with
//! the default (64 MB), with 4 MB and with 256 MB (argv[1], unset =
//! default). Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use fastalloc::testing::{page_cache_bytes, purge_page_cache};
use fastalloc::{fast_free, fast_malloc};

fn main() {
    let val = std::env::args().nth(1);
    if let Some(v) = &val {
        std::env::set_var("FASTALLOC_PAGE_CACHE_MB", v);
    }
    let limit_mb: usize = val.as_deref().and_then(|s| s.parse().ok()).unwrap_or(64);
    let limit = limit_mb * 1024 * 1024;
    let mut failures = 0u32;

    unsafe {
        // Park 2 MB spans (a request just under 2 MB occupies a 2 MB span).
        let mut spans: Vec<_> = Vec::with_capacity(8);
        for _ in 0..8usize {
            let p = fast_malloc(2 * 1024 * 1024 - 64);
            if p.is_null() {
                println!("SETUP-FAIL: cannot allocate a 2 MB block");
                std::process::exit(1);
            }
            spans.push(p);
        }
        for p in spans {
            fast_free(p);
        }
        let parked = page_cache_bytes();
        println!("parked after 2MB frees: {parked} (limit {limit})");
        if parked > limit {
            println!("FAIL: {parked} bytes parked, above the limit of {limit}");
            failures += 1;
        }

        // 64 KB requests consume the cached 2 MB spans by splitting.
        let mut small: Vec<_> = Vec::with_capacity(4096);
        let mut n = 0usize;
        for _ in 0..4096usize {
            let p = fast_malloc(60000);
            if p.is_null() {
                println!("SETUP-FAIL: cannot allocate 60000 bytes");
                std::process::exit(1);
            }
            small.push(p);
            n += 1;
            let cur = page_cache_bytes();
            if cur > limit {
                println!("FAIL: {cur} bytes parked after {n} splits, above the limit of {limit}");
                failures += 1;
                break;
            }
        }
        let after = page_cache_bytes();
        println!("after {n} 64KB allocs: parked={after}");

        for p in small {
            fast_free(p);
        }
        purge_page_cache();
        let final_parked = page_cache_bytes();
        println!("parked after purge: {final_parked}");
        if final_parked != 0 {
            println!("FAIL: {final_parked} bytes still parked after the purge");
            failures += 1;
        }
    }

    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILED failures={failures}");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
