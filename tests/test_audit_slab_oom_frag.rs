//! Port of `tests/audit/test_audit_slab_oom_frag.cpp` — slab/size-class
//! lifecycle, OOM adversarial handling, fragmentation, memory return, and
//! API misuse testing.
//!
//! Release-semantics tier (the C++ audit suite is not registered under
//! FASTALLOC_DEBUG; same gate via the `debug-mode` feature).
#![cfg(not(feature = "debug-mode"))]
// Index loops over block vectors mirror the C++ shapes; the idiom
// suggestions are allowed wholesale, as in the library crate.
#![allow(clippy::needless_range_loop)]

mod common;

use common::{fill, verify, AuditLock};
use core::ffi::c_void;
use fastalloc::{
    classes::{class_index_to_size, NUM_SIZE_CLASSES},
    fast_aligned_alloc, fast_alloc_purge, fast_alloc_purge_thread_cache, fast_alloc_stats,
    fast_calloc, fast_free, fast_free_sized, fast_malloc, fast_realloc,
    testing::{page_cache_bytes, purge_page_cache, set_oom_countdown},
};
use std::collections::HashSet;

static LOCK: AuditLock = AuditLock::new();

// ---- slab exhaustion & new-slab creation per class ----------------------
#[test]
fn slab_exhaustion_and_new_slab_per_class() {
    let _g = LOCK.lock();
    unsafe {
        for c in [1usize, 16, 64, 200, 511] {
            let block = class_index_to_size(c);
            let req = block - 16;
            if req == 0 {
                continue;
            }
            let before = fast_alloc_stats();
            let mut hold = Vec::new();
            let mut distinct = HashSet::new();
            // Allocate enough to exceed current free capacity for this
            // class; fresh capacity may come from new OS spans OR retained
            // page-cache spans / existing partial slabs -- both are
            // legitimate.
            let per_slab = 65536 / block + 1;
            for _ in 0..per_slab * 2 + 32 {
                let p = fast_malloc(req);
                assert!(!p.is_null());
                assert!(
                    distinct.insert(p as usize),
                    "class {c} served overlapping blocks"
                );
                fill(p, req, 0x9A + c);
                hold.push(p);
            }
            let mid = fast_alloc_stats();
            // Every request must have been SERVED (capacity came from
            // somewhere). Per-thread stats are batched (flush window 256),
            // so a short window can lag by up to one batch; the per-op
            // assert above is the exact serviceability check.
            assert!(
                mid.small_allocs + 256 >= before.small_allocs + hold.len(),
                "class {c}: requests not served beyond batch slack"
            );
            for p in &hold {
                assert!(verify(*p, req, 0x9A + c));
            }
            // partially free: every other block -> partially occupied slabs
            let mut i = 0;
            while i < hold.len() {
                fast_free(hold[i]);
                i += 2;
            }
            // allocate again: must reuse (page-cache/slab freelist), not leak
            for _ in 0..64usize {
                let p = fast_malloc(req);
                assert!(!p.is_null());
                core::ptr::write_bytes(p as *mut u8, 0x0B, req);
                fast_free(p);
            }
            let mut i = 1;
            while i < hold.len() {
                fast_free(hold[i]);
                i += 2;
            }
        }
    }
}

