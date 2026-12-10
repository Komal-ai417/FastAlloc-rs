//! Port of `tests/audit/test_audit_functional.cpp` — the FastAlloc
//! functional correctness test matrix.
//!
//! Every size-class boundary N-1/N/N+1, powers of 2 +/-1, tiny..huge,
//! alignment matrix, realloc semantics, zero-size, usable-image writes.
//!
//! The C++ audit suite is registered for every configuration EXCEPT
//! `FASTALLOC_DEBUG` (its heavy tiers are calibrated for release
//! semantics); the same gate applies here via the `debug-mode` feature.
#![cfg(not(feature = "debug-mode"))]

mod common;

use common::{fill, verify, AuditLock};
use core::ffi::c_void;
use fastalloc::{
    classes::{class_index_to_size, NUM_SIZE_CLASSES},
    fast_aligned_alloc, fast_alloc_stats, fast_calloc, fast_free, fast_malloc, fast_realloc,
};

static LOCK: AuditLock = AuditLock::new();

// ---- every size-class boundary: N-1, N, N+1 for all classes -------------
#[test]
fn all_class_boundaries_n_minus_1_n_plus_1() {
    let _g = LOCK.lock();
    unsafe {
        // Class c serves block (c+1)*16; request r maps to class
        // (r+16-1)>>4. Boundaries that matter: r where the class CHANGES.
        for c in 1..NUM_SIZE_CLASSES {
            let block = class_index_to_size(c); // (c+1)*16
            for r in [block - 17, block - 16, block - 15] {
                if r == 0 || r > 8176 {
                    continue;
                }
                let p = fast_malloc(r);
                assert!(!p.is_null(), "r={r}");
                assert_eq!(p as usize & 15, 0, "16-alignment r={r}");
                fill(p, r, r);
                fast_free(p);
            }
        }
    }
}

// ---- exhaustive every request size 1..8176 (the full small domain) ------
#[test]
fn every_small_size_exhaustive() {
    let _g = LOCK.lock();
    unsafe {
        let seed = 7usize;
        for r in 1..=8176usize {
            let p = fast_malloc(r);
            assert!(!p.is_null(), "r={r}");
            fill(p, r, seed + r);
            assert!(verify(p, r, seed + r));
            fast_free(p);
        }
    }
}

// ---- powers of two +/- 1, small and large -------------------------------
#[test]
fn powers_of_two_and_neighbours() {
    let _g = LOCK.lock();
    unsafe {
        for e in 0..=21usize {
            let base = 1usize << e;
            for r in [base - 1, base, base + 1] {
                if r == 0 {
                    continue;
                }
                let p = fast_malloc(r);
                assert!(!p.is_null(), "r={r}");
                fill(p, r, 0xE0 + e);
                fast_free(p);
            }
        }
    }
}

// ---- tiny/medium/large/huge ---------------------------------------------
#[test]
fn size_regimes() {
    let _g = LOCK.lock();
    unsafe {
        let sizes = [
            1usize,
            2,
            3,
            15,
            16,
            17,
            31,
            32,
            100,
            1000,
            4095,
            4096,
            8176,
            8177,
            16384,
            65536,
            1 << 20,
            (1 << 20) + 1,
            4 << 20,
            16 << 20,
        ];
        for r in sizes {
            let p = fast_malloc(r);
            assert!(!p.is_null(), "r={r}");
            // Touch first and last byte (mapping + bounds). Sequential: for
            // r==1 the two stores hit the same byte, so verify after each.
            let c = p as *mut u8;
            *c.add(0) = 0x11;
            assert_eq!(*c.add(0), 0x11);
            *c.add(r - 1) = 0x22;
            assert_eq!(*c.add(r - 1), 0x22);
            fast_free(p);
        }
    }
}

// ---- repeated allocate/free (same pointer reuse) ------------------------
#[test]
fn repeated_alloc_free_same_pointer() {
    let _g = LOCK.lock();
    unsafe {
        let mut first: *mut c_void = core::ptr::null_mut();
        for i in 0..10000i32 {
            let p = fast_malloc(128);
            assert!(!p.is_null());
            if i == 0 {
                first = p;
            } else if i < 64 {
                assert_eq!(p, first, "LIFO recycling expected, i={i}");
            }
            fill(p, 128, i as usize);
            fast_free(p);
        }
    }
}

// ---- allocate without free (leak-only, no crash; stats live grows) ------
#[test]
fn allocate_without_free() {
    let _g = LOCK.lock();
    unsafe {
        let before = fast_alloc_stats();
        let mut keep = Vec::new();
        for i in 0..5000usize {
            keep.push(fast_malloc(64 + (i % 512)));
        }
        let after = fast_alloc_stats();
        assert!(after.current_live_blocks > before.current_live_blocks);
        for p in keep {
            fast_free(p);
        }
    }
}

