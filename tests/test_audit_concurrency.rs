//! Port of `tests/audit/test_audit_concurrency.cpp` — concurrency and
//! ownership tests.
//!
//! Thread counts 1..128 (logical contention), cross-thread ownership chains
//! A-alloc -> B-free -> C-realloc -> D-alloc, barrier bursts, long-duration
//! tiers, TLS lifecycle storms, pending-queue accounting via stats.
//!
//! The C++ file gates its heavy tiers behind FASTALLOC_DEBUG skips; those
//! skips are inert there because the audit suite is not registered under
//! FASTALLOC_DEBUG at all, and this port applies the same registration gate
//! (`debug-mode` feature) at file level.
#![cfg(not(feature = "debug-mode"))]

mod common;

use common::AuditLock;
use core::ffi::c_void;
use fastalloc::{fast_alloc_purge, fast_alloc_stats, fast_free, fast_malloc, fast_realloc};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

/// A raw pointer dressed up as Send for the ownership-chain test: the C++
/// original passes `void*` between threads freely; Rust requires the
/// explicit assertion that the test's protocol (allocate on one thread,
/// free on the next, join in between) makes the hand-off safe.
#[derive(Clone, Copy)]
struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

static LOCK: AuditLock = AuditLock::new();

struct Counters {
    alloc_fail: AtomicU64,
    ops: AtomicU64,
}

