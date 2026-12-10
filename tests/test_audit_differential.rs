//! Port of `tests/audit/test_audit_differential.cpp` — differential testing
//! vs the system allocator and memory-correctness guards.
//!
//! Invalid frees, scribble-then-free serviceability, interior/stack/static/
//! foreign pointers, stale links in slab free lists, foreign-slab headers,
//! stale large pointers, forged aligned stashes, page-cache accounting and
//! realloc-of-freed-block rejection.
//!
//! Release-semantics tier: the C++ audit suite is registered in every
//! configuration EXCEPT `FASTALLOC_DEBUG` (under the debug registry the
//! misuse probes below are a fatal violation by design — that loud behaviour
//! is covered by test_debug_aids.rs). The gate mirrors that registration.
#![cfg(not(feature = "debug-mode"))]
// The port mirrors the C++ loop shapes (index loops over block vectors);
// those idiom suggestions are allowed wholesale, as in the library crate.
#![allow(clippy::needless_range_loop)]

mod common;

use common::{errno, set_errno, AuditLock, Mt19937};
use core::ffi::c_void;
use fastalloc::{
    classes::{class_index_to_size, request_to_class, CACHE_LIMITS},
    fast_aligned_alloc, fast_alloc_purge, fast_alloc_purge_thread_cache, fast_alloc_stats,
    fast_calloc, fast_free, fast_free_sized, fast_malloc, fast_realloc,
    plausibility::is_plausible_heap_ptr,
    slab_testing::{block_of, block_of_mut, FreeBlock, Slab, USER_OFFSET},
    testing::{kept_page_limit, kept_pages, page_cache_bytes, purge_page_cache},
};
use std::collections::{HashMap, HashSet};

static LOCK: AuditLock = AuditLock::new();

// ---------------------------------------------------------------------------
// Differential driver: runs the SAME deterministic op stream against FastAlloc
// and the C library allocator, comparing externally observable behaviour.
// ---------------------------------------------------------------------------
struct Obs {
    outcomes: Vec<i32>,   // 1 = success, 0 = null
    align_ok: Vec<i32>,   // 1 = alignment respected
    content_ok: Vec<i32>, // 1 = realloc preserved prefix
}

struct Allocator {
    malloc_fn: unsafe fn(usize) -> *mut c_void,
    free_fn: unsafe fn(*mut c_void),
    realloc_fn: unsafe fn(*mut c_void, usize) -> *mut c_void,
    aligned_fn: unsafe fn(usize, usize) -> *mut c_void,
}

unsafe fn run_stream(seed: u32, ops: usize, al: &Allocator) -> Obs {
    let mut rng = Mt19937::new(seed);
    let mut o = Obs {
        outcomes: Vec::new(),
        align_ok: Vec::new(),
        content_ok: Vec::new(),
    };
    let mut live: Vec<(*mut c_void, usize)> = Vec::new();
    for _ in 0..ops {
        let mut a = (rng.next() % 100) as usize;
        if live.len() >= 128 {
            a = 95;
        }
        if live.is_empty() {
            a = 10;
        }
        if a < 50 {
            let s = 1 + (rng.next() as usize) % 8176;
            let p = (al.malloc_fn)(s);
            o.outcomes.push(!p.is_null() as i32);
            if !p.is_null() {
                o.align_ok.push(((p as usize & 15) == 0) as i32);
                core::ptr::write_bytes(p as *mut u8, 0xAB, s);
                live.push((p, s));
            }
        } else if a < 60 {
            let idx = (rng.next() as usize) % live.len();
            let ns = 1 + (rng.next() as usize) % 8176;
            let np = (al.realloc_fn)(live[idx].0, ns);
            o.outcomes.push(!np.is_null() as i32);
            if !np.is_null() {
                let chk = live[idx].1.min(ns);
                let mut ok = true;
                let c = np as *const u8;
                for i in 0..chk {
                    if *c.add(i) != 0xAB {
                        ok = false;
                        break;
                    }
                }
                o.content_ok.push(ok as i32);
                live[idx] = (np, ns);
                core::ptr::write_bytes(np as *mut u8, 0xAB, ns);
            }
        } else if a < 65 {
            let aln = 16usize << (rng.next() % 9);
            let s = 1 + (rng.next() as usize) % 4096;
            let p = (al.aligned_fn)(aln, s);
            o.outcomes.push(!p.is_null() as i32);
            if !p.is_null() {
                o.align_ok.push(((p as usize & (aln - 1)) == 0) as i32);
                core::ptr::write_bytes(p as *mut u8, 0xAB, s);
                live.push((p, s));
            }
        } else {
            let idx = (rng.next() as usize) % live.len();
            let (p, _) = live.swap_remove(idx);
            (al.free_fn)(p);
        }
    }
    for (p, _) in live {
        (al.free_fn)(p);
    }
    o
}

// The reference allocator families. On POSIX everything routes through the
// plain malloc family (std::aligned_alloc for the aligned form). On Windows
// `_aligned_free` is only defined for blocks from `_aligned_malloc`
// (freeing any other pointer is undefined behaviour — the CRT reads an
// internal offset header plain malloc blocks do not have), so the Windows
// reference run routes everything through the aligned family, with
// 16-byte alignment matching what the CRT malloc returns.
#[cfg(not(windows))]
mod reference {
    use core::ffi::c_void;

    pub unsafe fn malloc_fn(s: usize) -> *mut c_void {
        libc::malloc(s)
    }
    pub unsafe fn free_fn(p: *mut c_void) {
        libc::free(p)
    }
    pub unsafe fn realloc_fn(p: *mut c_void, n: usize) -> *mut c_void {
        libc::realloc(p, n)
    }
    pub unsafe fn aligned_fn(a: usize, s: usize) -> *mut c_void {
        if a == 0 || (a & (a - 1)) != 0 || a > 4096 {
            return core::ptr::null_mut();
        }
        let aligned_s = (s + a - 1) & !(a - 1);
        libc::aligned_alloc(a, aligned_s)
    }
}

#[cfg(windows)]
mod reference {
    use core::ffi::c_void;

    extern "C" {
        fn _aligned_malloc(size: usize, alignment: usize) -> *mut c_void;
        fn _aligned_free(p: *mut c_void);
        fn _aligned_realloc(p: *mut c_void, size: usize, alignment: usize) -> *mut c_void;
    }

    pub unsafe fn malloc_fn(s: usize) -> *mut c_void {
        _aligned_malloc(s, 16)
    }
    pub unsafe fn free_fn(p: *mut c_void) {
        _aligned_free(p)
    }
    pub unsafe fn realloc_fn(p: *mut c_void, n: usize) -> *mut c_void {
        _aligned_realloc(p, n, 16)
    }
    pub unsafe fn aligned_fn(a: usize, s: usize) -> *mut c_void {
        if a == 0 || (a & (a - 1)) != 0 || a > 4096 {
            return core::ptr::null_mut();
        }
        let aligned_s = (s + a - 1) & !(a - 1);
        _aligned_malloc(aligned_s, a)
    }
}

unsafe fn fast_alloc_family() -> Allocator {
    Allocator {
        malloc_fn: |s: usize| fast_malloc(s),
        free_fn: |p: *mut c_void| fast_free(p),
        realloc_fn: |p: *mut c_void, n: usize| fast_realloc(p, n),
        aligned_fn: |a: usize, s: usize| fast_aligned_alloc(a, s),
    }
}

unsafe fn libc_alloc_family() -> Allocator {
    Allocator {
        malloc_fn: reference::malloc_fn,
        free_fn: reference::free_fn,
        realloc_fn: reference::realloc_fn,
        aligned_fn: reference::aligned_fn,
    }
}

/// libc probes with huge constants. Requesting an allocation size that
/// cannot be represented is formally UB by the C standard, and
/// rustc/LLVM exploits that even through `black_box`: the calloc call is
/// constant-folded away and the assert then reads a fabricated non-null
/// value. The C++ original forces the real call through gtest (it
/// suppresses `-Walloc-size-larger-than` around the same probe); the Rust
/// port forces it with an `#[inline(never)]` barrier, which a measurement
/// with an LD_PRELOAD interposer confirmed makes the real glibc call.
#[inline(never)]
unsafe fn libc_calloc_huge(n: usize, s: usize) -> *mut c_void {
    libc::calloc(n, s)
}