// ---- free in arbitrary orders (fixed-seed permutations) -----------------
#[test]
fn free_arbitrary_orders() {
    let _g = LOCK.lock();
    unsafe {
        for seed in [1usize, 2, 3] {
            let mut ptrs = Vec::new();
            for _ in 0..2048usize {
                ptrs.push(fast_malloc(96));
            }
            // Fisher-Yates with seed
            let mut s = seed;
            let mut i = ptrs.len();
            while i > 1 {
                i -= 1;
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let j = (s >> 33) % (i + 1);
                ptrs.swap(i, j);
            }
            for p in ptrs {
                fast_free(p);
            }
        }
    }
}

// ---- alignment matrix: default + every supported power of two -----------
#[test]
fn alignment_matrix_all_powers() {
    let _g = LOCK.lock();
    unsafe {
        let mut a = 2usize;
        while a <= 4096 {
            for r in [1usize, 17, 100, 8176, 8192, 1 << 20] {
                let p = fast_aligned_alloc(a, r);
                assert!(!p.is_null(), "a={a} r={r}");
                assert_eq!(p as usize & (a - 1), 0, "a={a}");
                fill(p, r, a + r);
                fast_free(p);
            }
            a *= 2;
        }
        // default alignment: every returned pointer 16-aligned
        let mut r = 1usize;
        while r <= 2048 {
            let p = fast_malloc(r);
            assert!(!p.is_null());
            assert_eq!(p as usize & 15, 0);
            fast_free(p);
            let q = fast_malloc(r + 8176);
            assert!(!q.is_null());
            assert_eq!(q as usize & 15, 0);
            fast_free(q);
            r = r * 3 + 7;
        }
    }
}

// ---- invalid alignments rejected ----------------------------------------
#[test]
fn invalid_alignment_rejected() {
    let _g = LOCK.lock();
    unsafe {
        for a in [0usize, 3, 5, 12, 24, 100, 4095, 8192, 1 << 20] {
            assert!(fast_aligned_alloc(a, 64).is_null(), "a={a}");
        }
    }
}

// ---- alignment x size-class boundary combinations ----------------------
#[test]
fn alignment_times_class_boundaries() {
    let _g = LOCK.lock();
    unsafe {
        for a in [16usize, 32, 64, 128, 256, 512, 1024, 2048, 4096] {
            for c in [1usize, 2, 15, 16, 31, 32, 255, 256, 511] {
                let block = class_index_to_size(c);
                for r in [block - 15, block] {
                    let p = fast_aligned_alloc(a, r);
                    assert!(!p.is_null());
                    assert_eq!(p as usize & (a - 1), 0);
                    fill(p, r, a * 100 + c);
                    fast_free(p);
                }
            }
        }
    }
}

// ---- realloc full semantics --------------------------------------------
#[test]
fn realloc_semantics_matrix() {
    let _g = LOCK.lock();
    unsafe {
        // realloc(NULL, n) == malloc(n)
        let mut p = fast_realloc(core::ptr::null_mut(), 100);
        assert!(!p.is_null());
        fill(p, 100, 1);
        // realloc(p, 0) == free(p), returns null
        assert!(fast_realloc(p, 0).is_null());
        // grow in place / grow with move / shrink / repeated
        p = fast_malloc(64);
        fill(p, 64, 2);
        p = fast_realloc(p, 128);
        assert!(!p.is_null());
        assert!(verify(p, 64, 2), "grow must preserve prefix");
        p = fast_realloc(p, 32);
        assert!(!p.is_null());
        assert!(verify(p, 32, 2), "shrink must preserve prefix");
        for i in 0..100usize {
            let ns = 16 + (i * 37 % 8000);
            p = fast_realloc(p, ns);
            assert!(!p.is_null());
            p = fast_realloc(p, ns / 2 + 1);
            assert!(!p.is_null());
        }
        fast_free(p);
        // realloc across size classes: small->large->small
        p = fast_malloc(100);
        fill(p, 100, 3);
        p = fast_realloc(p, 1 << 20);
        assert!(!p.is_null());
        assert!(verify(p, 100, 3), "small->large must preserve");
        p = fast_realloc(p, 50);
        assert!(!p.is_null());
        assert!(verify(p, 50, 3), "large->small must preserve");
        fast_free(p);
        // realloc preserving old contents to the min(old,new) on EVERY path
        for old in [64usize, 1024, 8176, 1 << 20] {
            for ns in [32usize, old / 2, old, old * 2, old + 4096] {
                if ns == 0 {
                    continue;
                }
                let b = fast_malloc(old);
                assert!(!b.is_null());
                fill(b, old, 0x5EED);
                let np = fast_realloc(b, ns);
                assert!(!np.is_null());
                let chk = old.min(ns);
                assert!(verify(np, chk, 0x5EED), "old={old} new={ns}");
                fast_free(np);
            }
        }
    }
}