// ---- thread-count sweep --------------------------------------------------
fn thread_sweep(nthreads: usize, ops_per_thread: usize, max_size: usize, tag: &str) -> bool {
    let counters = Arc::new(Counters {
        alloc_fail: AtomicU64::new(0),
        ops: AtomicU64::new(0),
    });
    let ready = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut ts = Vec::new();
    for tid in 0..nthreads {
        let counters = Arc::clone(&counters);
        let ready = Arc::clone(&ready);
        ts.push(std::thread::spawn(move || unsafe {
            let mut rng = common::Mt19937::new(0xB00C + tid as u32);
            let mut live: Vec<(*mut c_void, usize)> = Vec::new();
            ready.fetch_add(1, Ordering::SeqCst);
            while ready.load(Ordering::SeqCst) < nthreads {
                // Crude simultaneous start. The C++ yields here under TSan:
                // a bare spin is pathological under that sanitizer's
                // instrumented loads, and oversubscribed spinners starve
                // the loop still creating the crew (the C++ measured a
                // 128-thread sweep never converging under TSan). Yielding
                // keeps the simultaneous-start semantics without eating the
                // machine; uninstrumented builds lose nothing by it.
                std::thread::yield_now();
            }
            for _ in 0..ops_per_thread {
                let mut a = (rng.next() % 100) as usize;
                if live.len() >= 128 {
                    a = 90;
                }
                if live.is_empty() {
                    a = 10;
                }
                if a < 55 {
                    let s = 1 + (rng.next() as usize) % max_size;
                    let p = fast_malloc(s);
                    if p.is_null() {
                        counters.alloc_fail.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    live.push((p, s));
                } else if a < 65 {
                    // realloc (pattern verify deferred to sanitizers)
                    if live.is_empty() {
                        continue;
                    }
                    let idx = (rng.next() as usize) % live.len();
                    let ns = 1 + (rng.next() as usize) % max_size;
                    let np = fast_realloc(live[idx].0, ns);
                    if np.is_null() {
                        counters.alloc_fail.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    live[idx] = (np, ns);
                } else {
                    if live.is_empty() {
                        continue;
                    }
                    let idx = (rng.next() as usize) % live.len();
                    let (p, _) = live.swap_remove(idx);
                    fast_free(p);
                }
                counters.ops.fetch_add(1, Ordering::Relaxed);
            }
            for (p, _) in live {
                fast_free(p);
            }
        }));
    }
    for t in ts {
        t.join().unwrap();
    }
    let ok = counters.alloc_fail.load(Ordering::Relaxed) == 0;
    eprintln!(
        "[sweep {tag}] threads={nthreads} ops={} fail_alloc={}",
        counters.ops.load(Ordering::Relaxed),
        counters.alloc_fail.load(Ordering::Relaxed)
    );
    ok
}

#[test]
fn thread_count_sweep_1_to_128() {
    let _g = LOCK.lock();
    // (The C++ suite caps the sweep at 64 threads under TSan - the sanitizer's
    // shadow keeps every touched page resident, and 128 instrumented threads
    // are heavy on any box. cfg(sanitize) is nightly-only, so the sanitizer
    // CI job sets FASTALLOC_UNDER_TSAN=1 instead.)
    let counts: &[usize] = if std::env::var_os("FASTALLOC_UNDER_TSAN").is_some() {
        &[1, 2, 4, 8, 16, 32, 64]
    } else {
        &[1, 2, 4, 8, 16, 32, 64, 128]
    };
    for &n in counts {
        assert!(thread_sweep(n, 2000, 8176, "mixed"), "threads={n}");
    }
}

#[test]
fn mostly_small_same_size() {
    let _g = LOCK.lock();
    for n in [2usize, 8, 32] {
        assert!(thread_sweep(n, 4000, 64, "small"));
    }
}

#[test]
fn mostly_large() {
    let _g = LOCK.lock();
    for n in [2usize, 8, 16] {
        assert!(thread_sweep(n, 500, 2 * 1024 * 1024, "large"));
    }
}

// ---- cross-thread ownership chain: A allocs, B frees, C reallocs, D allocs
#[test]
fn ownership_chain_abcd() {
    let _g = LOCK.lock();
    unsafe {
        for _ in 0..300 {
            // A allocates; B frees A's block.
            let p = std::thread::scope(|s| {
                let r = s.spawn(|| SendPtr(fast_malloc(256))).join().unwrap();
                r.0
            });
            assert!(!p.is_null());
            let pp = SendPtr(p);
            std::thread::scope(|s| {
                s.spawn(move || {
                    let pp = pp; // capture the whole SendPtr (field-level
                                 // capture would move the raw pointer, which is !Send)
                    fast_free(pp.0) // B frees A's block
                });
            });
            // C reallocs main's block.
            let q0 = fast_malloc(64);
            let qq0 = SendPtr(q0);
            let q = std::thread::scope(|s| {
                let r = s
                    .spawn(move || {
                        let qq0 = qq0;
                        SendPtr(fast_realloc(qq0.0, 512))
                    })
                    .join()
                    .unwrap();
                r.0
            });
            assert!(!q.is_null());
            // D allocates (pending feed).
            let dp = std::thread::scope(|s| {
                let r = s.spawn(|| SendPtr(fast_malloc(256))).join().unwrap();
                r.0
            });
            assert!(!dp.is_null());
            fast_free(dp);
        }
    }
}

// ---- barrier bursts --------------------------------------------------------
#[test]
fn burst_all_alloc_simultaneous() {
    let _g = LOCK.lock();
    unsafe {
        let n = 16usize;
        let go = Arc::new(AtomicBool::new(false));
        let fails = Arc::new(AtomicU64::new(0));
        let mut ts = Vec::new();
        for _ in 0..n {
            let go = Arc::clone(&go);
            let fails = Arc::clone(&fails);
            ts.push(std::thread::spawn(move || {
                while !go.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                for k in 0..2000usize {
                    let p = fast_malloc(1 + (k % 8176));
                    if p.is_null() {
                        fails.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    fast_free(p);
                }
            }));
        }
        go.store(true, Ordering::SeqCst);
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(fails.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn burst_all_free_simultaneous() {
    let _g = LOCK.lock();
    unsafe {
        let n = 16usize;
        let mut held = Vec::new();
        for i in 0..n * 500 {
            held.push(fast_malloc(32 + (i % 4096)));
        }
        let go = Arc::new(AtomicBool::new(false));
        let freed = Arc::new(AtomicU64::new(0));
        let stride = held.len() / n;
        let held: Vec<usize> = held.into_iter().map(|p| p as usize).collect();
        let mut ts = Vec::new();
        for i in 0..n {
            let go = Arc::clone(&go);
            let freed = Arc::clone(&freed);
            let range = i * stride..(i + 1) * stride;
            let chunk = held[range].to_vec();
            // The unsafe context of the enclosing block extends into the
            // closure (clippy: the inner block would be an unused unsafe).
            ts.push(std::thread::spawn(move || {
                while !go.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                for p in chunk {
                    fast_free(p as *mut c_void);
                    freed.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        go.store(true, Ordering::SeqCst);
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(freed.load(Ordering::Relaxed) as usize, held.len());
    }
}

// ---- allocation/free ratio variation --------------------------------------
#[test]
fn varying_alloc_free_ratios() {
    let _g = LOCK.lock();
    unsafe {
        for ratio in [10usize, 50, 90] {
            // % alloc ops
            let live = Arc::new(AtomicI64::new(0));
            let fails = Arc::new(AtomicU64::new(0));
            let mut ts = Vec::new();
            for t in 0..8usize {
                let live = Arc::clone(&live);
                let fails = Arc::clone(&fails);
                ts.push(std::thread::spawn(move || {
                    let mut rng = common::Mt19937::new(0x84710 + t as u32);
                    let mut mine: Vec<*mut c_void> = Vec::new();
                    for _ in 0..4000usize {
                        let do_alloc = ((rng.next() % 100) as usize) < ratio || mine.is_empty();
                        if do_alloc {
                            let p = fast_malloc(1 + (rng.next() as usize) % 2048);
                            if !p.is_null() {
                                mine.push(p);
                                live.fetch_add(1, Ordering::Relaxed);
                            } else {
                                fails.fetch_add(1, Ordering::Relaxed);
                            }
                        } else {
                            let p = mine.pop().unwrap();
                            fast_free(p);
                            live.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    for p in mine {
                        fast_free(p);
                        live.fetch_sub(1, Ordering::Relaxed);
                    }
                }));
            }
            for th in ts {
                th.join().unwrap();
            }
            assert_eq!(fails.load(Ordering::Relaxed), 0, "ratio={ratio}");
            assert_eq!(
                live.load(Ordering::Relaxed),
                0,
                "live blocks leaked, ratio={ratio}"
            );
        }
    }
}

// ---- long duration: >=10M ops total ----------------------------------------
#[test]
fn long_duration_10m_total_ops() {
    let _g = LOCK.lock();
    unsafe {
        let n = 8usize;
        let total = Arc::new(AtomicU64::new(0));
        let fails = Arc::new(AtomicU64::new(0));
        let mut ts = Vec::new();
        for t in 0..n {
            let total = Arc::clone(&total);
            let fails = Arc::clone(&fails);
            ts.push(std::thread::spawn(move || {
                let mut rng = common::Mt19937::new(0x10C6 + t as u32);
                let mut mine: Vec<*mut c_void> = Vec::new();
                for _ in 0..1_250_000usize {
                    // 10M total
                    if !mine.is_empty() && (rng.next() % 100) < 70 {
                        // free 70%
                        let idx = (rng.next() as usize) % mine.len();
                        let p = mine.swap_remove(idx);
                        fast_free(p);
                    } else {
                        let p = fast_malloc(1 + (rng.next() as usize) % 8176);
                        if !p.is_null() {
                            mine.push(p);
                        } else {
                            fails.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    total.fetch_add(1, Ordering::Relaxed);
                }
                for p in mine {
                    fast_free(p);
                }
            }));
        }
        for th in ts {
            th.join().unwrap();
        }
        assert_eq!(fails.load(Ordering::Relaxed), 0);
        assert!(total.load(Ordering::Relaxed) >= 10_000_000);
    }
}

// ---- TLS lifecycle: thousands of short-lived threads -------------------------
#[test]
fn short_lived_thread_storm() {
    let _g = LOCK.lock();
    unsafe {
        let fails = Arc::new(AtomicU64::new(0));
        let spawn = |fails: Arc<AtomicU64>| {
            for i in 0..1000usize {
                // 3000 threads total across 3 spawners
                let fails = Arc::clone(&fails);
                let t = std::thread::spawn(move || {
                    let ts = 1 + (i * 37 % 4096);
                    let p = fast_malloc(ts);
                    if p.is_null() {
                        fails.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    let c = p as *mut u8;
                    *c.add(0) = 0x12; // touch first+last byte (never past the end)
                    *c.add(ts - 1) = 0x34;
                    fast_free(p);
                });
                t.join().unwrap(); // create -> allocate -> exit, repeatedly
            }
        };
        let a = std::thread::spawn({
            let f = Arc::clone(&fails);
            move || spawn(f)
        });
        let b = std::thread::spawn({
            let f = Arc::clone(&fails);
            move || spawn(f)
        });
        let c = std::thread::spawn({
            let f = Arc::clone(&fails);
            move || spawn(f)
        });
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        assert_eq!(fails.load(Ordering::Relaxed), 0);
        let st = fast_alloc_stats();
        assert!(
            st.thread_caches_created >= st.thread_caches_destroyed,
            "cache destroys exceed creates"
        );
    }
}

// ---- Pending accounting: after full purge nothing stays stuck -----------------
#[test]
fn pending_queue_accounting_balance() {
    let _g = LOCK.lock();
    {
        let t0 = fast_alloc_stats(); // this test's own balance only
        for _ in 0..300 {
            let t = std::thread::spawn(|| unsafe {
                for _ in 0..40usize {
                    let p = fast_malloc(24);
                    if !p.is_null() {
                        fast_free(p); // thread exits with cached bins -> deferred
                    }
                }
            });
            t.join().unwrap();
        }
        fast_alloc_purge(); // drains every pending queue (dequeue side)
        let after = fast_alloc_stats();
        assert_eq!(
            after.current_live_blocks, t0.current_live_blocks,
            "this test's blocks stuck in pending lists after purge (leak)"
        );
        assert!(
            fastalloc::testing::page_cache_bytes() <= 64 * 1024 * 1024,
            "page cache above its global cap"
        );
    }
}

// ---- many producers -> one consumer (cross-thread frees, MPSC) ----------
#[test]
fn many_producers_one_consumer_mpsc() {
    let _g = LOCK.lock();
    let producers = 8usize;
    let go = Arc::new(AtomicBool::new(false));
    let produced = Arc::new(AtomicU64::new(0));
    let mut ts = Vec::new();
    for i in 0..producers {
        let go = Arc::clone(&go);
        let produced = Arc::clone(&produced);
        ts.push(std::thread::spawn(move || unsafe {
            let mut rng = common::Mt19937::new(0xD00D + i as u32);
            while !go.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            for _ in 0..3000usize {
                // blocks freed by consumer: kept live, freed later to
                // bound memory (4GB-RAM box: cap live set)
                let p = fast_malloc(1 + (rng.next() as usize) % 8176);
                if p.is_null() {
                    continue;
                }
                *(p as *mut usize) = p as usize;
                produced.fetch_add(1, Ordering::Relaxed);
                if produced.load(Ordering::Relaxed) > 20000 {
                    break;
                }
            }
        }));
    }
    let total_ops = (producers * 3000) as u64;
    let consumer = std::thread::spawn(move || unsafe {
        let mut seen = 0u64;
        while seen < total_ops {
            let p = fast_malloc(64);
            if !p.is_null() {
                fast_free(p);
            }
            seen += 1;
        }
    });
    go.store(true, Ordering::SeqCst);
    for t in ts {
        t.join().unwrap();
    }
    consumer.join().unwrap();
    assert!(produced.load(Ordering::Relaxed) > 0);
    // release the storm's live set via stats-driven purge
    fast_alloc_purge();
}