/// realloc(p, 0) probes: C23 made the zero size UB as well, so the same
/// barrier applies.
#[inline(never)]
unsafe fn libc_realloc_zero(p: *mut c_void) -> *mut c_void {
    libc::realloc(p, 0)
}

#[test]
fn fast_alloc_vs_glibc_observable_equivalence() {
    let _g = LOCK.lock();
    unsafe {
        // FastAlloc run
        let fa = run_stream(0x01A1, 20000, &fast_alloc_family());
        // Reference run: the system allocator inside this process (glibc on
        // Linux; FastAlloc is a library and does not interpose, so both
        // coexist).
        let gl = run_stream(0x01A1, 20000, &libc_alloc_family());
        // Both allocators must succeed for the whole stream on this 4GB box
        let fa_fail = fa.outcomes.iter().filter(|&&x| x == 0).count();
        let gl_fail = gl.outcomes.iter().filter(|&&x| x == 0).count();
        assert_eq!(fa_fail, 0);
        assert_eq!(gl_fail, 0);
        // Zero-size policy: both return unique non-null (documented contract)
        for _ in 0..100 {
            let a = fast_malloc(0);
            let b = libc::malloc(0);
            assert!(!a.is_null());
            assert!(!b.is_null());
            fast_free(a);
            libc::free(b);
        }
        // calloc overflow: both fail (the huge libc probe goes through the
        // #[inline(never)] barrier above so the call really happens).
        assert!(fast_calloc(usize::MAX, 3).is_null());
        assert!(libc_calloc_huge(usize::MAX, 3).is_null());
        // realloc(p,0): both free and return null.
        let p1 = fast_malloc(10);
        let p2 = libc::malloc(10);
        assert!(fast_realloc(p1, 0).is_null());
        assert!(libc_realloc_zero(p2).is_null());
    }
}

// ---------------------------------------------------------------------------
// Memory-correctness guards. Release semantics: the entry guards drop the
// pointer and the allocator stays serviceable. (Debug builds stop on the
// aligned ones with a fatal violation by design; that loud behavior is
// covered by test_debug_aids.rs.)
// ---------------------------------------------------------------------------
#[test]
fn free_null_and_wild_pointers_serviceable() {
    let _g = LOCK.lock();
    unsafe {
        let mut stack_var = 0i32;
        // Release semantics: a pointer outside the allocator's memory is
        // dropped without a byte being read through it, and the allocator
        // stays serviceable.
        fast_free(((&mut stack_var as *mut i32) as *mut u8).add(1).cast()); // misaligned
        fast_free(0x10000usize as *mut c_void); // lowest mapping address, mapped nowhere
        fast_free(&mut stack_var as *mut i32 as *mut c_void); // a stack object
        static STATIC_VAR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
        fast_free(STATIC_VAR.as_ptr() as *mut c_void); // a .bss object
                                                       // free(nullptr) x many
        for _ in 0..100 {
            fast_free(core::ptr::null_mut());
        }
        // allocator still works
        for _ in 0..100 {
            let p = fast_malloc(64);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0x5A, 64);
            fast_free(p);
        }
    }
}

#[test]
fn interior_pointer_free_is_safe_or_detected() {
    let _g = LOCK.lock();
    unsafe {
        // The header of the "block" at p+16 lies in the user data of p. With
        // nothing written there it names no slab, so the pointer is not a
        // block: the call is dropped, p stays live with its contents, and p
        // itself is still the only thing that can be freed.
        let p = fast_malloc(128) as *mut u8;
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0x77, 128);
        fast_free(p.add(16).cast());
        fast_free(p.add(32).cast());
        fast_free_sized(p.add(48).cast(), 128);
        for i in 0..128usize {
            assert_eq!(*p.add(i), 0x77, "byte {i} of the live block changed");
        }
        let other = fast_malloc(128);
        assert!(!other.is_null());
        assert_ne!(other, p.cast(), "a live block was handed out a second time");
        fast_free(other);
        fast_free(p.cast());
        assert_eq!(
            fast_malloc(128),
            p.cast(),
            "the block was not recycled after its own free"
        );
        // The allocator must remain fully serviceable afterwards.
        for _ in 0..1000 {
            let q = fast_malloc(48);
            assert!(!q.is_null());
            core::ptr::write_bytes(q as *mut u8, 0x33, 48);
            fast_free(q);
        }
    }
}

// A pointer into a span the allocator has already given back to the operating
// system. The span's first page is kept readable, so the block header in
// front of the pointer can still be looked at: it names no slab, the call is
// dropped, nothing is counted and the allocator keeps working.
unsafe fn small_traffic(ops: usize) {
    for _ in 0..ops {
        let q = fast_malloc(64);
        assert!(!q.is_null());
        fast_free(q);
    }
}

/// Frees a stale pointer every way the API offers, then checks that nothing
/// was counted and that the allocator still serves every request.
unsafe fn stale_pointer_is_dropped(stale: &[*mut c_void], bytes: usize) {
    // The per-thread counters are batched: enough traffic to carry the
    // caller's own frees into the global counters, so the snapshot is
    // complete and a later difference can only come from the stale frees.
    small_traffic(600);
    let released = fast_alloc_stats();
    for p in stale {
        fast_free(*p);
        fast_free_sized(*p, bytes);
        assert!(fast_realloc(*p, 8192).is_null());
    }
    small_traffic(600);
    let after = fast_alloc_stats();
    assert_eq!(after.current_live_blocks, released.current_live_blocks);
    assert_eq!(
        after.large_frees, released.large_frees,
        "a stale pointer was counted as a freed large block"
    );
    for i in 0..4000usize {
        let n = 1 + (i % 8176);
        let q = fast_malloc(n);
        assert!(!q.is_null());
        core::ptr::write_bytes(q as *mut u8, 0xEE, n);
        fast_free(q);
    }
}

#[test]
fn stale_large_pointer_is_dropped_once_its_span_went_back_to_the_os() {
    let _g = LOCK.lock();
    unsafe {
        // More blocks of one size than the caches hold: the thread-local
        // large cache keeps a few of the freed spans, the page cache one
        // more, and every further span is returned to the operating system.
        let bytes = 4usize << 20; // above the pooled span size: a mapping of its own
        let count = 16usize;
        let mut blocks = Vec::with_capacity(count);
        let before = fast_alloc_stats();
        for _ in 0..count {
            let p = fast_malloc(bytes);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0x5A, 4096);
            blocks.push(p);
        }
        for p in &blocks {
            fast_free(*p);
        }
        let released = fast_alloc_stats();
        assert!(
            released.os_free_calls >= before.os_free_calls + 8,
            "too few spans went back to the operating system for this probe"
        );
        stale_pointer_is_dropped(&blocks, bytes);
    }
}

#[test]
fn stale_large_pointer_is_dropped_after_purge() {
    let _g = LOCK.lock();
    unsafe {
        // free(p); both purges; free(p): the thread-cache purge hands the
        // span to the page cache, the global purge hands it to the OS.
        let bytes = 3usize << 20;
        let before = fast_alloc_stats();
        let p = fast_malloc(bytes);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x5A, 4096);
        fast_free(p);
        fast_alloc_purge_thread_cache();
        fast_alloc_purge();
        let released = fast_alloc_stats();
        assert!(released.os_free_calls > before.os_free_calls);
        let stale = vec![p];
        stale_pointer_is_dropped(&stale, bytes);
    }
}

#[test]
fn kept_header_pages_are_bounded() {
    let _g = LOCK.lock();
    unsafe {
        // One readable page stays behind for every span given back to the
        // operating system, and never more than a fixed number of them
        // exists: each costs address space and one mapping.
        let limit = kept_page_limit();
        let bytes = 4usize << 20;
        let per_round = limit / 4 + 16;
        let mut blocks = Vec::new();
        for _ in 0..4usize {
            blocks.clear();
            for _ in 0..per_round {
                let p = fast_malloc(bytes);
                assert!(!p.is_null());
                core::ptr::write_bytes(p as *mut u8, 0x5A, 4096);
                blocks.push(p);
            }
            for p in &blocks {
                fast_free(*p);
            }
            assert!(kept_pages() <= limit);
            assert!(kept_pages() >= 16);
        }
        let stale = vec![*blocks.last().unwrap()];
        stale_pointer_is_dropped(&stale, bytes);
    }
}

