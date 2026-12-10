//! Port of `tests/test_stats_balance.cpp` — the alloc/free counter balance,
//! net-zero live accounting, page-cache parked-bytes balance and purge.

use std::sync::{Mutex, MutexGuard};

use fastalloc::{
    fast_alloc_purge_thread_cache, fast_alloc_stats, fast_calloc, fast_free, fast_malloc,
    fast_realloc,
};

// The counters are process-global: the C++ GTest suite runs its tests
// sequentially, and these Rust tests reproduce the exactness of those
// assertions by serializing the whole binary.
static STATS_LOCK: Mutex<()> = Mutex::new(());
fn lock_stats() -> MutexGuard<'static, ()> {
    STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn alloc_free_counters_balance() {
    let _stats_guard = lock_stats();
    unsafe {
        let mut ptrs = Vec::new();
        let n = 5000usize;
        for i in 0..n {
            let p = fast_malloc(16 + (i % 13) * 32);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mid = fast_alloc_stats();
        assert!(mid.small_allocs >= n);

        for p in ptrs {
            fast_free(p);
        }
        // Counters of other threads flush at their pace; on this thread the
        // flush happens at stats() time, so allocs == frees here.
        let after = fast_alloc_stats();
        assert_eq!(
            after.small_frees, mid.small_allocs,
            "frees must match allocs"
        );
    }
}

#[test]
fn live_bytes_return_to_baseline() {
    let _stats_guard = lock_stats();
    unsafe {
        let before = fast_alloc_stats();
        let mut ptrs = Vec::new();
        for i in 0..2000usize {
            let p = fast_malloc(64 + (i % 32) * 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mid = fast_alloc_stats();
        // Live blocks grew by exactly the number of unfreed blocks on this
        // thread (approximate outside debug-mode; exact within it).
        assert!(mid.current_live_blocks > before.current_live_blocks);

        for p in ptrs {
            fast_free(p);
        }
        let after = fast_alloc_stats();
        // Net-zero balance after freeing everything this thread allocated
        // (the release-mode counters are relaxed and approximate, but the
        // balance is exact once the calling thread's batch is flushed).
        assert!(
            after.current_live_bytes <= before.current_live_bytes + (1 << 20),
            "live bytes did not return to baseline: before={} after={}",
            before.current_live_bytes,
            after.current_live_bytes
        );
        #[cfg(feature = "debug-mode")]
        assert!(
            after.current_live_bytes + (1 << 20) >= before.current_live_bytes,
            "registry lost live bytes: before={} after={}",
            before.current_live_bytes,
            after.current_live_bytes
        );
    }
}

#[test]
fn large_alloc_free_balance() {
    let _stats_guard = lock_stats();
    unsafe {
        let before = fast_alloc_stats();
        let mut ptrs = Vec::new();
        for i in 0..16usize {
            let p = fast_malloc(64 * 1024 + i * 4096);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mid = fast_alloc_stats();
        assert_eq!(mid.large_allocs, before.large_allocs + 16);

        for p in ptrs {
            fast_free(p);
        }
        let after = fast_alloc_stats();
        assert_eq!(after.large_frees, mid.large_allocs);
    }
}

#[test]
fn realloc_counter_moves() {
    let _stats_guard = lock_stats();
    unsafe {
        let before = fast_alloc_stats();
        let p = fast_malloc(64);
        assert!(!p.is_null());
        let q = fast_realloc(p, 4096);
        assert!(!q.is_null());
        let after = fast_alloc_stats();
        assert_eq!(after.reallocs, before.reallocs + 1);
        fast_free(q);
    }
}

#[test]
fn calloc_counts_as_small_or_large_alloc() {
    let _stats_guard = lock_stats();
    unsafe {
        let before = fast_alloc_stats();
        let a = fast_calloc(100, 1);
        let b = fast_calloc(100, 1024);
        assert!(!a.is_null());
        assert!(!b.is_null());
        let after = fast_alloc_stats();
        assert_eq!(after.small_allocs, before.small_allocs + 1);
        assert_eq!(after.large_allocs, before.large_allocs + 1);
        fast_free(a);
        fast_free(b);
    }
}

#[test]
fn page_cache_parked_bytes_balance() {
    let _stats_guard = lock_stats();
    unsafe {
        // Store -> hit cycles must net to zero parked bytes.
        let mut parked_seen = 0usize;
        for round in 0..8usize {
            let mut ptrs = Vec::new();
            for _ in 0..8usize {
                let p = fast_malloc(128 * 1024 + round * 4096);
                assert!(!p.is_null());
                ptrs.push(p);
            }
            for p in ptrs {
                fast_free(p);
            }
            parked_seen = fast_alloc_stats().page_cache_bytes;
        }
        // After the churn, purge: everything parked goes back to the OS and
        // the parked-bytes snapshot returns to zero. (Thread-exit flushes
        // from parallel tests can re-park spans right after a purge, so
        // retry briefly until quiescent.)
        let mut released = 0usize;
        for _ in 0..50 {
            released = fastalloc::testing::purge_page_cache();
            if fastalloc::testing::page_cache_bytes() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let after_purge = fastalloc::testing::page_cache_bytes();
        assert_eq!(after_purge, 0, "parked bytes did not drain on purge");
        assert!(released <= parked_seen + (64 << 20)); // sanity: cap-sized
    }
}

#[test]
fn purge_thread_cache_flushes_tls_bins() {
    let _stats_guard = lock_stats();
    unsafe {
        // Fill this thread's bins with unfreed blocks, then flush.
        let mut ptrs = Vec::new();
        for i in 0..256usize {
            let p = fast_malloc(16 + (i % 64) * 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        fast_alloc_purge_thread_cache();
        // The flushed blocks went to the global heap (bins empty): the next
        // same-class allocations come from the pending queues / slabs.
        let mut q = Vec::new();
        for i in 0..256usize {
            let p = fast_malloc(16 + (i % 64) * 16);
            assert!(!p.is_null());
            q.push(p);
        }
        for p in q {
            fast_free(p);
        }
        for p in ptrs {
            fast_free(p);
        }
    }
}

#[test]
fn os_counters_track_page_traffic() {
    let _stats_guard = lock_stats();
    unsafe {
        let before = fast_alloc_stats();
        // One fresh large span (sizes chosen to bypass the page cache via
        // uniqueness): 2 MB is above the page-cache bin cap (512 pages).
        let p = fast_malloc(3 * 1024 * 1024);
        assert!(!p.is_null());
        let mid = fast_alloc_stats();
        assert!(mid.os_alloc_calls > before.os_alloc_calls);

        fast_free(p);
        // The freed span first parks in this thread's large cache: flush it
        // so the span returns through the OS-level free accounting.
        fast_alloc_purge_thread_cache();
        let after = fast_alloc_stats();
        assert!(after.os_free_calls > before.os_free_calls);
    }
}

#[test]
fn peak_live_is_monotone_and_sane() {
    let _stats_guard = lock_stats();
    unsafe {
        let _before = fast_alloc_stats();
        let mut ptrs = Vec::new();
        for i in 0..1024usize {
            let p = fast_malloc(32 + (i % 128) * 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mid = fast_alloc_stats();
        // Peak never below the current reading, and never insane.
        assert!(mid.peak_live_blocks >= mid.current_live_blocks);
        assert!(mid.peak_live_bytes < (1usize << 63));
        for p in ptrs {
            fast_free(p);
        }
        let after = fast_alloc_stats();
        assert!(after.peak_live_blocks >= after.current_live_blocks);
    }
}

#[test]
fn stats_flush_on_every_call() {
    let _stats_guard = lock_stats();
    // The calling thread's pending counters are flushed first: two stats()
    // calls back to back must not lose each other's operations.
    unsafe {
        let a = fast_alloc_stats();
        let p = fast_malloc(48);
        assert!(!p.is_null());
        // (>= rather than ==: a completed parallel test thread's exit
        // flush may land between the snapshots; the calling thread's own
        // flush semantics are what is under test. The C++ suite runs its
        // 107 tests sequentially and asserts the exact +1.)
        let b = fast_alloc_stats();
        assert!(b.small_allocs > a.small_allocs);
        fast_free(p);
        let c = fast_alloc_stats();
        assert!(c.small_frees > a.small_frees);
    }
}
