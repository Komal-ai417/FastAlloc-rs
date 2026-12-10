//! Port of `tests/test_large.cpp` — the large (> 8 KB) allocation path:
//! spans, the TLS large cache, the page cache, and in-place realloc.

use fastalloc::{fast_alloc_purge, fast_alloc_stats, fast_free, fast_malloc, fast_realloc};

#[test]
fn basic_large_allocation() {
    unsafe {
        let p = fast_malloc(64 * 1024) as *mut u8;
        assert!(!p.is_null());
        *p = 0x11;
        *p.add(64 * 1024 - 1) = 0x22;
        assert_eq!(*p, 0x11);
        assert_eq!(*p.add(64 * 1024 - 1), 0x22);
        fast_free(p.cast());
    }
}

#[test]
fn large_sizes_across_spans() {
    unsafe {
        for &size in &[
            8193usize,
            16384,
            65536,
            512 * 1024,
            2 * 1024 * 1024,
            4 * 1024 * 1024,
            8 * 1024 * 1024,
        ] {
            let p = fast_malloc(size) as *mut u8;
            assert!(!p.is_null(), "size={size}");
            // touch first and last byte
            *p = (size & 0xFF) as u8;
            *p.add(size - 1) = ((size >> 4) & 0xFF) as u8;
            assert_eq!(*p, (size & 0xFF) as u8);
            assert_eq!(*p.add(size - 1), ((size >> 4) & 0xFF) as u8);
            fast_free(p.cast());
        }
    }
}

#[test]
fn large_allocs_are_distinct() {
    unsafe {
        let mut v = Vec::new();
        for _ in 0..32 {
            let p = fast_malloc(1024 * 1024);
            assert!(!p.is_null());
            v.push(p);
        }
        let unique: std::collections::HashSet<_> = v.iter().collect();
        assert_eq!(unique.len(), v.len());
        for p in v {
            fast_free(p);
        }
    }
}

#[test]
fn large_tls_cache_recycles_spans() {
    unsafe {
        // Free a span and immediately re-allocate: the TLS large cache
        // recycles the same span (same class, equal size).
        let a = fast_malloc(128 * 1024);
        assert!(!a.is_null());
        core::ptr::write_bytes(a.cast::<u8>(), 0x5C, 128 * 1024);
        fast_free(a);
        let b = fast_malloc(128 * 1024);
        assert!(!b.is_null());
        assert_eq!(
            a, b,
            "the freed span did not recycle through the large cache"
        );
        fast_free(b);
    }
}

#[test]
fn page_cache_recycles_spans_across_threads() {
    unsafe {
        // Freed in one thread, reallocated after the thread exits: the
        // global page cache serves the same VA again. The C++ suite runs
        // its cases sequentially, so the original can assert the recycle
        // directly; here the other tests of this binary run in parallel and
        // may consume the span first or push the page cache past its global
        // cap (the span is then evicted to the OS instead of parked). A
        // quiet retry with a purge settles it either way.
        let mut attempt = 0;
        loop {
            fastalloc::testing::purge_page_cache();
            let addr = std::thread::spawn(|| {
                let p = fast_malloc(256 * 1024);
                assert!(!p.is_null());
                let a = p as usize;
                fast_free(p);
                a
            })
            .join()
            .unwrap();
            // Drain a few spans of the same size class: the freed span must
            // be among them.
            let mut cands = Vec::new();
            for _ in 0..12 {
                let q = fast_malloc(256 * 1024);
                assert!(!q.is_null());
                cands.push(q);
            }
            let found = cands.iter().any(|p| *p as usize == addr);
            for p in cands {
                fast_free(p);
            }
            if found {
                return;
            }
            attempt += 1;
            assert!(
                attempt < 50,
                "the freed span did not come back from the page cache"
            );
        }
    }
}

#[test]
fn large_realloc_grow_in_place_or_moves_data() {
    unsafe {
        // A grow across spans preserves data (mremap fast path or copy).
        let mut p = fast_malloc(2 * 1024 * 1024) as *mut u8;
        assert!(!p.is_null());
        for i in 0..4096 {
            *p.add(i) = (i & 0xFF) as u8;
        }
        p = fast_realloc(p.cast(), 6 * 1024 * 1024) as *mut u8;
        assert!(!p.is_null());
        for i in 0..4096 {
            assert_eq!(*p.add(i), (i & 0xFF) as u8);
        }
        fast_free(p.cast());
    }
}

#[test]
fn large_realloc_shrink_releases_pages() {
    unsafe {
        // Shrink a huge span by more than a page: the tail goes back to the
        // OS (mremap shrink on Linux / decommit on Windows), data survives.
        let mut p = fast_malloc(8 * 1024 * 1024) as *mut u8;
        assert!(!p.is_null());
        for i in 0..1024 {
            *p.add(i) = (i & 0xFF) as u8;
        }
        p = fast_realloc(p.cast(), 256 * 1024) as *mut u8;
        assert!(!p.is_null());
        for i in 0..1024 {
            assert_eq!(*p.add(i), (i & 0xFF) as u8);
        }
        fast_free(p.cast());
    }
}

#[test]
fn large_stats_move() {
    unsafe {
        let before = fast_alloc_stats();
        let mut v = Vec::new();
        for _ in 0..4 {
            let p = fast_malloc(64 * 1024);
            assert!(!p.is_null());
            v.push(p);
        }
        // (>= rather than ==: parallel tests in this binary share the
        // process-global counters between the snapshots; the C++ suite
        // runs sequentially and asserts exact deltas.)
        let mid = fast_alloc_stats();
        assert!(mid.large_allocs >= before.large_allocs + 4);
        for p in v {
            fast_free(p);
        }
        let after = fast_alloc_stats();
        assert!(after.large_frees >= before.large_frees + 4);
    }
}

#[test]
fn purge_returns_page_cache_to_os() {
    unsafe {
        // Allocate and free a set of spans, then purge: the cached bytes
        // drop to zero (or were never parked).
        let mut v = Vec::new();
        for _ in 0..16 {
            let p = fast_malloc(128 * 1024);
            assert!(!p.is_null());
            v.push(p);
        }
        for p in v {
            fast_free(p);
        }
        for _ in 0..50 {
            fast_alloc_purge();
            if fastalloc::testing::page_cache_bytes() == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(fastalloc::testing::page_cache_bytes(), 0);
        // The allocator still serves allocations after the purge.
        let q = fast_malloc(1024);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn large_blocks_survive_many_cycles() {
    unsafe {
        // Repeated alloc/touch/free cycles of many spans exercise the
        // page cache's admission, split and eviction paths.
        for _ in 0..32 {
            let mut v = Vec::new();
            for _ in 0..24 {
                let p = fast_malloc(96 * 1024) as *mut u8;
                assert!(!p.is_null());
                *p = 0x77;
                *p.add(96 * 1024 - 1) = 0x88;
                v.push(p);
            }
            for p in v {
                assert_eq!(*p, 0x77);
                assert_eq!(*p.add(96 * 1024 - 1), 0x88);
                fast_free(p.cast());
            }
        }
    }
}

#[test]
fn mixed_small_and_large_interleaved() {
    unsafe {
        for round in 0..64usize {
            let small = fast_malloc(32 + (round % 512));
            let large = fast_malloc(48 * 1024 + round * 4096);
            assert!(!small.is_null());
            assert!(!large.is_null());
            *(small as *mut u8) = 1;
            *(large as *mut u8).add(1000) = 2;
            fast_free(small);
            fast_free(large);
        }
    }
}
