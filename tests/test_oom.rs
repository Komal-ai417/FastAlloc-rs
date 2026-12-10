//! Port of `tests/test_oom.cpp` — OOM injection through the test seam:
//! allocation failures are clean, null-returning, and the allocator stays
//! usable afterwards.

use std::sync::{Mutex, MutexGuard};

use fastalloc::testing::{get_oom_countdown, set_oom_countdown};
use fastalloc::{fast_calloc, fast_free, fast_malloc, fast_realloc};

// The OOM countdown is process-global: the injection tests must not run in
// parallel (the C++ suite runs them sequentially in one binary too).
static OOM_LOCK: Mutex<()> = Mutex::new(());
fn lock_oom() -> MutexGuard<'static, ()> {
    OOM_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn countdown_decrements_and_recovers() {
    let _oom_guard = lock_oom();
    set_oom_countdown(3);
    assert_eq!(get_oom_countdown(), 3);
    unsafe {
        // Three new slabs/spans fail, the next allocation succeeds.
        let mut failures = 0;
        for _ in 0..10 {
            // Force fresh slab carving: sizes rarely used before this test.
            let p = fast_malloc(8064);
            if p.is_null() {
                failures += 1;
            } else {
                core::ptr::write_bytes(p.cast::<u8>(), 0x11, 8064);
                fast_free(p);
            }
        }
        assert_eq!(failures, 3, "expected exactly 3 OOM failures");
        assert_eq!(get_oom_countdown(), 0);
    }
    set_oom_countdown(0);
}