// ---- zero-size semantics ------------------------------------------------
#[test]
fn zero_size_unique_pointers() {
    let _g = LOCK.lock();
    unsafe {
        // Distinctness is guaranteed among LIVE allocations; a freed pointer
        // may legitimately be recycled (glibc does the same). Hold 1000 live.
        let mut uniq = std::collections::HashSet::new();
        let mut hold = Vec::with_capacity(1000);
        for _ in 0..1000usize {
            let p = fast_malloc(0);
            assert!(!p.is_null());
            assert!(uniq.insert(p as usize), "live malloc(0) must be unique");
            hold.push(p);
        }
        for p in hold {
            fast_free(p);
        }
        // calloc zero forms also give distinct live pointers
        let q = fast_calloc(0, 8);
        assert!(!q.is_null());
        let r = fast_calloc(8, 0);
        assert!(!r.is_null());
        assert_ne!(q, r);
        fast_free(q);
        fast_free(r);
    }
}

// ---- calloc zeroing + overflow ------------------------------------------
#[test]
fn calloc_zero_and_overflow() {
    let _g = LOCK.lock();
    unsafe {
        let p = fast_calloc(1000, 8);
        assert!(!p.is_null());
        let c = p as *const u8;
        for i in 0..8000usize {
            assert_eq!(*c.add(i), 0);
        }
        fast_free(p);
        assert!(fast_calloc(usize::MAX, 2).is_null());
        assert!(fast_calloc(2, usize::MAX).is_null());
        assert!(fast_calloc(usize::MAX / 2, 3).is_null());
    }
}

// ---- huge sizes / SIZE_MAX neighbourhood ---------------------------------
//
// Two distinct regimes, asserted differently ON PURPOSE:
//
//  (a) Arithmetic-overflow neighbourhood: the header+size computation wraps
//      and the overflow guards reject the request BEFORE any OS call.
//
//  (b) Huge-but-mappable sizes: whether the OS accepts a multi-TiB
//      *reservation* is kernel policy, not an allocator property. Instead
//      assert the environment-independent invariants: every return is either
//      null or a plausible 16-aligned block; realloc ownership is correct
//      EITHER way; and the allocator stays fully serviceable afterwards.
#[test]
fn huge_and_overflow_sizes() {
    let _g = LOCK.lock();
    unsafe {
        // (a) overflow guards: must be rejected unconditionally
        for s in [usize::MAX, usize::MAX - 1, usize::MAX - 16] {
            assert!(fast_malloc(s).is_null(), "s={s}");
            assert!(fast_realloc(core::ptr::null_mut(), s).is_null());
            let p = fast_malloc(64);
            assert!(!p.is_null());
            assert!(fast_realloc(p, s).is_null()); // original preserved
            fast_free(p);
        }
        // (b) huge-but-mappable: outcome is OS policy; assert the invariants
        for s in [
            1usize << 40,
            (1usize << 47) + 4096,
            1usize << 48,
            usize::MAX / 2,
        ] {
            let p = fast_malloc(s);
            if !p.is_null() {
                assert_eq!(p as usize % 16, 0);
                fast_free(p);
            }
            let r = fast_realloc(core::ptr::null_mut(), s); // malloc-equivalent
            if !r.is_null() {
                assert_eq!(r as usize % 16, 0);
                fast_free(r);
            }
            let q = fast_malloc(64);
            assert!(!q.is_null());
            let moved = fast_realloc(q, s);
            if !moved.is_null() {
                // Successful move: q was already consumed by realloc. Free
                // the NEW block -- freeing q here would be a double free.
                assert_eq!(moved as usize % 16, 0);
                fast_free(moved);
            } else {
                fast_free(q); // failed realloc preserved the original
            }
            // Allocator fully serviceable afterwards
            let v = fast_malloc(256);
            assert!(!v.is_null());
            fill(v, 256, 77);
            assert!(verify(v, 256, 77));
            fast_free(v);
        }
    }
}

// ---- full usable image writable for every class -------------------------
#[test]
fn full_usable_image_writable() {
    let _g = LOCK.lock();
    unsafe {
        for c in 1..NUM_SIZE_CLASSES {
            let block = class_index_to_size(c);
            let req_hi = block - 16; // max release-servable request
            for r in [req_hi, req_hi - 1] {
                if r == 0 {
                    continue;
                }
                let p = fast_malloc(r);
                assert!(!p.is_null());
                fill(p, r, c);
                assert!(verify(p, r, c));
                fast_free(p);
            }
        }
    }
}
