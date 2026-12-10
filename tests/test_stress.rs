//! Port of `tests/test_stress.cpp` — randomized, tag-verified stress
//! patterns across the whole API surface.

use fastalloc::{
    fast_aligned_alloc, fast_calloc, fast_free, fast_free_sized, fast_malloc, fast_realloc,
};

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(if seed == 0 { 1 } else { seed })
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn randomized_tagged_churn_single_thread() {
    unsafe {
        // Every allocation is tagged; every free verifies the tag. Any
        // allocator-side mixup fails here.
        let mut rng = Rng::new(0xC0FFEE);
        const SLOTS: usize = 1024;
        let mut slots: Vec<*mut core::ffi::c_void> = vec![core::ptr::null_mut(); SLOTS];
        let mut sizes = vec![0usize; SLOTS];
        for _ in 0..500_000usize {
            let i = rng.below(SLOTS as u64) as usize;
            let op = rng.below(100);
            if op < 45 {
                // fresh alloc
                let size = 8 + rng.below(8185) as usize;
                let p = fast_malloc(size);
                assert!(!p.is_null());
                (p as *mut u64).write_unaligned(0xDEAD_BEEF_0000_0000 | i as u64);
                slots[i] = p;
                sizes[i] = size;
            } else if op < 85 {
                // free
                let p = slots[i];
                if !p.is_null() {
                    let v = (p as *mut u64).read_unaligned();
                    assert_eq!(v, 0xDEAD_BEEF_0000_0000 | i as u64);
                    fast_free(p);
                    slots[i] = core::ptr::null_mut();
                }
            } else if op < 92 {
                // realloc grow
                let p = slots[i];
                if !p.is_null() {
                    let nsize = sizes[i] + 1 + rng.below(4096) as usize;
                    let q = fast_realloc(p, nsize);
                    assert!(!q.is_null());
                    let v = (q as *mut u64).read_unaligned();
                    assert_eq!(v, 0xDEAD_BEEF_0000_0000 | i as u64);
                    slots[i] = q;
                    sizes[i] = nsize;
                }
            } else if op < 96 {
                // calloc
                let n = 1 + rng.below(64) as usize;
                let p = fast_calloc(n, 16) as *mut u8;
                assert!(!p.is_null());
                for k in 0..n * 16 {
                    assert_eq!(*p.add(k), 0);
                }
                slots[i] = p.cast();
                sizes[i] = n * 16;
                (p as *mut u64).write_unaligned(0xDEAD_BEEF_0000_0000 | i as u64);
            } else if op < 98 {
                // sized free (matching hint)
                let p = slots[i];
                if !p.is_null() && sizes[i] <= 8176 {
                    let v = (p as *mut u64).read_unaligned();
                    assert_eq!(v, 0xDEAD_BEEF_0000_0000 | i as u64);
                    fast_free_sized(p, sizes[i]);
                    slots[i] = core::ptr::null_mut();
                }
            } else {
                // aligned
                let align = [32usize, 64, 256, 4096][rng.below(4) as usize];
                let size = 8 + rng.below(1017) as usize;
                let p = fast_aligned_alloc(align, size);
                assert!(!p.is_null());
                assert_eq!((p as usize) % align, 0);
                (p as *mut u64).write_unaligned(0xDEAD_BEEF_0000_0000 | i as u64);
                slots[i] = p;
                sizes[i] = size;
            }
        }
        // Final sweep: verify and free everything.
        for (i, p) in slots.iter().enumerate() {
            if !p.is_null() {
                let v = ((*p) as *mut u64).read_unaligned();
                assert_eq!(v, 0xDEAD_BEEF_0000_0000 | i as u64);
                fast_free(*p);
            }
        }
    }
}

#[test]
fn interleaved_realloc_chains() {
    unsafe {
        // Many growing/shrinking blocks alive at once, verified after every
        // step: exercises the same-class in-place path, the shrink path and
        // the copy path of fast_realloc.
        let mut rng = Rng::new(0x5DEECE66D);
        const N: usize = 256;
        let mut blocks: Vec<*mut u8> = Vec::with_capacity(N);
        let mut sizes: Vec<usize> = Vec::with_capacity(N);
        for _ in 0..N {
            let s = 16 + rng.below(64) as usize;
            let p = fast_malloc(s) as *mut u8;
            assert!(!p.is_null());
            *p = 0x42;
            blocks.push(p);
            sizes.push(s);
        }
        for round in 0..2000 {
            for (i, b) in blocks.iter_mut().enumerate() {
                let grow = rng.below(2) == 0;
                let next = if grow {
                    sizes[i] + 1 + rng.below(512) as usize
                } else {
                    sizes[i].saturating_sub(1 + rng.below(64) as usize).max(1)
                };
                let q = fast_realloc(b.cast(), next) as *mut u8;
                assert!(!q.is_null(), "round {round} block {i}");
                assert_eq!(*q, 0x42, "round {round} block {i}: first byte lost");
                *q = 0x42;
                *b = q;
                sizes[i] = next;
            }
        }
        for b in blocks {
            fast_free(b.cast());
        }
    }
}

