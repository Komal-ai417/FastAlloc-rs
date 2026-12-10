//! Port of `scripts/probe_env_overflow.cpp` — FASTALLOC_PAGE_CACHE_MB is
//! parsed before it is used.
//!
//! The limit is the value in megabytes times 2^20. A value that does not
//! fit that product must neither disable the cache (a limit of 0) nor
//! raise it (a limit far above the default): it falls back to the default
//! of 64 MB. The variable is read once per process, so every value runs in
//! a fresh process.
//!
//! The probe fills the page cache with spans of many sizes, more than a
//! 64 MB cache holds (each size class of spans has its own retention cap,
//! so one size alone cannot fill the cache). Something must be parked
//! afterwards, and never more than the default limit.
//!
//! Accepts the FASTALLOC_PAGE_CACHE_MB value as argv[1] (unset = default).
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{fast_free, fast_malloc};

const K_DEFAULT_LIMIT: usize = 64 * 1024 * 1024;
const K_MIN_SPAN_PAGES: usize = 16; // 64 KB spans on a 4 KB page
const K_MAX_SPAN_PAGES: usize = 63;
const K_PER_BIN_BYTES: usize = 2 * 1024 * 1024;

fn main() {
    let val = std::env::args().nth(1);
    if let Some(v) = &val {
        std::env::set_var("FASTALLOC_PAGE_CACHE_MB", v);
    }

    // For every span size: take more spans than the thread cache and the
    // page-cache bin of that size keep together, then give all of them
    // back.
    let page = 4096usize; // sysconf(_SC_PAGESIZE) on every supported platform
    let mut failures = 0u32;
    unsafe {
        for pages in K_MIN_SPAN_PAGES..=K_MAX_SPAN_PAGES {
            let span = pages * page;
            let bin_cap = K_PER_BIN_BYTES.checked_div(span).unwrap_or(0);
            let count = 2 * bin_cap + 4;
            let mut hold = Vec::with_capacity(count);
            let mut got = 0usize;
            while got < count {
                let p = fast_malloc(if span > 16 { span - 16 } else { 16 });
                if p.is_null() {
                    break;
                }
                hold.push(p);
                got += 1;
            }
            for p in hold {
                fast_free(p);
            }
            if got != count {
                println!("SETUP-FAIL: cannot allocate {count} spans");
                std::process::exit(1);
            }
        }

        let cached = fastalloc::testing::page_cache_bytes();
        let shown = val.as_deref().unwrap_or("(default 64)");
        println!("PAGE_CACHE_MB={shown} -> cached_bytes={cached}");
        // The values this probe is run with (unset, 2^44, 2^44 + 1, 2^48
        // and 2^40 + 1, the last one above the accepted range) all
        // resolve to the default limit. The churn fills the cache to that
        // limit: a limit of 0 parks nothing, a limit above the default
        // parks more than the default allows, and one below it parks less
        // than half of it.
        let _: *mut c_void = core::ptr::null_mut(); // keep c_void imported for symmetry
        if cached == 0 {
            println!("FAIL: nothing is parked in the page cache (a limit of 0 disables it)");
            failures += 1;
        } else if cached <= K_DEFAULT_LIMIT / 2 {
            println!(
                "FAIL: only {cached} bytes parked, half of the default limit of {K_DEFAULT_LIMIT} at most"
            );
            failures += 1;
        }
        if cached > K_DEFAULT_LIMIT {
            println!("FAIL: {cached} bytes parked, above the default limit of {K_DEFAULT_LIMIT}");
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