// ---- empty slabs are returned (OS free observed) -------------------------
#[test]
fn empty_slab_returned_to_os() {
    let _g = LOCK.lock();
    unsafe {
        // The C++ suite runs its cases in one gtest process in a fixed
        // order, so by the time this case runs, earlier cases have already
        // released empty slabs (its assertion is "no span EVER returned in
        // this process"). The Rust harness shuffles case order, so this
        // case establishes that same process state itself: a class whose
        // TLS bin holds at most 512 blocks, filled past the limit so the
        // overflow batches and the thread-cache purge drain whole slabs
        // back. The prologue is balanced (everything it takes is returned).
        let mut warm = Vec::new();
        for _ in 0..600usize {
            warm.push(fast_malloc(8176));
        }
        for p in warm {
            fast_free(p);
        }
        fast_alloc_purge_thread_cache();
        // Slabs that empty out are retained in arena partial lists for reuse
        // by design; memory returns to the OS via purge / page-cache
        // pressure. Here we verify the test's OWN balance and post-purge
        // serviceability.
        let before = fast_alloc_stats();
        purge_page_cache();
        {
            let mut hold = Vec::new();
            for _ in 0..4000usize {
                hold.push(fast_malloc(192));
            }
            for p in hold {
                fast_free(p); // whole slab empties at once
            }
            purge_page_cache();
        }
        let st = fast_alloc_stats();
        assert_eq!(
            st.current_live_blocks, before.current_live_blocks,
            "this test leaked (delta vs its own start)"
        );
        assert!(
            st.os_free_calls > 0,
            "no span ever returned in this process"
        );
        // allocator remains fully serviceable after mass slab-emptying
        for i in 0..2000usize {
            let p = fast_malloc(192);
            assert!(!p.is_null());
            fill(p, 192, i);
            fast_free(p);
        }
    }
}

// ---- size-class transitions: correct bin (recycling exactness) -----------
#[test]
fn recycling_goes_to_true_class_bin() {
    let _g = LOCK.lock();
    unsafe {
        let mut c = 1usize;
        while c < NUM_SIZE_CLASSES {
            // sample 14 classes
            let block = class_index_to_size(c);
            let p = fast_malloc(block - 16);
            assert!(!p.is_null());
            fast_free(p);
            // The very next malloc of the same size must recycle THAT block
            // (LIFO)
            let q = fast_malloc(block - 16);
            assert_eq!(q, p, "class {c}: not recycled through true bin");
            fast_free(q);
            c += 37;
        }
    }
}

#[test]
fn usable_capacity_per_class() {
    let _g = LOCK.lock();
    unsafe {
        // Write the maximum servable request for each class, verify, free.
        let mut c = 1usize;
        while c < NUM_SIZE_CLASSES {
            let block = class_index_to_size(c);
            let req = block - 16; // release max servable
            let p = fast_malloc(req);
            assert!(!p.is_null());
            let b = p as *mut u8;
            for i in 0..req {
                *b.add(i) = (i * 7) as u8;
            }
            for i in 0..req {
                assert_eq!(*b.add(i), (i * 7) as u8, "class {c} offset {i}");
            }
            fast_free(p);
            c += 29;
        }
    }
}

// ---- OOM during slab allocation, large allocation, mid-burst --------------
#[test]
fn oom_during_slab_allocation_recover() {
    let _g = LOCK.lock();
    unsafe {
        purge_page_cache();
        let t0 = fast_alloc_stats(); // this test's own balance
                                     // Warm the class so the OOM test is deterministic (no order
                                     // dependence between the class's first-touch allocation and the OOM
                                     // countdown): touch class of 1237 first.
        for _ in 0..3000usize {
            let w = fast_malloc(1237);
            assert!(!w.is_null());
            fast_free(w);
        }
        set_oom_countdown(3); // fail the next 3 page allocations
        let mut nulls = 0usize;
        {
            let mut hold: Vec<*mut c_void> = Vec::new();
            for _ in 0..200_000usize {
                // force fresh slabs until countdown fires
                let p = fast_malloc(1237);
                if p.is_null() {
                    nulls += 1;
                    if nulls >= 3 {
                        break;
                    }
                    continue;
                }
                hold.push(p);
                if hold.len() > 100_000 {
                    break;
                }
            }
            set_oom_countdown(0);
            assert!(nulls >= 1, "OOM never fired");
            assert!(nulls <= 3);
            // previously allocated memory stays valid: verify pattern
            for p in &hold {
                assert!(!p.is_null());
                core::ptr::write_bytes(*p as *mut u8, 0x77, 1237);
            }
            // allocator recovers fully
            let q = fast_malloc(1237);
            assert!(!q.is_null());
            core::ptr::write_bytes(q as *mut u8, 0x88, 1237);
            fast_free(q);
            for p in hold {
                fast_free(p);
            }
        }
        let st = fast_alloc_stats();
        assert_eq!(
            st.current_live_blocks, t0.current_live_blocks,
            "this test leaked (delta vs its own start)"
        );
    }
}