#[test]
fn extreme_size_sweep() {
    unsafe {
        // Every size from 1 to 64KB in steps plus random large sizes:
        // allocate, verify every byte, free.
        let mut rng = Rng::new(0xABCD);
        let mut sizes: Vec<usize> = (1..=65536usize).step_by(37).collect();
        for _ in 0..64 {
            sizes.push(65536 + rng.below(4 * 1024 * 1024) as usize);
        }
        for &s in &sizes {
            let p = fast_malloc(s) as *mut u8;
            assert!(!p.is_null(), "size={s}");
            for i in 0..s {
                *p.add(i) = (i & 0xFF) as u8;
            }
            for i in 0..s {
                assert_eq!(*p.add(i), (i & 0xFF) as u8, "size={s} byte={i}");
            }
            fast_free(p.cast());
        }
    }
}

#[test]
fn burst_then_free_storm() {
    unsafe {
        // Allocate a large live set, then free everything in reverse and
        // shuffled orders: drives TLS bin overflows, batch returns, the
        // pending queues and the page cache hard.
        let mut v = Vec::new();
        for i in 0..30_000usize {
            let size = 16 * (1 + i % 64);
            let p = fast_malloc(size);
            assert!(!p.is_null());
            (p as *mut u64).write_unaligned(i as u64);
            v.push((p, i as u64));
        }
        // Reverse order
        for (p, tag) in v.iter().rev() {
            assert_eq!(((*p) as *mut u64).read_unaligned(), *tag);
        }
        for (p, _) in v.drain(..) {
            fast_free(p);
        }

        let mut v2 = Vec::new();
        for i in 0..30_000usize {
            let size = 16 * (1 + i % 128);
            let p = fast_malloc(size);
            assert!(!p.is_null());
            (p as *mut u64).write_unaligned(i as u64);
            v2.push(p);
        }
        // Shuffle-free with a deterministic shuffle
        let mut rng = Rng::new(0xFEED);
        let mut order: Vec<usize> = (0..v2.len()).collect();
        for i in (1..order.len()).rev() {
            let j = rng.below((i + 1) as u64) as usize;
            order.swap(i, j);
        }
        for &idx in &order {
            fast_free(v2[idx]);
        }
    }
}

#[test]
fn multi_threaded_stress_with_tags() {
    // Each thread runs its own tagged churn with cross-thread frees at the
    // end (random redistribution).
    use std::sync::mpsc;
    #[derive(Clone, Copy)]
    struct SendPtr(*mut core::ffi::c_void);
    unsafe impl Send for SendPtr {}
    let (tx, rx) = mpsc::channel::<(usize, SendPtr)>();
    let mut handles = Vec::new();
    for t in 0..4usize {
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || unsafe {
            let mut rng = Rng::new(0x9E3779B9 ^ (t as u64 + 1));
            let mut slots = vec![core::ptr::null_mut::<core::ffi::c_void>(); 512];
            for _ in 0..100_000usize {
                let i = rng.below(512) as usize;
                let p = slots[i];
                if !p.is_null() {
                    let v = (p as *mut u64).read_unaligned();
                    assert_eq!(v, 0xCAFE_0000_0000_0000 | ((t as u64) << 32) | i as u64);
                    fast_free(p);
                    slots[i] = core::ptr::null_mut();
                }
                let size = 16 + rng.below(2048) as usize;
                let q = fast_malloc(size);
                assert!(!q.is_null());
                (q as *mut u64)
                    .write_unaligned(0xCAFE_0000_0000_0000 | ((t as u64) << 32) | i as u64);
                slots[i] = q;
            }
            // hand the remaining live blocks to a random other thread via
            // the channel (the receiver frees them cross-thread).
            for (i, p) in slots.iter().enumerate() {
                if !p.is_null() {
                    let _ = tx.send((i, SendPtr(*p)));
                }
            }
        }));
    }
    drop(tx); // the original sender: receivers see EOF once producers finish
    let mut live = Vec::new();
    for (i, p) in rx {
        let v = unsafe { (p.0 as *mut u64).read_unaligned() };
        let t = (v >> 32) & 0xFFFF;
        assert_eq!(
            v,
            0xCAFE_0000_0000_0000 | (t << 32) | i as u64,
            "tag corrupted cross-thread"
        );
        live.push(p);
    }
    for h in handles {
        h.join().unwrap();
    }
    unsafe {
        for p in live {
            fast_free(p.0);
        }
    }
}

// Round-robin free pattern: slabs drain gradually, in an order unrelated to
// allocation order (C++ InterleavedFreeOrder).
#[test]
fn round_robin_free_order() {
    unsafe {
        let mut ptrs: Vec<*mut core::ffi::c_void> = Vec::new();
        for i in 0..10_000usize {
            let p = fast_malloc(128);
            assert!(!p.is_null());
            *(p as *mut u64) = i as u64;
            ptrs.push(p);
        }
        let n = ptrs.len();
        for i in 0..n {
            let p = ptrs[(i * 7 + 3) % n];
            assert_eq!(*(p as *const u64), ((i * 7 + 3) % n) as u64);
            fast_free(p);
        }
        // Allocator healthy afterwards.
        let q = fast_malloc(128);
        assert!(!q.is_null());
        fast_free(q);
    }
}