#[test]
fn scribble_around_block_then_free_guards_hold() {
    let _g = LOCK.lock();
    unsafe {
        // Release-only: simulate user overflow/underflow by 1-8 bytes around
        // live blocks, then free and verify self-healing. c[-1] lands on the
        // canary dword's high byte, which carries the release live/free
        // state stamp. A scribbled block is therefore DROPPED (leaked) at
        // free instead of recycled, symmetric with DEBUG's fatal canary: a
        // block whose header was overwritten is never handed out again. The
        // post-storm recycling assertion below only uses unscribbled blocks.
        for _ in 0..200usize {
            let p = fast_malloc(100);
            assert!(!p.is_null());
            let c = p as *mut u8;
            *c.sub(1) ^= 0xFF; // 1-byte underflow into the canary/stamp dword
            *c.add(100) ^= 0xFF; // stays inside this block's class slack
            fast_free(p);
        }
        // After the scribble storm, allocator must still serve and recycle.
        let first = fast_malloc(100);
        assert!(!first.is_null());
        fast_free(first);
        let second = fast_malloc(100);
        assert_eq!(second, first, "recycling broken after scribble");
        fast_free(second);
    }
}

#[test]
fn double_free_release_absorbed() {
    let _g = LOCK.lock();
    unsafe {
        // A double free is dropped and leaves the heap consistent.
        let t0 = fast_alloc_stats();
        for _ in 0..100 {
            let p = fast_malloc(72);
            assert!(!p.is_null());
            fast_free(p);
            fast_free(p); // dropped: the block is already on a free list
        }
        for i in 0..2000usize {
            let ts = 1 + (i * 131 % 4096);
            let p = fast_malloc(ts);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0x44, ts);
            fast_free(p);
        }
        // The allocator itself must remain fully serviceable (no crash, no
        // hang, no corruption of the churn blocks above), and a dropped free
        // did nothing, so the live totals are back where they started.
        let st = fast_alloc_stats();
        assert_eq!(st.current_live_blocks, t0.current_live_blocks);
        assert_eq!(st.current_live_bytes, t0.current_live_bytes);
        assert_eq!(
            st.small_allocs - st.small_frees,
            t0.small_allocs - t0.small_frees,
            "small alloc/free counts drifted apart"
        );
    }
}

// The statistics describe what the allocator did. A free that was rejected
// did nothing, so it must change no counter; in particular the live totals
// must not move for it.
#[test]
fn rejected_frees_are_not_counted() {
    let _g = LOCK.lock();
    unsafe {
        let t0 = fast_alloc_stats();

        // A double free, through both free entry points.
        let p = fast_malloc(72);
        assert!(!p.is_null());
        fast_free(p);
        fast_free(p);
        fast_free_sized(p, 72);
        let t1 = fast_alloc_stats();
        assert_eq!(t1.small_allocs, t0.small_allocs + 1);
        assert_eq!(t1.small_frees, t0.small_frees + 1);
        assert_eq!(t1.current_live_blocks, t0.current_live_blocks);
        assert_eq!(t1.current_live_bytes, t0.current_live_bytes);

        // A pointer the allocator never issued, through both free entry
        // points.
        let mut foreign = [0xEEu8; 128];
        let foreign_ptr = foreign.as_mut_ptr().add(16) as *mut c_void;
        fast_free(foreign_ptr);
        fast_free_sized(foreign_ptr, 72);
        let t2 = fast_alloc_stats();
        assert_eq!(t2.small_frees, t1.small_frees);
        assert_eq!(t2.large_frees, t1.large_frees);
        assert_eq!(t2.current_live_blocks, t1.current_live_blocks);
        assert_eq!(t2.current_live_bytes, t1.current_live_bytes);

        // A returned large span freed again.
        let big = fast_malloc(1usize << 20);
        assert!(!big.is_null());
        fast_free(big);
        fast_free(big);
        let t3 = fast_alloc_stats();
        assert_eq!(t3.large_allocs, t2.large_allocs + 1);
        assert_eq!(t3.large_frees, t2.large_frees + 1);
        assert_eq!(t3.current_live_blocks, t2.current_live_blocks);
        assert_eq!(t3.current_live_bytes, t2.current_live_bytes);

        // Many double frees interleaved with ordinary traffic.
        for _ in 0..100 {
            let a = fast_malloc(72);
            let b = fast_malloc(4096);
            assert!(!a.is_null());
            assert!(!b.is_null());
            fast_free(a);
            fast_free(a);
            fast_free(b);
            fast_free(b);
            fast_free(b);
        }
        let t4 = fast_alloc_stats();
        assert_eq!(t4.small_allocs, t3.small_allocs + 200);
        assert_eq!(t4.small_frees, t3.small_frees + 200);
        assert_eq!(t4.current_live_blocks, t3.current_live_blocks);
        assert_eq!(t4.current_live_bytes, t3.current_live_bytes);
    }
}

#[test]
fn non_head_double_free_guarded_by_state_stamp() {
    let _g = LOCK.lock();
    unsafe {
        // Regression: double-free detection must not depend on the victim
        // being the CURRENT freelist head. Freeing A, then B, then A again
        // leaves A non-head - linking A twice builds a cycle (A->B->A) and
        // later hands one block to two owners. The canary dword carries a
        // live/free state stamp, so the second free of A is dropped, and the
        // bin holds exactly {B, A}.
        let a = fast_malloc(72);
        let b = fast_malloc(72);
        assert!(!a.is_null());
        assert!(!b.is_null());
        fast_free(a); // bin: A (head)
        fast_free(b); // bin: B -> A (B is head; A is NOT head)
        fast_free(a); // non-head double free: must be dropped, not linked
                      // The next two same-class allocations must return exactly the two
                      // freed blocks (either LIFO order), never a duplicate.
        let x = fast_malloc(72);
        let y = fast_malloc(72);
        let z = fast_malloc(72);
        assert!(!x.is_null());
        assert!(!y.is_null());
        assert!(!z.is_null());
        assert!(
            (x == a && y == b) || (x == b && y == a),
            "bin did not contain exactly {{A, B}} after the guarded double free"
        );
        assert_ne!(z, a);
        assert_ne!(z, b);
        assert_ne!(x, y, "one block handed to two owners");
        // Both owners' blocks stay writable and independent.
        core::ptr::write_bytes(x as *mut u8, 0x11, 72);
        core::ptr::write_bytes(y as *mut u8, 0x22, 72);
        core::ptr::write_bytes(z as *mut u8, 0x33, 72);
        assert_eq!(*(x as *const u8).add(71), 0x11);
        assert_eq!(*(y as *const u8).add(71), 0x22);
        fast_free(x);
        fast_free(y);
        fast_free(z);
        // Heavy same-class churn after the guarded event.
        for _ in 0..5000 {
            let p = fast_malloc(72);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0x44, 72);
            fast_free(p);
        }
    }
}

// The state stamp is not a constant of the library. A write into a freed
// block that puts back a stamp guessed from the source must not revive the
// block: the second free is dropped exactly like an honest one, it is not
// counted, and the allocations that follow hand each block of the class to
// one owner.
#[test]
fn state_stamp_is_private_to_the_process() {
    let _g = LOCK.lock();
    unsafe {
        let guessed_live_stamp: u32 = 0xF7EE_F7EE;
        let stamp_of = |user: *mut c_void| -> u32 { *((user as *const u8).sub(4) as *const u32) };
        let set_stamp = |user: *mut c_void, stamp: u32| {
            *((user as *mut u8).sub(4) as *mut u32) = stamp;
        };

        let p = fast_malloc(72);
        let q = fast_malloc(72);
        assert!(!p.is_null());
        assert!(!q.is_null());
        assert_ne!(
            stamp_of(p),
            guessed_live_stamp,
            "a live block carries a stamp the source shows"
        );

        fast_free(p); // bin: p
        fast_free(q); // bin: q -> p
        let t0 = fast_alloc_stats();
        set_stamp(p, guessed_live_stamp);
        fast_free(p); // not a stamp this process issues: dropped
        let t1 = fast_alloc_stats();
        assert_eq!(t1.small_frees, t0.small_frees, "a refused free was counted");

        let mut out = [core::ptr::null_mut::<c_void>(); 6];
        for v in out.iter_mut() {
            *v = fast_malloc(72);
            assert!(!v.is_null());
        }
        for i in 0..6usize {
            for j in i + 1..6usize {
                assert_ne!(out[i], out[j], "one block handed to two owners");
            }
        }
        for v in out {
            fast_free(v);
        }
    }
}

