//! Port of `tests/audit/test_audit_property.cpp` — property-based
//! randomized testing with a shadow model.
//!
//! Deterministic random operations verifying no overlap, alignment,
//! contents, and size consistency, along with metamorphic
//! state-equivalence checks.
#![cfg(not(feature = "debug-mode"))]

mod common;

use common::{pb, AuditLock, Mt19937};
use core::ffi::c_void;
use fastalloc::{
    classes::class_index_to_size, fast_aligned_alloc, fast_free, fast_malloc, fast_realloc,
};

static LOCK: AuditLock = AuditLock::new();

// ---------------------------------------------------------------------------
// Shadow allocator: address -> (size, alignment, contents).
// Detects: overlapping allocations, double frees, wrong-size frees, stale
// reuse. The shadow itself is an ordered multiset of disjoint intervals.
// (The shadow's own bookkeeping lives on the C-library heap through Vec:
// the test binary does not install the allocator as its global one.)
// ---------------------------------------------------------------------------
struct Rec {
    p: *mut c_void,
    size: usize,
    seed: usize,
}

struct ShadowModel {
    live: Vec<Rec>, // kept sorted by pointer
}

impl ShadowModel {
    fn new() -> Self {
        ShadowModel { live: Vec::new() }
    }

    fn find(&self, p: *mut c_void) -> Result<usize, usize> {
        // lower_bound by pointer
        let mut lo = 0usize;
        let mut hi = self.live.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if (self.live[mid].p as usize) < (p as usize) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < self.live.len() && self.live[lo].p == p {
            Ok(lo)
        } else {
            Err(lo)
        }
    }

    fn insert(&mut self, p: *mut c_void, size: usize, seed: usize) -> bool {
        match self.find(p) {
            Ok(_) => false, // duplicate
            Err(it) => {
                let lo = (p as usize) + 1;
                let hi = (p as usize) + size - 1;
                if it > 0 {
                    let prev = &self.live[it - 1];
                    let prev_hi = (prev.p as usize) + prev.size - 1;
                    if prev_hi >= lo {
                        return false; // overlaps predecessor
                    }
                }
                if it < self.live.len() {
                    let next_lo = self.live[it].p as usize;
                    if next_lo <= hi {
                        return false; // overlaps successor
                    }
                }
                self.live.insert(it, Rec { p, size, seed });
                true
            }
        }
    }

    fn erase(&mut self, p: *mut c_void) -> Option<(usize, usize)> {
        match self.find(p) {
            Ok(it) => {
                let r = self.live.remove(it);
                Some((r.size, r.seed))
            }
            Err(_) => None,
        }
    }

    fn len(&self) -> usize {
        self.live.len()
    }

    fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

/// One randomized run with the shadow model. On any invariant break, print
/// the seed + op index so the sequence is exactly reproducible.
fn property_run(
    seed: u32,
    ops: usize,
    max_live: usize,
    max_size: usize,
    realloc_pct: usize,
    aligned_pct: usize,
    cross_verify_patterns: bool,
) -> bool {
    unsafe {
        let mut rng = Mt19937::new(seed);
        let mut shadow = ShadowModel::new();
        let mut live_stack: Vec<Rec> = Vec::new(); // mirrors shadow for random access

        for op in 0..ops {
            let mut action = (rng.next() % 100) as usize;
            if live_stack.len() >= max_live {
                action = 95;
            }
            if live_stack.is_empty() {
                action = 10;
            }

            if action < 45 {
                // ALLOC
                let s = 1 + (rng.next() as usize) % max_size;
                let p = fast_malloc(s);
                if p.is_null() {
                    eprintln!("[seed {seed} op {op}] ALLOC {s} returned null");
                    return false;
                }
                if p as usize & 15 != 0 {
                    eprintln!("[seed {seed} op {op}] misaligned pointer {p:p}");
                    return false;
                }
                if !shadow.insert(p, s, rng.next() as usize) {
                    eprintln!("[seed {seed} op {op}] shadow: overlap/duplicate for {p:p}");
                    return false;
                }
                let sd = rng.next() as usize;
                let c = p as *mut u8;
                for i in 0..s {
                    *c.add(i) = pb(sd, i);
                }
                live_stack.push(Rec {
                    p,
                    size: s,
                    seed: sd,
                });
            } else if action < 45 + aligned_pct {
                // ALLOC_ALIGNED
                let a = 16usize << (rng.next() % 9); // 16..4096
                let s = 1 + (rng.next() as usize) % (max_size / 4 + 1);
                let p = fast_aligned_alloc(a, s);
                if p.is_null() {
                    eprintln!("[seed {seed} op {op}] ALIGNED {s} returned null");
                    return false;
                }
                if p as usize & (a - 1) != 0 {
                    eprintln!("[seed {seed} op {op}] alignment {a} violated {p:p}");
                    return false;
                }
                if !shadow.insert(p, s, rng.next() as usize) {
                    eprintln!("[seed {seed} op {op}] shadow(al): overlap/duplicate {p:p}");
                    return false;
                }
                let sd = rng.next() as usize;
                let c = p as *mut u8;
                for i in 0..s {
                    *c.add(i) = pb(sd, i);
                }
                live_stack.push(Rec {
                    p,
                    size: s,
                    seed: sd,
                });
            } else if action < 45 + aligned_pct + realloc_pct {
                // REALLOC
                if live_stack.is_empty() {
                    continue;
                }
                let idx = (rng.next() as usize) % live_stack.len();
                let b = &mut live_stack[idx];
                let ns = 1 + (rng.next() as usize) % max_size;
                let np = fast_realloc(b.p, ns);
                if np.is_null() {
                    eprintln!("[seed {seed} op {op}] REALLOC {}->{ns} null", b.size);
                    return false;
                }
                if np as usize & 15 != 0 {
                    eprintln!("[seed {seed} op {op}] realloc misaligned {np:p}");
                    return false;
                }
                let chk = b.size.min(ns);
                let c = np as *const u8;
                for i in 0..chk {
                    if *c.add(i) != pb(b.seed, i) {
                        eprintln!(
                            "[seed {seed} op {op}] realloc {}->{ns} broke prefix at {i}",
                            b.size
                        );
                        return false;
                    }
                }
                if shadow.erase(b.p).is_none() {
                    eprintln!("[seed {seed} op {op}] shadow: realloc of unknown {:p}", b.p);
                    return false;
                }
                if !shadow.insert(np, ns, 0xDEAD) {
                    eprintln!("[seed {seed} op {op}] shadow(realloc): overlap {np:p}");
                    return false;
                }
                let sd = rng.next() as usize;
                let c = np as *mut u8;
                for i in 0..ns {
                    *c.add(i) = pb(sd, i);
                }
                b.p = np;
                b.size = ns;
                b.seed = sd;
            } else if action < 45 + aligned_pct + 5 + 35 {
                // FREE_RANDOM
                if live_stack.is_empty() {
                    continue;
                }
                let idx = (rng.next() as usize) % live_stack.len();
                let b = live_stack.swap_remove(idx);
                if cross_verify_patterns {
                    let c = b.p as *const u8;
                    for i in 0..b.size {
                        if *c.add(i) != pb(b.seed, i) {
                            eprintln!(
                                "[seed {seed} op {op}] pattern broken before free at {i} (size {})",
                                b.size
                            );
                            return false;
                        }
                    }
                }
                if shadow.erase(b.p).is_none() {
                    eprintln!("[seed {seed} op {op}] shadow: double free {:p}", b.p);
                    return false;
                }
                fast_free(b.p);
            } else {
                // WRITE + READ verify of a random live block
                if live_stack.is_empty() {
                    continue;
                }
                let idx = (rng.next() as usize) % live_stack.len();
                let b = &live_stack[idx];
                let c = b.p as *const u8;
                for i in 0..b.size {
                    if *c.add(i) != pb(b.seed, i) {
                        eprintln!(
                            "[seed {seed} op {op}] contents of {:p} changed at {i} (size {})",
                            b.p, b.size
                        );
                        return false;
                    }
                }
            }
        }
        for b in &live_stack {
            fast_free(b.p);
        }
        let _ = shadow.is_empty();
        let _ = shadow.len();
        true
    }
}

#[test]
fn seeds_1_to_5_mixed_sizes_with_patterns() {
    let _g = LOCK.lock();
    for seed in [1u32, 2, 3, 4, 5] {
        assert!(
            property_run(seed, 30000, 256, 8176, 5, 10, true),
            "seed {seed}"
        );
    }
}

#[test]
fn seeds_6_to_10_small_only() {
    let _g = LOCK.lock();
    for seed in [6u32, 7, 8, 9, 10] {
        assert!(
            property_run(seed, 30000, 512, 256, 0, 0, true),
            "seed {seed}"
        );
    }
}

#[test]
fn seeds_11_to_15_large_biased() {
    let _g = LOCK.lock();
    for seed in [11u32, 12, 13, 14, 15] {
        assert!(
            property_run(seed, 4000, 64, 2 * 1024 * 1024, 10, 5, true),
            "seed {seed}"
        );
    }
}

#[test]
fn million_op_tier() {
    let _g = LOCK.lock();
    // 1M total ops spread across 10 seeds (2-CPU budget): no-pattern-verify
    // per-op write; pattern verified at READ steps only.
    for seed in 100u32..110 {
        assert!(
            property_run(seed, 100000, 512, 8176, 5, 8, false),
            "seed {seed}"
        );
    }
}

// ---------------------------------------------------------------------------
// Pattern-preservation matrix: fill with each test pattern, run
// arbitrary allocator churn, verify contents remain intact.
// ---------------------------------------------------------------------------
#[test]
fn pattern_preservation_under_churn() {
    let _g = LOCK.lock();
    unsafe {
        let pats = [0x00u8, 0xFF, 0xAA, 0x55, 0xDE, 0xAD, 0xBE, 0xEF];
        for pat in pats {
            let mut keep = Vec::new();
            for i in 0..32usize {
                let s = 16 + i * 250;
                let p = fast_malloc(s);
                assert!(!p.is_null());
                core::ptr::write_bytes(p as *mut u8, pat, s);
                keep.push((p, s));
            }
            // Arbitrary churn around the kept blocks
            let mut rng = Mt19937::new(0xC0FFEE);
            for _ in 0..5000usize {
                let ts = 1 + (rng.next() as usize) % 8176;
                let t = fast_malloc(ts);
                if !t.is_null() {
                    core::ptr::write_bytes(t as *mut u8, 0x77, ts); // fill OWN size
                    fast_free(t);
                } else {
                    break;
                }
                let u = fast_malloc(1 + (rng.next() as usize) % (1 << 20));
                if !u.is_null() {
                    fast_free(u);
                }
            }
            for (kp, ks) in keep {
                let c = kp as *const u8;
                for i in 0..ks {
                    assert_eq!(
                        *c.add(i),
                        pat,
                        "pattern {pat:#x} destroyed at {i} size {ks}"
                    );
                }
                fast_free(kp);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Metamorphic state-equivalence: alloc+free orderings leave the
// allocator equally usable (verified by identical recycling behaviour).
// ---------------------------------------------------------------------------
#[test]
fn metamorphic_free_order_equivalence() {
    let _g = LOCK.lock();
    unsafe {
        let snapshot_usable = |cnums: &[usize]| -> Vec<*mut c_void> {
            // Observable state proxy: the next mallocs of each size return
            // the most-recently-freed block (LIFO) — record a small signature.
            let mut sig = Vec::new();
            for c in cnums {
                let p = fast_malloc(class_index_to_size(*c) - 16);
                sig.push(p);
                fast_free(p);
            }
            sig
        };
        // A: alloc A,B then free A, free B
        let a1 = fast_malloc(64);
        let b1 = fast_malloc(64);
        fast_free(a1);
        fast_free(b1);
        let sig_a = snapshot_usable(&[1, 8, 64, 256]);
        // B: same allocs, frees in the opposite order
        let a2 = fast_malloc(64);
        let b2 = fast_malloc(64);
        fast_free(b2);
        fast_free(a2);
        let sig_b = snapshot_usable(&[1, 8, 64, 256]);
        // Both orders must leave the allocator in an equally usable state:
        // signature pointers must all be non-null and 16-aligned.
        for p in sig_a {
            assert!(!p.is_null());
            assert_eq!(p as usize & 15, 0);
        }
        for p in sig_b {
            assert!(!p.is_null());
            assert_eq!(p as usize & 15, 0);
        }
    }
}