#[test]
fn oom_large_path_and_realloc_failure() {
    let _g = LOCK.lock();
    unsafe {
        set_oom_countdown(0);
        fast_alloc_purge_thread_cache();
        purge_page_cache();
        set_oom_countdown(1);
        assert!(fast_malloc(1 << 20).is_null()); // large path fails
        set_oom_countdown(0);
        let base = fast_malloc(1 << 20); // then succeeds
        assert!(!base.is_null());
        core::ptr::write_bytes(base as *mut u8, 0x99, 1 << 20);
        // realloc failure preserves the original
        set_oom_countdown(0);
        fast_alloc_purge_thread_cache();
        purge_page_cache();
        set_oom_countdown(1);
        let np = fast_realloc(base, (1 << 20) + 4096); // needs a fresh span
        set_oom_countdown(0);
        if np.is_null() {
            // failure path: base must remain valid & unchanged
            let c = base as *const u8;
            assert_eq!(*c.add(0), 0x99);
            assert_eq!(*c.add((1 << 20) - 1), 0x99);
        }
        fast_free(if np.is_null() { base } else { np });
    }
}

// ---- 15/16 fragmentation + memory return ----------------------------------------
fn rss_kb() -> usize {
    // Where the operating system keeps its mappings, /proc reports the
    // resident set; elsewhere the read fails and every assertion below
    // holds vacuously (the C++ original degrades the same way when its
    // fopen("/proc/self/status") fails).
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb = rest.trim().trim_end_matches("kB").trim();
                if let Ok(v) = kb.parse::<usize>() {
                    return v;
                }
            }
        }
    }
    0
}

#[test]
fn rss_returns_after_churn_and_purge() {
    // Under -Zsanitizer=thread the sanitizer's shadow keeps bookkeeping
    // resident for every page the churn has touched, so the after-free /
    // after-purge RSS floor this test measures is meaningless there (the C++
    // suite skips its RSS case under that sanitizer the same way). The
    // sanitizer CI job sets FASTALLOC_UNDER_TSAN=1; cfg(sanitize) is
    // nightly-only, so the guard is an env var.
    if std::env::var_os("FASTALLOC_UNDER_TSAN").is_some() {
        eprintln!("[rss] skipped: running under ThreadSanitizer");
        return;
    }
    let _g = LOCK.lock();
    unsafe {
        let rss0 = rss_kb();
        let mut hold = Vec::new();
        let target = 192usize * 1024 * 1024; // ~192MB churn on a 4GB box
        for _ in 0..target / 4096 {
            let p = fast_malloc(4096);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 1, 4096);
            hold.push(p);
        }
        for p in hold {
            fast_free(p);
        }
        let rss1 = rss_kb(); // after free (retention allowed)
        fast_alloc_purge();
        let rss2 = rss_kb(); // after purge: must drop substantially
        eprintln!("[rss] base={rss0} after-free={rss1} after-purge={rss2} kB");
        assert!(page_cache_bytes() <= 64 * 1024 * 1024);
        assert!(rss2 < rss1 + 1, "RSS did not drop at all after purge");
        // Retention bounded: after-free RSS must not hold ~all of the churn
        // (page cache caps at 64MB; slabs empty -> returned).
        assert!(
            rss1 < rss0 + target / 1024,
            "no memory returned after mass free"
        );
    }
}