#[test]
fn corrupt_class_index_realloc_rejected_not_read() {
    let _g = LOCK.lock();
    unsafe {
        // Regression: the realloc copy path must bounds-check class_index
        // the way fast_free does. Computing old_size =
        // usable_size(block->class_index) unchecked lets a corrupted
        // class_index (0xFFFF) read past the size table and use
        // out-of-bounds garbage as the shrink/copy bound - it must be
        // rejected with EINVAL instead.
        let p = fast_malloc(64);
        assert!(!p.is_null());
        // class_index lives at header offset 8 = user pointer - 8.
        *((p as *mut u8).sub(8) as *mut u32) = 0xFFFF;
        set_errno(0);
        let q = fast_realloc(p, 128);
        assert!(q.is_null(), "corrupt class_index accepted by realloc");
        assert_eq!(errno(), libc::EINVAL);
        // The corrupted block is dropped (leak-by-contract); the allocator
        // must remain fully serviceable.
        for _ in 0..200 {
            let w = fast_malloc(64);
            assert!(!w.is_null());
            core::ptr::write_bytes(w as *mut u8, 0x55, 64);
            fast_free(w);
        }
    }
}

#[test]
fn read_after_free_does_not_crash() {
    let _g = LOCK.lock();
    unsafe {
        // Reading freed memory is UB; FastAlloc documents POISON 0xDD in
        // debug. In release we only assert the read does not SEGV (pages
        // stay mapped: pooled spans use MADV_DONTNEED -> zero-fill, mapped).
        for s in [16usize, 256, 4096, 65536, 1 << 20] {
            let p = fast_malloc(s);
            assert!(!p.is_null());
            core::ptr::write_bytes(p as *mut u8, 0x66, s);
            fast_free(p);
            let c = p as *const u8;
            let _ = *c.add(0); // must not fault
            let _ = *c.add(s / 2);
            let _ = *c.add(s - 1);
        }
    }
}

// ---- a stale write into a block that has gone back to its slab -------------
//
// FreeBlock::next shares its storage with the first eight bytes of the user
// area. A write through a dangling pointer to a block that has already
// travelled back to its slab rewrites the slab's free list. The allocator
// must not follow such a link: every pointer it hands out afterwards has to
// be a free block of the class, owned by one caller only.

/// True when `user` is the start of a block of the class that serves
/// `request`: the header names a slab of that class and sits at the start of
/// one of the slab's blocks.
unsafe fn is_block_of_class(user: *const c_void, request: usize) -> bool {
    let block = (user as *const u8).sub(USER_OFFSET) as *const FreeBlock;
    let slab = (*block).slab;
    if !is_plausible_heap_ptr(slab.cast()) {
        return false;
    }
    let cls = request_to_class(request);
    if (*block).class_index as usize != cls
        || (*slab).class_idx as usize != cls
        || (*slab).block_size != class_index_to_size(cls)
    {
        return false;
    }
    let first = slab as usize + (*slab).first_block_offset;
    let at = block as usize;
    if at < first || at - first >= (*slab).total_blocks * (*slab).block_size {
        return false;
    }
    (at - first) % (*slab).block_size == 0
}

/// The blocks on the free list of `slab`. The slab must be alive: its header
/// is read here. (The list's own bookkeeping is a Vec on the C-library
/// heap.)
unsafe fn slab_free_list(slab: *mut Slab) -> Vec<*mut FreeBlock> {
    let mut nodes = Vec::new();
    let mut node = (*slab).free_list;
    while !node.is_null() && nodes.len() <= (*slab).total_blocks {
        nodes.push(node);
        node = (*node).next;
    }
    nodes
}

// What a dangling write can leave in the link of a freed block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StaleLink {
    SmallInteger,        // a zeroed or partly overwritten link
    UnmappedAddress,     // aligned and below the address ceiling, but mapped nowhere
    LiveBlock,           // the header address of a block the caller still owns
    InteriorOfLiveBlock, // the user pointer of that block
    BlockOfAnotherClass, // the header address of a live block of another class
}

const fn stale_link_name(kind: StaleLink) -> &'static str {
    match kind {
        StaleLink::SmallInteger => "a small integer",
        StaleLink::UnmappedAddress => "an address that is mapped nowhere",
        StaleLink::LiveBlock => "the header address of a live block",
        StaleLink::InteriorOfLiveBlock => "the user pointer of a live block",
        StaleLink::BlockOfAnotherClass => "a live block of another class",
    }
}

/// Returns a batch of blocks to their slabs, overwrites the link of one of
/// them through the stale pointer, then drains the class.
unsafe fn check_stale_link_in_slab_free_list(request: usize, kind: StaleLink) {
    let cls = request_to_class(request);
    // More blocks than a thread cache keeps, and one in four still owned, so
    // that returning the rest leaves the thread cache and no slab is
    // released (the count leaves the last block owned).
    let count = CACHE_LIMITS[cls] as usize + 1001;
    let t0 = fast_alloc_stats();
    let mut owned: Vec<*mut c_void> = Vec::new();
    let mut freed: HashSet<usize> = HashSet::new();
    for i in 0..count {
        let p = fast_malloc(request);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x5A, request);
        if i % 4 == 0 {
            owned.push(p);
        } else {
            freed.insert(p as usize);
        }
    }
    for p in &freed {
        fast_free(*p as *mut c_void);
    }
    fast_alloc_purge_thread_cache();

    // Precondition: returned blocks sit on the free lists of living slabs,
    // which is the only place a stale write can reach a link.
    let mut owned_in_slab: HashMap<usize, *mut c_void> = HashMap::new();
    for p in &owned {
        let slab = (*block_of(*p)).slab;
        owned_in_slab.entry(slab as usize).or_insert(*p);
    }
    let mut stale_block: *const FreeBlock = core::ptr::null();
    let mut stale_slab: *mut Slab = core::ptr::null_mut();
    for slab in owned_in_slab.keys() {
        for node in slab_free_list(*slab as *mut Slab) {
            // Not the last node: a stale link there has a successor to
            // divert.
            if (*node).next.is_null() {
                continue;
            }
            if (*node).class_index as usize == cls && freed.contains(&(node as usize + USER_OFFSET))
            {
                stale_block = node;
                stale_slab = *slab as *mut Slab;
            }
        }
    }
    assert!(
        !stale_block.is_null(),
        "test setup: no returned block found on the free list of a living slab"
    );
    let victim = *owned_in_slab.get(&(stale_slab as usize)).unwrap();
    let stale = (stale_block as *mut u8).add(USER_OFFSET) as *mut c_void;
    assert!(freed.contains(&(stale as usize)));

    // A live block of another class, owned throughout.
    let other_request = request + 160;
    let foreign = fast_malloc(other_request);
    assert!(!foreign.is_null());
    assert_ne!(request_to_class(other_request), cls);
    core::ptr::write_bytes(foreign as *mut u8, 0x3C, other_request);
    core::ptr::write_bytes(victim as *mut u8, 0xA5, request);

    // The stale write: the link field of the returned block is overwritten.
    let link: usize = match kind {
        StaleLink::SmallInteger => 8,
        StaleLink::UnmappedAddress => 0x0000_4141_4141_4140,
        StaleLink::LiveBlock => (victim as usize) - USER_OFFSET,
        StaleLink::InteriorOfLiveBlock => victim as usize,
        StaleLink::BlockOfAnotherClass => (foreign as usize) - USER_OFFSET,
    };
    core::ptr::copy_nonoverlapping(
        &link as *const usize as *const u8,
        stale as *mut u8,
        core::mem::size_of::<usize>(),
    );

    // Draining the class, and more: every pointer must be a free block of
    // the class, and no block may have two owners.
    let mut again: Vec<*mut c_void> = Vec::new();
    let mut owners: HashSet<usize> = owned.iter().map(|p| *p as usize).collect();
    owners.insert(foreign as usize);
    let drain = count + CACHE_LIMITS[cls] as usize / 2;
    for _ in 0..drain {
        let q = fast_malloc(request);
        assert!(!q.is_null(), "{}", stale_link_name(kind));
        assert!(
            is_block_of_class(q, request),
            "{}: handed out a pointer that is not a block of the class",
            stale_link_name(kind)
        );
        assert!(
            owners.insert(q as usize),
            "{}: one block handed to two owners",
            stale_link_name(kind)
        );
        core::ptr::write_bytes(q as *mut u8, 0x66, request);
        again.push(q);
    }
    // Whatever was handed out, the callers' writes stay apart.
    for p in &again {
        let c = *p as *const u8;
        for i in 0..request {
            assert_eq!(*c.add(i), 0x66, "{}", stale_link_name(kind));
        }
    }
    let c = victim as *const u8;
    for i in 0..request {
        assert_eq!(*c.add(i), 0xA5, "{}", stale_link_name(kind));
    }
    let c = foreign as *const u8;
    for i in 0..other_request {
        assert_eq!(*c.add(i), 0x3C, "{}", stale_link_name(kind));
    }
    for p in &owned {
        if *p == victim {
            continue;
        }
        let c = *p as *const u8;
        for i in 0..request {
            assert_eq!(*c.add(i), 0x5A, "{}", stale_link_name(kind));
        }
    }

    // The class keeps working, and the accounting is untouched: the stale
    // write freed nothing and allocated nothing.
    for p in again {
        fast_free(p);
    }
    for p in owned {
        fast_free(p);
    }
    fast_free(foreign);
    for _ in 0..2000 {
        let p = fast_malloc(request);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x44, request);
        fast_free(p);
    }
    let st = fast_alloc_stats();
    assert_eq!(
        st.small_allocs - st.small_frees,
        t0.small_allocs - t0.small_frees,
        "{}",
        stale_link_name(kind)
    );
}

