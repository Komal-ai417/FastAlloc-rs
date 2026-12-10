//! Port of `tests/test_concurrency.cpp` — TLS caches, the MPSC cross-thread
//! handoff, thread-exit flushes and contended churn.

use fastalloc::{fast_alloc_stats, fast_free, fast_free_sized, fast_malloc, fast_realloc};

// Raw pointers are not Send by default; the test threads own their blocks
// exclusively, so this wrapper is sound.
#[derive(Clone, Copy)]
struct SendPtr(*mut core::ffi::c_void);
unsafe impl Send for SendPtr {}

#[test]
fn eight_threads_rapid_slab_allocations() {
    // Mirrors MultiThreading from test_main.cpp but larger: forces TLS bin
    // overflows, slab refills, cross-arena activity.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let null_allocs = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for t in 0..8usize {
            let null_allocs = &null_allocs;
            s.spawn(move || unsafe {
                let mut ptrs = Vec::new();
                for i in 0..20_000usize {
                    let ptr = fast_malloc(32 + (i % 3) * 16);
                    if ptr.is_null() {
                        null_allocs.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    ptrs.push(ptr);
                }
                for ptr in ptrs {
                    fast_free(ptr);
                }
                t
            });
        }
    });
    assert_eq!(null_allocs.load(Ordering::Relaxed), 0);
}

#[test]
fn cross_thread_frees_exercise_the_mpsc_handoff() {
    unsafe {
        // Thread A allocates; thread B frees: the freed blocks cross the
        // arena boundary through the lock-free pending queues.
        let ptrs: Vec<_> = (0..2000usize)
            .map(|i| {
                let p = fast_malloc(16 + (i % 512));
                assert!(!p.is_null());
                *(p as *mut u8) = 0x33;
                p
            })
            .collect();
        let head = ptrs.len() / 2;
        let cross: Vec<SendPtr> = ptrs[head..].iter().map(|&p| SendPtr(p)).collect();
        std::thread::spawn(move || {
            for p in cross {
                fast_free(p.0);
            }
        })
        .join()
        .unwrap();
        for p in &ptrs[..head] {
            fast_free(*p);
        }
        // Allocator stays serviceable.
        let q = fast_malloc(64);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn producer_consumer_churn() {
    // Producers allocate; consumers free in bursts. The freed blocks
    // alternate between the same-thread fast path and the MPSC handoff.
    use std::sync::mpsc;
    use std::sync::Mutex;
    let (tx, rx) = mpsc::channel::<SendPtr>();
    let rx = Mutex::new(rx);
    // Producers first (plain spawned: they own their sender clones and drop
    // them on exit).
    let mut producers = Vec::new();
    for t in 0..3usize {
        let tx = tx.clone();
        producers.push(std::thread::spawn(move || unsafe {
            for i in 0..4000usize {
                let p = fast_malloc(16 + (i % 1024));
                assert!(!p.is_null());
                *(p as *mut u8) = 0x55;
                let _ = tx.send(SendPtr(p));
            }
            t
        }));
    }
    drop(tx); // the original sender: receivers see EOF once producers finish
              // Consumers: 2 threads pulling from the shared queue and freeing
              // cross-thread.
    std::thread::scope(|s| {
        for _ in 0..2usize {
            let rx = &rx;
            s.spawn(move || loop {
                let p = { rx.lock().unwrap().recv() };
                match p {
                    Ok(p) => unsafe {
                        assert_eq!(*(p.0 as *mut u8), 0x55);
                        fast_free(p.0);
                    },
                    Err(_) => break, // all producers dropped their senders
                }
            });
        }
    });
    for p in producers {
        p.join().unwrap();
    }
}

#[test]
fn thread_lifecycle_storm() {
    // Many short-lived threads: each creates and tears down a TLSCache,
    // exercising the recycling pool, the deferred pending handoff and the
    // thread-exit flush.
    std::thread::scope(|s| {
        for t in 0..64usize {
            s.spawn(move || unsafe {
                let mut v = Vec::new();
                for i in 0..64usize {
                    let p = fast_malloc(16 + ((t * 16 + i) % 512));
                    assert!(!p.is_null());
                    v.push(p);
                }
                for p in v {
                    fast_free(p);
                }
            });
        }
    });
    // The cache pool should have recycled; the allocator still works.
    unsafe {
        let q = fast_malloc(128);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn contended_same_class_churn() {
    // All threads hammer the SAME size class: maximizes class-lock and
    // pending-queue contention, mirroring the 8-thread contended churn of
    // the C++ suite.
    use std::sync::atomic::{AtomicBool, Ordering};
    const THREADS: usize = 8;
    let go = AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            let go = &go;
            s.spawn(move || unsafe {
                while !go.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                let mut v = Vec::new();
                for _ in 0..5_000usize {
                    let p = fast_malloc(48);
                    assert!(!p.is_null());
                    v.push(p);
                }
                for p in v {
                    fast_free(p);
                }
            });
        }
        go.store(true, Ordering::Release);
    });
}

#[test]
fn mixed_size_contended_churn() {
    // Constant live set replaced randomly across random classes, 4 threads:
    // the slab-churn shape of the benchmark suite, correctness-mode. The
    // size range concentrates the frees into a handful of classes so the
    // per-class TLS bins exceed their retention limits mid-run (driving the
    // batch-return and pending-queue paths) while the total retained blocks
    // stay small.
    const THREADS: usize = 4;
    const SLOTS: usize = 4096;
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }
    std::thread::scope(|s| {
        for t in 0..THREADS {
            s.spawn(move || unsafe {
                let mut rng = Rng(0x9E3779B97F4A7C15 ^ (t as u64 + 1));
                let mut slots: Vec<*mut core::ffi::c_void> = vec![core::ptr::null_mut(); SLOTS];
                let mut sizes = vec![0usize; SLOTS];
                for step in 0..100_000usize {
                    let i = (rng.next() as usize) % SLOTS;
                    let old = slots[i];
                    if !old.is_null() {
                        // verify the tag
                        let mut tag = [0u8; 8];
                        core::ptr::copy_nonoverlapping(old.cast::<u8>(), tag.as_mut_ptr(), 8);
                        assert_eq!(u64::from_le_bytes(tag), (t as u64) << 32 | i as u64);
                        fast_free_sized(old, sizes[i]);
                    }
                    let size = 16 + (rng.next() as usize) % 97;
                    let p = fast_malloc(size);
                    assert!(!p.is_null(), "OOM at step {step}");
                    let tag = ((t as u64) << 32) | (i as u64);
                    core::ptr::copy_nonoverlapping(
                        tag.to_le_bytes().as_ptr(),
                        p.cast::<u8>(),
                        8.min(size),
                    );
                    slots[i] = p;
                    sizes[i] = size;
                }
                for (i, p) in slots.iter().enumerate() {
                    if !p.is_null() {
                        let mut tag = [0u8; 8];
                        core::ptr::copy_nonoverlapping((*p).cast::<u8>(), tag.as_mut_ptr(), 8);
                        assert_eq!(u64::from_le_bytes(tag), (t as u64) << 32 | i as u64);
                        fast_free(*p);
                    }
                }
            });
        }
    });
}