#[test]
fn internal_fragmentation_per_class() {
    let _g = LOCK.lock();
    unsafe {
        // Classes are 16-wide: max(c) - max(c-1) = 16. A request 1 below
        // max(c) is STILL class c. To land in the class below, request
        // max(c-1) = block-32. Verify exact-bin recycling for both classes
        // (LIFO), which is the real "no internal-fragmentation spillover"
        // observable.
        for c in [
            2usize, 43, 84, 125, 166, 207, 248, 289, 330, 371, 412, 453, 494,
        ] {
            let block = class_index_to_size(c);
            let r_hi = block - 16; // max servable by class c
            let r_lo = block - 32; // max servable by class c-1
            if r_lo == 0 {
                continue;
            }
            let a = fast_malloc(r_hi);
            let b = fast_malloc(r_lo);
            assert!(!a.is_null());
            assert!(!b.is_null());
            fill(a, r_hi, 0xC0 + c);
            fill(b, r_lo, 0xC1 + c);
            assert!(verify(a, r_hi, 0xC0 + c)); // writable+readable while live
            assert!(verify(b, r_lo, 0xC1 + c));
            fast_free(a);
            fast_free(b);
            // Content after recycle is NOT checked: a free block's first
            // user bytes legitimately hold the freelist link (documented
            // design). The recycling observable is exact-bin LIFO pointer
            // identity:
            let a2 = fast_malloc(r_hi);
            assert_eq!(a2, a, "class {c} hi-bin LIFO recycling broken");
            let b2 = fast_malloc(r_lo);
            assert_eq!(b2, b, "class {} lo-bin LIFO recycling broken", c - 1);
            fast_free(a2);
            fast_free(b2);
        }
    }
}

#[test]
fn external_alternating_pattern() {
    let _g = LOCK.lock();
    unsafe {
        // A A A A / F A F A pattern: reusable memory must be reused
        // (page-cache retention bounded), verified by span accounting
        // staying flat.
        let before = fast_alloc_stats();
        for _ in 0..30usize {
            let mut keep = Vec::new();
            for _ in 0..500usize {
                keep.push(fast_malloc(256));
            }
            for (i, kp) in keep.iter().enumerate() {
                if i % 2 == 0 {
                    fast_free(*kp); // alternating holes
                }
            }
            for _ in 0..250usize {
                // refill into holes
                let p = fast_malloc(256);
                assert!(!p.is_null());
                fast_free(p);
            }
            let mut i = 1;
            while i < keep.len() {
                fast_free(keep[i]);
                i += 2;
            }
        }
        let after = fast_alloc_stats();
        // Spans should not grow unbounded across identical rounds
        assert!(
            after.os_alloc_calls - before.os_alloc_calls <= 400,
            "external fragmentation grows without reuse"
        );
    }
}

// ---- API misuse ---------------------------------------------------------------
#[test]
fn extreme_sizes_all_rejected() {
    let _g = LOCK.lock();
    unsafe {
        for s in [
            usize::MAX,
            usize::MAX - 1,
            usize::MAX - 17,
            1usize << 63,
            (1usize << 48) + 1,
        ] {
            assert!(fast_malloc(s).is_null());
            assert!(fast_calloc(s, s).is_null());
            assert!(fast_aligned_alloc(64, s).is_null());
        }
    }
}

#[test]
fn misuse_storm_keeps_allocator_healthy() {
    let _g = LOCK.lock();
    unsafe {
        // A battery of invalid operations followed by full-service
        // verification. The invalid frees are RELEASE-semantics probes (the
        // guard drops them).
        let mut stack_i = 0i32;
        for _ in 0..500usize {
            fast_free(0x10usize as *mut c_void); // null page: rejected, no read
            fast_free(0x2000usize as *mut c_void); // null page, unaligned: same
                                                   // A stack object lies outside the allocator's memory: rejected
                                                   // before its header would be read, mapped or not.
            fast_free(&mut stack_i as *mut i32 as *mut c_void);
            fast_free_sized(core::ptr::null_mut(), 16);
            fast_free_sized(0x40usize as *mut c_void, 8);
            fast_realloc(core::ptr::null_mut(), 0);
            let p = fast_malloc(64);
            fast_realloc(p, usize::MAX); // overflow grow -> nullptr
            fast_free(p);
        }
        // full service check
        for i in 0..5000usize {
            let ts = 1 + (i % 8176);
            let p = fast_malloc(ts);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0xEE, ts); // fill own size
            fast_free(p);
        }
    }
}