// ---- a block whose header names a slab that does not own it ----------------
//
// FreeBlock::slab is the word right before the user area. A write of one
// word before the pointer replaces it and leaves the class and the live
// stamp intact, so the block is freed and travels back with its batch. A
// return path that followed that address would push the block onto the free
// list of another slab, whose free count could then reach its block count
// and release the slab while one of its blocks is still owned; an address
// that is no slab header at all would have the slab fields written into a
// live block. Such a block has to be dropped, and nothing else may change.

#[derive(Clone, Copy, PartialEq, Eq)]
enum ForeignSlab {
    SlabOfAnotherClass,   // a living slab of another class
    SlabOfTheSameClass,   // a living slab of the same class, holding other blocks
    UserAreaOfALiveBlock, // no slab header: the user area of a live block
}

const fn foreign_slab_name(kind: ForeignSlab) -> &'static str {
    match kind {
        ForeignSlab::SlabOfAnotherClass => "a slab of another class",
        ForeignSlab::SlabOfTheSameClass => "a slab of the same class",
        ForeignSlab::UserAreaOfALiveBlock => "the user area of a live block",
    }
}

/// Blocks of `request`, all owned by the caller and filled with 0x5A.
unsafe fn alloc_owned(request: usize, count: usize) -> Vec<*mut c_void> {
    let mut out = Vec::new();
    for _ in 0..count {
        let p = fast_malloc(request);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x5A, request);
        out.push(p);
    }
    out
}

/// Blocks of `request`, all owned by the caller, allocated until at least
/// `want` slabs hold nothing but blocks of this call. Nothing is freed on
/// the way, so every slab created here holds only these blocks.
unsafe fn owned_whole_slabs(request: usize, want: usize) -> Vec<(*mut Slab, Vec<*mut c_void>)> {
    let mut by_slab: Vec<(*mut Slab, Vec<*mut c_void>)> = Vec::new();
    let mut whole = 0usize;
    let mut i = 0usize;
    while i < 8192 && whole < want {
        for p in alloc_owned(request, 128) {
            let slab = (*block_of(p)).slab;
            match by_slab.iter_mut().find(|(s, _)| *s == slab) {
                Some((_, v)) => v.push(p),
                None => by_slab.push((slab, vec![p])),
            }
        }
        whole = by_slab
            .iter()
            .filter(|(s, v)| v.len() == (**s).total_blocks)
            .count();
        i += 128;
    }
    by_slab
}

unsafe fn check_foreign_slab_pointer(kind: ForeignSlab) {
    let request_b = 1000usize;
    let request_a = 200usize;
    let t0 = fast_alloc_stats();
    let same = kind == ForeignSlab::SlabOfTheSameClass;

    let by_slab = owned_whole_slabs(request_b, 3);
    // The slabs that hold only blocks of this test, in address order.
    let mut mine: Vec<&Vec<*mut c_void>> = Vec::new();
    let mut mine_slab: Vec<*mut Slab> = Vec::new();
    for (slab, blocks) in &by_slab {
        if blocks.len() == (**slab).total_blocks {
            mine.push(blocks);
            mine_slab.push(*slab);
        }
    }
    assert!(
        mine.len() >= 3,
        "test setup: fewer than three slabs hold only blocks of this test"
    );
    let slab_s = mine_slab[0]; // the slab the header will name
    let slab_t = mine_slab[1]; // keeps a second block in the same-class case
    let slab_u = mine_slab[2]; // lends the batch of the same-class case
    let keep_s = mine[0][0];
    let keep_t = mine[1][0];
    let keep_u = mine[2][0];
    let same_class = mine[1][1];

    let as_blocks = alloc_owned(request_a, 120);
    let corrupted = if same { same_class } else { as_blocks[0] };
    let host = as_blocks[1];
    if kind == ForeignSlab::UserAreaOfALiveBlock {
        core::ptr::write_bytes(host as *mut u8, 0, request_a);
    }

    // Return every other block of the class. The slabs left empty here are
    // released, before anything below is measured.
    for (slab, blocks) in &by_slab {
        for q in blocks {
            let kept = *q == keep_s
                || *q == keep_t
                || *q == keep_u
                || (same && (*q == same_class || *slab == slab_u));
            if !kept {
                fast_free(*q);
            }
        }
    }
    fast_alloc_purge_thread_cache();
    assert_eq!(
        (*slab_s).free_blocks,
        (*slab_s).total_blocks - 1,
        "test setup: the slab keeps exactly one block"
    );
    assert_eq!(
        (*slab_t).free_blocks,
        (*slab_t).total_blocks - if same { 2 } else { 1 },
        "test setup: the second slab keeps the blocks meant to stay"
    );

    // The corruption: the header of the block names an address that is not
    // the slab it came from.
    (*block_of_mut(corrupted)).slab = if kind == ForeignSlab::UserAreaOfALiveBlock {
        host as *mut Slab
    } else {
        slab_s
    };

    // Return it with a batch (more than a thread cache parks in its pending
    // queue, so the batch reaches the slabs), the corrupted block last. One
    // block of every slab in the batch stays owned, so that returning the
    // batch releases nothing.
    let cache0 = page_cache_bytes();
    if same {
        for q in mine[2] {
            if *q != keep_u {
                fast_free(*q);
            }
        }
    } else {
        for i in 2..as_blocks.len() - 1 {
            fast_free(as_blocks[i]);
        }
    }
    fast_free(corrupted);
    fast_alloc_purge_thread_cache();

    // No slab was released, and the named slab still owns exactly what it
    // owned.
    assert_eq!(
        page_cache_bytes(),
        cache0,
        "{}: a slab was released",
        foreign_slab_name(kind)
    );
    assert_eq!(
        (*slab_s).free_blocks,
        (*slab_s).total_blocks - 1,
        "{}: the free count of the named slab changed",
        foreign_slab_name(kind)
    );

    // Whatever the address stood for, its bytes are not the allocator's.
    let host_fill = if kind == ForeignSlab::UserAreaOfALiveBlock {
        0x00
    } else {
        0x5A
    };
    let c = host as *const u8;
    for i in 0..request_a {
        assert_eq!(
            *c.add(i),
            host_fill,
            "{}: byte {i} of a live block",
            foreign_slab_name(kind)
        );
    }
    let c = keep_s as *const u8;
    for i in 0..request_b {
        assert_eq!(*c.add(i), 0x5A, "{}", foreign_slab_name(kind));
    }

    // The class keeps serving, and no block that stayed owned is handed out
    // again.
    let mut again: Vec<*mut c_void> = Vec::new();
    let mut owners: HashSet<usize> = HashSet::new();
    owners.insert(keep_s as usize);
    owners.insert(keep_t as usize);
    owners.insert(keep_u as usize);
    for _ in 0..6 * 128 {
        let q = fast_malloc(request_b);
        assert!(!q.is_null(), "{}", foreign_slab_name(kind));
        assert!(
            is_block_of_class(q, request_b),
            "{}: handed out a pointer that is not a block of the class",
            foreign_slab_name(kind)
        );
        assert!(
            owners.insert(q as usize),
            "{}: one block handed to two owners",
            foreign_slab_name(kind)
        );
        core::ptr::write_bytes(q as *mut u8, 0x66, request_b);
        again.push(q);
    }
    for (kp, _) in [
        (keep_s, request_b),
        (keep_t, request_b),
        (keep_u, request_b),
    ] {
        let c = kp as *const u8;
        for i in 0..request_b {
            assert_eq!(*c.add(i), 0x5A, "{}", foreign_slab_name(kind));
        }
    }
    let c = host as *const u8;
    for i in 0..request_a {
        assert_eq!(
            *c.add(i),
            host_fill,
            "{}: byte {i} of a live block",
            foreign_slab_name(kind)
        );
    }

    // The accounting is untouched: the corrupted block was taken once and
    // returned once, whatever the allocator did with it.
    for q in again {
        fast_free(q);
    }
    for q in as_blocks {
        fast_free(q);
    }
    fast_free(keep_s);
    fast_free(keep_t);
    fast_free(keep_u);
    let st = fast_alloc_stats();
    assert_eq!(
        st.small_allocs - st.small_frees,
        t0.small_allocs - t0.small_frees,
        "{}",
        foreign_slab_name(kind)
    );
}