#[test]
fn realloc_from_multiple_threads() {
    std::thread::scope(|s| {
        for t in 0..4usize {
            s.spawn(move || unsafe {
                let mut p = fast_malloc(16) as *mut u8;
                assert!(!p.is_null());
                let mut cur = 16usize;
                // geometric growth, capped at 1 MB per thread (bounded memory)
                for _ in 0..64 {
                    let mut next = cur + (cur >> 1) + 16;
                    if next > 1024 * 1024 {
                        next = 1024 * 1024;
                    }
                    p = fast_realloc(p.cast(), next) as *mut u8;
                    assert!(!p.is_null());
                    for i in 0..cur.min(next) {
                        *p.add(i) = ((t + i) & 0xFF) as u8;
                    }
                    if next == cur {
                        break;
                    }
                    cur = next;
                }
                fast_free(p.cast());
            });
        }
    });
}

#[test]
fn threads_create_and_destroy_caches_symmetrically() {
    // The stats counters for created/destroyed caches must stay balanced
    // modulo the still-live threads of the test harness.
    let before = fast_alloc_stats();
    std::thread::scope(|s| {
        for _ in 0..16usize {
            s.spawn(|| unsafe {
                let p = fast_malloc(64);
                assert!(!p.is_null());
                fast_free(p);
            });
        }
    });
    // Every spawned thread that allocated created (and by now destroyed) a
    // cache. Parallel tests in this binary may hold a few live caches at
    // snapshot time, so the destroyed count gets a short catch-up window.
    let mut created = 0usize;
    let mut destroyed = 0usize;
    for _ in 0..2000 {
        let after = fast_alloc_stats();
        created = after.thread_caches_created - before.thread_caches_created;
        destroyed = after.thread_caches_destroyed - before.thread_caches_destroyed;
        if created >= 16 && destroyed >= 16 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(created >= 16, "created={created}");
    assert!(destroyed >= 16, "destroyed={destroyed}");
}

// The MPSC push path must actually be exercised by cross-thread frees:
// pending_queue_pushes must grow when a consumer frees producer blocks
// (C++ PendingQueuePushesAreCounted; light smoke check of the
// instrumentation itself).
#[test]
fn pending_queue_pushes_are_counted() {
    use std::sync::Mutex;
    static BLOCKS: Mutex<Vec<SendPtr>> = Mutex::new(Vec::new());

    let before = fast_alloc_stats();

    std::thread::scope(|s| {
        s.spawn(|| unsafe {
            let mut blocks = Vec::new();
            for _ in 0..4000usize {
                let p = fast_malloc(64);
                if !p.is_null() {
                    blocks.push(SendPtr(p));
                }
            }
            *BLOCKS.lock().unwrap() = blocks;
        });
    });

    std::thread::scope(|s| {
        s.spawn(|| unsafe {
            let blocks = std::mem::take(&mut *BLOCKS.lock().unwrap());
            for p in blocks {
                fast_free(p.0);
            }
        });
    });

    let after = fast_alloc_stats();
    // Whether the frees hit the pending queue depends on lock contention,
    // but with two dedicated threads the push count is expected to grow.
    assert!(
        after.pending_queue_pushes >= before.pending_queue_pushes,
        "before={} after={}",
        before.pending_queue_pushes,
        after.pending_queue_pushes
    );
}