#[test]
fn oom_fails_cleanly_with_null() {
    let _oom_guard = lock_oom();
    unsafe {
        set_oom_countdown(1);
        let p = fast_malloc(1024 * 1024); // large path: fresh span
        set_oom_countdown(0);
        assert!(p.is_null());
        // The allocator remains usable afterwards (verified by the OOM
        // injection unit tests of the C++ suite).
        let q = fast_malloc(1024 * 1024);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn oom_realloc_failure_preserves_original() {
    let _oom_guard = lock_oom();
    unsafe {
        let p = fast_malloc(64);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0x5A, 64);

        set_oom_countdown(1);
        // large growth needs a new span
        let q = fast_realloc(p, 64 * 1024 * 1024);
        set_oom_countdown(0);
        assert!(q.is_null());

        // Original intact and freeable.
        assert_eq!(*(p as *mut u8).add(0), 0x5A);
        assert_eq!(*(p as *mut u8).add(63), 0x5A);
        fast_free(p);
    }
}

#[test]
fn oom_calloc_returns_null() {
    let _oom_guard = lock_oom();
    unsafe {
        set_oom_countdown(1);
        let p = fast_calloc(64 * 1024, 16);
        set_oom_countdown(0);
        assert!(p.is_null());
    }
}

#[test]
fn oom_slow_path_only() {
    let _oom_guard = lock_oom();
    unsafe {
        // The fast path is unaffected: with a countdown armed, allocations
        // served from the TLS bins still succeed.
        // Warm the class-16 bin first (the warm-up itself needs a slab).
        let warm = fast_malloc(16);
        assert!(!warm.is_null());
        fast_free(warm);
        set_oom_countdown(1);
        // now alloc/free cycles served from the warm bin / slab free lists
        let mut ok = 0;
        for _ in 0..64 {
            let p = fast_malloc(16);
            if !p.is_null() {
                ok += 1;
                fast_free(p);
            }
        }
        set_oom_countdown(0);
        assert!(ok > 0, "fast path was affected by the OOM countdown");
    }
}

#[test]
fn unrepresentable_sizes_fail_like_oom() {
    unsafe {
        // A request whose rounding overflows is refused the same way: null.
        // (SIZE_MAX - header - page slack cannot be represented.)
        let huge = usize::MAX - 16;
        let p = fast_malloc(huge);
        assert!(p.is_null());
        // calloc num*size overflow also returns null.
        assert!(fast_calloc(usize::MAX / 2 + 1, 2).is_null());
    }
}

#[test]
fn many_repeated_oom_rounds_stay_usable() {
    let _oom_guard = lock_oom();
    unsafe {
        for round in 0..32usize {
            set_oom_countdown(1);
            let a = fast_malloc(128 * 1024 + round * 4096);
            set_oom_countdown(0);
            assert!(a.is_null(), "round {round}: expected OOM failure");
            let b = fast_malloc(4096 + round * 16);
            assert!(!b.is_null(), "round {round}: allocator unusable after OOM");
            core::ptr::write_bytes(b.cast::<u8>(), 0x66, 4096 + round * 16);
            fast_free(b);
        }
    }
}

// Drop the thread large cache and the global page-span cache so the next
// large allocation is guaranteed to require a fresh OS mapping
// (C++ PurgeAll).
fn purge_all() {
    fastalloc::fast_alloc_purge_thread_cache();
    fastalloc::testing::purge_page_cache();
}

// Previously allocated memory must stay valid through a long OOM episode
// (C++ ExistingMemoryStaysValidDuringOom).
#[test]
fn existing_memory_stays_valid_during_oom() {
    let _oom_guard = lock_oom();
    unsafe {
        let a = fast_malloc(256);
        assert!(!a.is_null());
        core::ptr::write_bytes(a.cast::<u8>(), 0x77, 256);

        purge_all();
        set_oom_countdown(100);
        for i in 0..100usize {
            assert!(
                fast_malloc(9999 + i * 4096 + 1).is_null(),
                "iteration {i}: the injected OOM never fired"
            );
        }
        assert_eq!(get_oom_countdown(), 0);

        // 'a' untouched through the whole OOM episode.
        for i in 0..256 {
            assert_eq!(*(a as *const u8).add(i), 0x77, "byte {i}");
        }
        fast_free(a);
    }
}

// Drain the partial slab for one class by allocating repeatedly: once the
// arena needs a FRESH slab, the injected OOM fires, and everything held
// stays valid and freeable afterwards (C++ SmallAllocationFailsCleanly).
// The C++ case runs after the whole validate binary warmed the class; this
// binary runs it cold, so the partial slab is established here first.
#[test]
fn oom_small_allocation_fails_cleanly_with_held_blocks() {
    let _oom_guard = lock_oom();
    unsafe {
        for _ in 0..8 {
            let warm = fast_malloc(1237);
            assert!(!warm.is_null());
            fast_free(warm);
        }

        set_oom_countdown(1);
        let mut held: Vec<*mut core::ffi::c_void> = Vec::new();
        loop {
            let p = fast_malloc(1237);
            if p.is_null() {
                break;
            }
            held.push(p);
            assert!(held.len() < 100_000, "OOM never fired");
        }
        assert!(!held.is_empty(), "the class worked before the failure");
        assert_eq!(get_oom_countdown(), 0);
        set_oom_countdown(0);

        // Allocator fully recovered.
        let q = fast_malloc(1237);
        assert!(!q.is_null());
        core::ptr::write_bytes(q.cast::<u8>(), 0, 1237);
        fast_free(q);

        for h in held {
            fast_free(h);
        }
    }
}

// POSIX asks of malloc that a failed allocation reports ENOMEM. A request
// that cannot be represented is refused the same way; an unsupported
// alignment reports EINVAL (C++ RefusedAllocationReportsErrno).
#[test]
#[cfg(unix)]
fn refused_allocation_reports_errno() {
    let _oom_guard = lock_oom();
    unsafe {
        let errno = || *libc::__errno_location();
        *libc::__errno_location() = 0;

        purge_all();
        set_oom_countdown(2);
        assert!(fast_malloc(1 << 20).is_null());
        assert_eq!(errno(), libc::ENOMEM, "malloc under OOM");
        *libc::__errno_location() = 0;
        assert!(fast_calloc(1024, 4096).is_null());
        assert_eq!(errno(), libc::ENOMEM, "calloc under OOM");
        set_oom_countdown(0);

        *libc::__errno_location() = 0;
        assert!(fast_malloc(usize::MAX).is_null());
        assert_eq!(errno(), libc::ENOMEM, "unrepresentable malloc");
        *libc::__errno_location() = 0;
        assert!(fast_calloc(usize::MAX, 3).is_null());
        assert_eq!(errno(), libc::ENOMEM, "calloc product overflow");
        // size + alignment + 32 does not fit in size_t.
        *libc::__errno_location() = 0;
        assert!(fastalloc::fast_aligned_alloc(64, usize::MAX - 100).is_null());
        assert_eq!(errno(), libc::ENOMEM, "aligned size overflow");
        purge_all();
        set_oom_countdown(1);
        *libc::__errno_location() = 0;
        assert!(fastalloc::fast_aligned_alloc(64, 1 << 20).is_null());
        assert_eq!(errno(), libc::ENOMEM, "aligned under OOM");
        set_oom_countdown(0);

        for &alignment in &[0usize, 48, 8192] {
            *libc::__errno_location() = 0;
            assert!(
                fastalloc::fast_aligned_alloc(alignment, 16).is_null(),
                "alignment {alignment}"
            );
            assert_eq!(errno(), libc::EINVAL, "alignment {alignment}");
        }

        // The allocator is unaffected by the refusals.
        let p = fast_malloc(1 << 20);
        assert!(!p.is_null());
        fast_free(p);
    }
}

// A realloc that cannot get the memory for the new size returns null and
// reports ENOMEM, and the old block is still there, unchanged — for the
// small-block copy path and the over-aligned grow-copy path alike
// (C++ ReallocFailureReportsErrnoAndKeepsTheBlock).
#[test]
#[cfg(unix)]
fn oom_realloc_failure_reports_errno_and_keeps_block() {
    let _oom_guard = lock_oom();
    unsafe {
        let errno = || *libc::__errno_location();

        // Copy path: a small block grown into a large one.
        let small = fast_malloc(100);
        assert!(!small.is_null());
        core::ptr::write_bytes(small.cast::<u8>(), 0x77, 100);
        purge_all();
        set_oom_countdown(1);
        *libc::__errno_location() = 0;
        assert!(fast_realloc(small, 1 << 20).is_null());
        assert_eq!(errno(), libc::ENOMEM, "small grow under OOM");
        set_oom_countdown(0);
        for i in 0..100 {
            assert_eq!(*(small as *const u8).add(i), 0x77, "small byte {i}");
        }

        // Grow-copy path of an over-aligned block.
        let aligned = fastalloc::fast_aligned_alloc(64, 100);
        assert!(!aligned.is_null());
        assert_eq!((aligned as usize) % 64, 0);
        core::ptr::write_bytes(aligned.cast::<u8>(), 0x99, 100);
        purge_all();
        set_oom_countdown(1);
        *libc::__errno_location() = 0;
        assert!(fast_realloc(aligned, 1 << 20).is_null());
        assert_eq!(errno(), libc::ENOMEM, "aligned grow under OOM");
        set_oom_countdown(0);
        for i in 0..100 {
            assert_eq!(*(aligned as *const u8).add(i), 0x99, "aligned byte {i}");
        }

        // Both blocks still resize and free normally afterwards.
        let grown = fast_realloc(small, 1 << 20);
        assert!(!grown.is_null());
        for i in 0..100 {
            assert_eq!(*(grown as *const u8).add(i), 0x77, "grown byte {i}");
        }
        fast_free(grown);
        fast_free(aligned);
    }
}