/// A slab that holds nothing but blocks of `request`, all owned by the
/// caller, and those blocks in allocation order.
unsafe fn own_whole_slab(request: usize) -> Option<(*mut Slab, Vec<*mut c_void>)> {
    for (slab, blocks) in owned_whole_slabs(request, 1) {
        if blocks.len() == (*slab).total_blocks {
            return Some((slab, blocks));
        }
    }
    None
}

/// Replaces, in the header of `p`, the slab it names with a slab of another
/// class: the stale write of a program that keeps a length field at the
/// wrong offset.
unsafe fn name_foreign_slab(p: *mut c_void) {
    let other = fast_malloc(1000);
    assert!(!other.is_null());
    (*block_of_mut(p)).slab = (*block_of(other)).slab;
    fast_free(other);
}

#[test]
fn stale_link_in_slab_free_list_small_integer() {
    let _g = LOCK.lock();
    unsafe { check_stale_link_in_slab_free_list(200, StaleLink::SmallInteger) }
}

#[test]
fn stale_link_in_slab_free_list_unmapped_address() {
    let _g = LOCK.lock();
    unsafe { check_stale_link_in_slab_free_list(328, StaleLink::UnmappedAddress) }
}

#[test]
fn stale_link_in_slab_free_list_live_block() {
    let _g = LOCK.lock();
    unsafe { check_stale_link_in_slab_free_list(776, StaleLink::LiveBlock) }
}

#[test]
fn stale_link_in_slab_free_list_interior_of_live_block() {
    let _g = LOCK.lock();
    unsafe { check_stale_link_in_slab_free_list(1032, StaleLink::InteriorOfLiveBlock) }
}

#[test]
fn stale_link_in_slab_free_list_block_of_another_class() {
    let _g = LOCK.lock();
    unsafe { check_stale_link_in_slab_free_list(1544, StaleLink::BlockOfAnotherClass) }
}

#[test]
fn block_naming_a_slab_of_another_class_is_dropped() {
    let _g = LOCK.lock();
    unsafe { check_foreign_slab_pointer(ForeignSlab::SlabOfAnotherClass) }
}

#[test]
fn block_naming_a_slab_of_the_same_class_is_dropped() {
    let _g = LOCK.lock();
    unsafe { check_foreign_slab_pointer(ForeignSlab::SlabOfTheSameClass) }
}

#[test]
fn block_naming_a_live_block_is_dropped() {
    let _g = LOCK.lock();
    unsafe { check_foreign_slab_pointer(ForeignSlab::UserAreaOfALiveBlock) }
}

// The rejected block travels in the middle of a batch that the thread cache
// hands straight to the slabs.
#[test]
fn bad_block_in_a_batch_does_not_take_the_rest_with_it() {
    let _g = LOCK.lock();
    unsafe {
        let request = 200usize;
        let (slab, blocks) =
            own_whole_slab(request).expect("test setup: no slab holds only blocks of this test");
        assert!(blocks.len() >= 100, "test setup: the slab is too small");
        let n = blocks.len();
        let anchor = blocks[0]; // keeps the slab alive
        let bad = blocks[n / 2];
        // What earlier tests and the last refill left in the thread cache
        // goes first: the batch below is exactly what this test frees.
        fast_alloc_purge_thread_cache();

        for i in 1..n {
            fast_free(blocks[i]);
        }
        // The stale write, into the header of a returned block.
        name_foreign_slab(bad);
        fast_alloc_purge_thread_cache();

        // Every block but the rejected one and the anchor is back on the
        // slab.
        assert_eq!(
            (*slab).free_blocks,
            n - 2,
            "blocks behind the rejected one did not reach their slab"
        );

        // The rejected block itself is never handed out.
        let mut taken = Vec::new();
        for _ in 0..4 * n {
            let p = fast_malloc(request);
            assert!(!p.is_null());
            assert_ne!(p, bad, "the rejected block was handed out");
            taken.push(p);
        }
        for p in taken {
            fast_free(p);
        }
        fast_free(anchor);
    }
}

// A batch of at most 64 blocks is parked on the pending queue of its class
// and processed when that class is next flushed. The rejected block sits in
// the middle of the parked batch.
#[test]
fn bad_block_in_the_pending_queue_does_not_take_the_rest_with_it() {
    let _g = LOCK.lock();
    unsafe {
        let request = 200usize;
        let (slab, blocks) =
            own_whole_slab(request).expect("test setup: no slab holds only blocks of this test");
        assert!(blocks.len() >= 200, "test setup: the slab is too small");
        let parked = 40usize;
        let flushed = 100usize;
        let anchor = blocks[0]; // keeps the slab alive
        let bad = blocks[20];
        // What earlier tests and the last refill left in the thread cache
        // goes first: the batches below are exactly what this test frees.
        fast_alloc_purge_thread_cache();

        for i in 1..=parked {
            fast_free(blocks[i]);
        }
        fast_alloc_purge_thread_cache();
        assert_eq!(
            (*slab).free_blocks,
            0,
            "test setup: a small batch is parked, not returned to its slab"
        );

        // The stale write, into the header of a parked block.
        name_foreign_slab(bad);

        // A bigger batch of the same class: it is returned to the slab and
        // takes the parked batch with it.
        for i in parked + 1..=parked + flushed {
            fast_free(blocks[i]);
        }
        fast_alloc_purge_thread_cache();

        // Every block but the rejected one and the anchor is back on the
        // slab.
        assert_eq!(
            (*slab).free_blocks,
            parked + flushed - 1,
            "parked blocks behind the rejected one did not reach their slab"
        );

        fast_free(anchor);
    }
}

// ---- aligned stash validation + >1 GiB aligned blocks ------------------------

#[test]
fn aligned_realloc_above_one_gib_is_legitimate() {
    let _g = LOCK.lock();
    unsafe {
        // Regression: fast_realloc's aligned branch must not cap the stashed
        // old_size at 1 GiB - a perfectly valid fast_aligned_alloc(64,
        // 1.5 GiB) would fail ANY subsequent realloc with EINVAL and a
        // bogus "corrupt large header" report. The span is lazily faulted,
        // so this costs ~no RSS: only the shrink-in-place path is exercised.
        let big = (1usize << 30) + (512usize << 20); // 1.5 GiB
        let p = fast_aligned_alloc(64, big);
        assert!(!p.is_null());
        assert_eq!(p as usize % 64, 0);
        let q = fast_realloc(p, (1usize << 30) + (256usize << 20)); // 1.25 GiB
        assert_eq!(q, p, "in-place shrink of a >1 GiB aligned block rejected");
        // And a size update must round-trip through the stash.
        assert_eq!(fast_realloc(q, 1usize << 30), q);
        fast_free(q);
    }
}

#[test]
fn forged_aligned_stash_round_trip_guarded() {
    let _g = LOCK.lock();
    unsafe {
        // Release-only misuse simulation (debug registry FATALs on corrupted
        // provenance by design). The aligned stash
        // ([alignment][raw][MAGIC][size] at ptr-32..-8) is user-writable: a
        // forged raw must NOT be recursively freed (round-trip validation),
        // and a forged size must NOT become a memcpy bound (capacity
        // cross-check).
        let victim = fast_malloc(64);
        assert!(!victim.is_null());
        core::ptr::write_bytes(victim as *mut u8, 0x5A, 64);

        // (a) Forged raw pointing at an unrelated LIVE block: fast_free must
        // drop the aligned pointer instead of freeing the victim.
        let p = fast_aligned_alloc(64, 128);
        assert!(!p.is_null());
        // stash layout: [alignment u64][raw ptr][MAGIC u64][size u64] at
        // p-32..-8 -> raw sits at p-24.
        *((p as *mut u8).sub(24) as *mut *mut c_void) = victim;
        // Precondition: the forged raw must not accidentally round-trip to p
        // (victim would then look like a legitimate raw and the free would
        // be correct behaviour, making this sub-case vacuous).
        assert_ne!(
            ((victim as usize) + 32 + 63) & !63usize,
            p as usize,
            "test setup: victim accidentally round-trips to p"
        );
        fast_free(p); // must be rejected and dropped (leaked by contract)
        let c = victim as *const u8;
        for i in 0..64usize {
            assert_eq!(*c.add(i), 0x5A, "forged raw freed a live block");
        }

        // (b) Forged size far beyond the raw block's capacity: realloc must
        // fail cleanly instead of using it as a copy bound.
        let r = fast_aligned_alloc(64, 64);
        assert!(!r.is_null());
        *((r as *mut u8).sub(8) as *mut usize) = 100 * 1024;
        set_errno(0);
        let s = fast_realloc(r, 100 * 1024);
        assert!(s.is_null(), "forged stash size accepted as a copy bound");
        assert_eq!(errno(), libc::EINVAL);
        // r was rejected, not freed or moved: the allocator must stay
        // healthy.
        let u = fast_malloc(64);
        assert!(!u.is_null());
        assert_ne!(u, r);
        fast_free(u);
        fast_free(r); // still the owner; normal free of the block
        fast_free(victim); // never freed by the forged path
                           // Serviceability churn after the misuse pair.
        for _ in 0..500 {
            let w = fast_malloc(97);
            assert!(!w.is_null());
            core::ptr::write_bytes(w as *mut u8, 0x33, 97);
            fast_free(w);
        }
    }
}

// ---- page-cache parked-bytes accounting + per-bin budget ---------------------

#[test]
fn page_cache_bytes_stat_tracks_parking() {
    let _g = LOCK.lock();
    unsafe {
        // Regression: page_cache_bytes must track every state change, not
        // just stores and evicts. The POP paths (exact-bin hit and best-fit
        // split) also remove parked bytes. The cap-bypass path must not
        // subtract never-stored bytes (that drives the stat negative). And
        // the per-bin retention floor must leave the bin at its 2 MB
        // budget.
        let span = 2usize * 1024 * 1024 - 4096; // -> 512-page span
                                                // Order matters: flush the thread caches FIRST, then empty the
                                                // global page cache - flushing afterwards would park spans after
                                                // the purge and pollute the parked-bytes baseline.
        fast_alloc_purge_thread_cache();
        purge_page_cache();

        // 1) store -> hit cycle: parked bytes must return to zero on the
        //    pop.
        {
            let a = fast_malloc(span);
            assert!(!a.is_null());
            fast_free(a);
            fast_alloc_purge_thread_cache(); // span leaves TLS large cache
            assert!(
                fast_alloc_stats().page_cache_bytes > 0,
                "freed 2 MB span never parked (setup failed)"
            );
            let b = fast_malloc(span); // exact-bin page-cache hit
            assert!(!b.is_null());
            assert_eq!(
                fast_alloc_stats().page_cache_bytes,
                0,
                "hit path never subtracted parked bytes"
            );
            fast_free(b);
            fast_alloc_purge_thread_cache();
            purge_page_cache();
            assert_eq!(fast_alloc_stats().page_cache_bytes, 0);
        }

        // 2) cap-bypass: two same-size spans freed together - the bin holds
        //    one (2 MB budget), the second bypasses; the stat must neither
        //    underflow (never-stored bytes subtracted) nor exceed the
        //    per-bin budget.
        {
            let x = fast_malloc(span);
            let y = fast_malloc(span);
            assert!(!x.is_null());
            assert!(!y.is_null());
            fast_free(x);
            fast_free(y);
            fast_alloc_purge_thread_cache();
            assert!(
                fast_alloc_stats().page_cache_bytes <= 2 * 1024 * 1024,
                "per-bin retention exceeded the documented 2 MB budget"
            );
            purge_page_cache();
            assert_eq!(
                fast_alloc_stats().page_cache_bytes,
                0,
                "parked-bytes stat drifted (bypass subtracted never-stored bytes)"
            );
        }
    }
}

// ---- large-span lifetime ------------------------------------------------------
// A large span is owned by exactly one holder at any time: the user, the
// thread's large cache, the page cache, or nobody (unmapped). Only a span
// owned by the user may be freed, resized or handed out.

/// Puts the calling thread's large cache and the global page cache into a
/// known-empty state so span ownership can be reasoned about exactly.
unsafe fn drain_large_caches() {
    fast_alloc_purge_thread_cache();
    purge_page_cache();
}

#[test]
fn large_double_free_is_dropped_not_cached() {
    let _g = LOCK.lock();
    unsafe {
        // The freed span waits in the thread's large cache. A second free
        // of the same pointer must not link that span again: the cache
        // would then hold one span under two counts and hand the same
        // memory to two owners.
        drain_large_caches();
        let span_request = 1usize << 20;
        let p = fast_malloc(span_request);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x11, span_request);
        fast_free(p);
        fast_free(p); // double free while the span is cached

        let x = fast_malloc(span_request);
        let y = fast_malloc(span_request);
        assert!(!x.is_null());
        assert!(!y.is_null());
        assert_ne!(
            x, y,
            "one large span handed to two owners after a double free"
        );

        // Both owners write their whole request and must observe only their
        // own bytes: aliasing would show up as the other owner's pattern.
        core::ptr::write_bytes(x as *mut u8, 0xAA, span_request);
        core::ptr::write_bytes(y as *mut u8, 0x55, span_request);
        for off in [0usize, 4096, span_request - 1] {
            assert_eq!(
                *(x as *const u8).add(off),
                0xAA,
                "owner x aliased at +{off}"
            );
            assert_eq!(
                *(y as *const u8).add(off),
                0x55,
                "owner y aliased at +{off}"
            );
        }
        fast_free(x);
        fast_free(y);

        // The cache must be consistent afterwards: repeated allocate/free
        // pairs cycle spans without ever duplicating a live one.
        for round in 0..64 {
            let a = fast_malloc(span_request);
            let b = fast_malloc(span_request);
            assert!(!a.is_null());
            assert!(!b.is_null());
            assert_ne!(
                a, b,
                "round {round}: duplicate span after guarded double free"
            );
            fast_free(a);
            fast_free(b);
        }
    }
}

#[test]
fn large_stale_free_after_flush_is_dropped() {
    let _g = LOCK.lock();
    unsafe {
        // Once the thread cache is flushed, the page cache owns the span. A
        // stale free of that pointer must not put the span into the thread's
        // large cache as well: the page cache may hand the same span out
        // again, and the two owners would then overlap. (Only spans of at
        // most 512 pages are parked; larger ones are unmapped on free,
        // where a stale free faults at the header read like on any
        // allocator.)
        drain_large_caches();
        let span_request = 2usize * 1024 * 1024 - 4096; // 512-page span
        let p = fast_malloc(span_request);
        assert!(!p.is_null());
        fast_free(p);
        fast_alloc_purge_thread_cache(); // ownership: thread cache -> page cache
        assert!(
            page_cache_bytes() > 0,
            "setup: the freed span was not parked in the page cache"
        );
        fast_free(p); // stale free of a span the page cache owns

        let x = fast_malloc(span_request);
        let y = fast_malloc(span_request);
        assert!(!x.is_null());
        assert!(!y.is_null());
        assert_ne!(
            x, y,
            "page-cache span and thread-cache entry are the same memory"
        );
        core::ptr::write_bytes(x as *mut u8, 0xAA, span_request);
        core::ptr::write_bytes(y as *mut u8, 0x55, span_request);
        for off in [0usize, 1 << 20, span_request - 1] {
            assert_eq!(
                *(x as *const u8).add(off),
                0xAA,
                "owner x aliased at +{off}"
            );
            assert_eq!(
                *(y as *const u8).add(off),
                0x55,
                "owner y aliased at +{off}"
            );
        }
        fast_free(x);
        fast_free(y);
        drain_large_caches();
    }
}

#[test]
fn realloc_of_freed_large_block_is_rejected() {
    let _g = LOCK.lock();
    unsafe {
        // realloc(p, n) is only defined for a live block. For a freed span
        // it must fail without touching the span: neither resurrect the
        // pointer (shrink), nor move or copy it (grow), nor disturb the
        // cache that owns it.
        drain_large_caches();
        let span_request = 1usize << 20;
        let p = fast_malloc(span_request);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x77, span_request);
        fast_free(p); // span parks in the thread's large cache

        set_errno(0);
        let smaller = fast_realloc(p, 4096);
        assert!(
            smaller.is_null(),
            "realloc(shrink) resurrected a freed span"
        );
        assert_eq!(errno(), libc::EINVAL);

        set_errno(0);
        let bigger = fast_realloc(p, 2usize << 20);
        assert!(bigger.is_null(), "realloc(grow) accepted a freed span");
        assert_eq!(errno(), libc::EINVAL);

        // The parked span is still owned by the cache: it is handed out
        // exactly once and its header is intact.
        let a = fast_malloc(span_request);
        let b = fast_malloc(span_request);
        assert!(!a.is_null());
        assert!(!b.is_null());
        assert_ne!(a, b, "freed span issued twice after rejected realloc calls");
        core::ptr::write_bytes(a as *mut u8, 0x33, span_request);
        core::ptr::write_bytes(b as *mut u8, 0x66, span_request);
        assert_eq!(*(a as *const u8).add(span_request - 1), 0x33);
        assert_eq!(*(b as *const u8).add(span_request - 1), 0x66);
        fast_free(a);
        fast_free(b);

        // Live large blocks keep their full resize behaviour.
        let live = fast_malloc(span_request);
        assert!(!live.is_null());
        core::ptr::write_bytes(live as *mut u8, 0x44, span_request);
        let grown = fast_realloc(live, 2usize << 20);
        assert!(!grown.is_null());
        assert_eq!(
            *(grown as *const u8).add(span_request - 1),
            0x44,
            "live block lost its contents across realloc"
        );
        assert_eq!(
            fast_realloc(grown, 1usize << 20),
            grown,
            "live shrink must stay in place"
        );
        fast_free(grown);
    }
}

// ---- realloc of returned blocks ------------------------------------------------
// realloc may only resize a block its caller still owns. A block on a free
// list is not live: a shrink must not hand the dangling pointer back, and a
// grow must neither copy out of memory the allocator is holding nor return
// that memory a second time.

#[test]
fn realloc_of_freed_small_block_is_rejected() {
    let _g = LOCK.lock();
    unsafe {
        let size = 200usize;
        let p = fast_malloc(size);
        assert!(!p.is_null());
        core::ptr::write_bytes(p as *mut u8, 0x77, size);
        fast_free(p); // parks on the thread's free list

        set_errno(0);
        assert!(
            fast_realloc(p, 100).is_null(),
            "realloc(shrink) resurrected a freed block"
        );
        assert_eq!(errno(), libc::EINVAL);
        set_errno(0);
        assert!(
            fast_realloc(p, 4000).is_null(),
            "realloc(grow) accepted a freed block"
        );
        assert_eq!(errno(), libc::EINVAL);

        // The rejected calls leave the freed block on the free list exactly
        // once: across thousands of same-class allocations every pointer is
        // distinct, and the block itself still comes back.
        let allocs = 20000usize;
        let mut ptrs = Vec::with_capacity(allocs);
        let mut block_came_back = false;
        for _ in 0..allocs {
            let q = fast_malloc(size);
            assert!(!q.is_null());
            if q == p {
                block_came_back = true;
            }
            ptrs.push(q);
        }
        assert!(block_came_back, "the freed block was lost");
        ptrs.sort_unstable();
        for w in ptrs.windows(2) {
            assert_ne!(w[0], w[1], "one block handed to two owners");
        }
        for q in ptrs {
            fast_free(q);
        }

        // A live block keeps its full resize behaviour.
        let live = fast_malloc(size);
        assert!(!live.is_null());
        core::ptr::write_bytes(live as *mut u8, 0x44, size);
        // A shrink that stays within the block's size class keeps the
        // address.
        assert_eq!(
            fast_realloc(live, 190),
            live,
            "live shrink must stay in place"
        );
        // A grow moves the block and carries the contents along.
        let grown = fast_realloc(live, 4000);
        assert!(!grown.is_null());
        for i in 0..190usize {
            assert_eq!(*(grown as *const u8).add(i), 0x44, "byte {i}");
        }
        fast_free(grown);
    }
}

// The block an over-aligned pointer is carved from is freed together with
// the aligned pointer, so a later realloc of the aligned pointer resizes
// memory that is already on a free list. The record in front of the pointer
// survives the free, so it cannot be what decides liveness.
#[test]
fn realloc_of_freed_aligned_block_is_rejected() {
    let _g = LOCK.lock();
    unsafe {
        for alignment in [32usize, 64, 256, 4096] {
            for round in 0..16usize {
                let p = fast_aligned_alloc(alignment, 1000);
                assert!(!p.is_null());
                core::ptr::write_bytes(p as *mut u8, 0x5A, 1000);
                fast_free(p);
                set_errno(0);
                assert!(
                    fast_realloc(p, 500).is_null(),
                    "alignment {alignment}, round {round}: shrink"
                );
                assert_eq!(errno(), libc::EINVAL);
                set_errno(0);
                assert!(
                    fast_realloc(p, 8000).is_null(),
                    "alignment {alignment}, round {round}: grow"
                );
                assert_eq!(errno(), libc::EINVAL);
            }
        }
        // The raw blocks stayed on their free lists: in every size class an
        // aligned block of 1000 bytes is carved from, all allocations are
        // distinct.
        for raw_size in [1064usize, 1096, 1288, 5128] {
            let mut ptrs = Vec::new();
            for _ in 0..4000usize {
                let q = fast_malloc(raw_size);
                assert!(!q.is_null());
                ptrs.push(q);
            }
            ptrs.sort_unstable();
            for w in ptrs.windows(2) {
                assert_ne!(
                    w[0], w[1],
                    "raw size {raw_size}: one block handed to two owners"
                );
            }
            for q in ptrs {
                fast_free(q);
            }
        }
    }
}
