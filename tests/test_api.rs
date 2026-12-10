//! Port of `tests/test_api.cpp` + `tests/test_main.cpp`.
//!
//! Public API behaviour tests: malloc / free / calloc / realloc, zero-size
//! semantics, null handling, alignment guarantees, calloc overflow guard.

use std::collections::HashSet;

use fastalloc::{
    fast_aligned_alloc, fast_alloc_stats, fast_calloc, fast_free, fast_free_sized, fast_malloc,
    fast_realloc, FastAllocStats,
};

// ---------------------------------------------------------------------------
// test_main.cpp
// ---------------------------------------------------------------------------
#[test]
fn basic_allocation() {
    unsafe {
        let ptr = fast_malloc(64);
        assert!(!ptr.is_null());
        fast_free(ptr);
    }
}

#[test]
fn large_allocation() {
    unsafe {
        let ptr = fast_malloc(1024 * 1024); // 1MB
        assert!(!ptr.is_null());
        // Write some data to ensure it's mapped correctly
        let c = ptr.cast::<u8>();
        *c.add(0) = b'X';
        *c.add(1024 * 1024 - 1) = b'Y';
        assert_eq!(*c.add(0), b'X');
        assert_eq!(*c.add(1024 * 1024 - 1), b'Y');
        fast_free(ptr);
    }
}

#[test]
fn multiple_allocations() {
    unsafe {
        let mut ptrs = Vec::new();
        for i in 0..1000usize {
            let ptr = fast_malloc(i % 512 + 1);
            assert!(!ptr.is_null());
            ptrs.push(ptr);
        }
        for ptr in ptrs {
            fast_free(ptr);
        }
    }
}

#[test]
fn realloc_and_calloc() {
    unsafe {
        let mut ptr = fast_calloc(10, core::mem::size_of::<i32>()) as *mut i32;
        assert!(!ptr.is_null());
        for i in 0..10 {
            assert_eq!(*ptr.add(i), 0);
            *ptr.add(i) = i as i32;
        }
        ptr = fast_realloc(ptr.cast(), 20 * core::mem::size_of::<i32>()) as *mut i32;
        assert!(!ptr.is_null());
        for i in 0..10 {
            assert_eq!(*ptr.add(i), i as i32);
        }
        fast_free(ptr.cast());
    }
}

#[test]
fn multi_threading() {
    // Tests thread-local caches and global heap sync. Workers record
    // failures locally; the main thread asserts on the results.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let null_allocs = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            let null_allocs = &null_allocs;
            s.spawn(move || unsafe {
                let mut ptrs = Vec::new();
                for _ in 0..10_000 {
                    let ptr = fast_malloc(32); // Trigger slab allocations rapidly
                    if ptr.is_null() {
                        null_allocs.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    ptrs.push(ptr);
                }
                for ptr in ptrs {
                    fast_free(ptr);
                }
            });
        }
    });
    assert_eq!(null_allocs.load(Ordering::Relaxed), 0);
}

// ---------------------------------------------------------------------------
// test_api.cpp
// ---------------------------------------------------------------------------
#[test]
fn malloc_free_basic() {
    unsafe {
        let p = fast_malloc(64);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0xAB, 64);
        fast_free(p);
    }
}

#[test]
fn free_null_is_noop() {
    unsafe {
        fast_free(core::ptr::null_mut()); // must not crash
    }
}

// Pointers in the null page can never be heap blocks: that page is never
// mapped. The allocator must ignore such pointers safely without crashing in
// both release and debug modes.
#[test]
fn free_non_canonical_pointer_is_dropped_not_fatal() {
    unsafe {
        fast_free(0x10 as *mut core::ffi::c_void); // low invalid address
        fast_free(0x1000 as *mut core::ffi::c_void); // anywhere in the null page
        fast_free_sized(0x20 as *mut core::ffi::c_void, 8); // sized path, same guard
        let live = fast_malloc(32); // allocator still serviceable
        assert!(!live.is_null());
        core::ptr::write_bytes(live.cast::<u8>(), 0x5A, 32);
        fast_free(live);
    }
}

// Sized deallocation with an incorrect size hint must route the block through
// its true size class derived from its header, preventing freelist corruption.
#[test]
fn free_sized_wrong_hint_routes_to_true_class() {
    unsafe {
        let p = fast_malloc(8); // true class: request_to_class(8 + 16) -> 1
        assert!(!p.is_null());
        // Free with a hint that maps to a DIFFERENT class (64 -> class 4).
        fast_free_sized(p, 64);
        // The block must come back from a class-1 allocation (its true bin),
        // not be lost in the class-4 bin.
        let again = fast_malloc(8);
        assert!(!again.is_null());
        assert_eq!(again, p); // recycled through the correct bin
        fast_free(again);

        // Allocator stays fully serviceable afterwards.
        for _ in 0..256 {
            let q = fast_malloc(48);
            assert!(!q.is_null());
            fast_free_sized(q, 48); // matching hint: fast path
        }
    }
}

// Non-canonical pointer guard: pointers in the non-canonical upper range
// (>= 2^47) or misaligned addresses must be dropped safely across free and
// realloc entry points without causing hardware faults.
#[test]
fn free_non_canonical_high_pointer_is_dropped_not_fatal() {
    unsafe {
        // Non-canonical addresses (>= 2^47).
        fast_free(0xd90b6085fe368400usize as *mut core::ffi::c_void);
        // The canonical boundary itself and beyond.
        fast_free(0x0000_8000_0000_0000usize as *mut core::ffi::c_void);
        fast_free(0xffff_ffff_ff60_0000usize as *mut core::ffi::c_void);
        // Same class through the sized and realloc paths.
        fast_free_sized(0xd90b6085fe368400usize as *mut core::ffi::c_void, 8);
        let r = fast_realloc(0xd90b6085fe368400usize as *mut core::ffi::c_void, 128);
        assert!(r.is_null());

        // Allocator stays fully serviceable afterwards.
        let live = fast_malloc(64);
        assert!(!live.is_null());
        core::ptr::write_bytes(live.cast::<u8>(), 0x5A, 64);
        fast_free(live);
    }
}

// A pointer the allocator never issued must not enter a free list. Release
// builds decide "is this a live large block?" only by a marker the allocator
// itself wrote - never by an empty slot followed by a page-rounded size, a
// pattern found in ordinary user memory (zeroed padding followed by a
// length).
#[test]
#[cfg(not(feature = "debug-mode"))]
fn foreign_pointer_is_not_taken_for_a_large_block() {
    unsafe {
        // The bytes are laid out inside a block the allocator owns: only for
        // a pointer in its memory do the large-block checks run at all.
        const HOLDER_SIZE: usize = 512;
        let foreign = fast_malloc(HOLDER_SIZE) as *mut u8;
        assert!(!foreign.is_null());
        core::ptr::write_bytes(foreign, 0xEE, HOLDER_SIZE);
        let user = foreign.add(32);
        core::ptr::write_bytes(foreign.add(16), 0, 8); // empty slot
        (foreign.add(24) as *mut usize).write_unaligned(16384); // page-rounded size
        fast_free(user.cast());

        // A 12000-byte request rounds to a 12288-byte span, the size class in
        // which a 16384-byte entry is looked up: a cached foreign pointer
        // would be returned from here.
        for _ in 0..8 {
            let p = fast_malloc(12000) as *mut u8;
            assert!(!p.is_null());
            assert!(
                !(p >= foreign && p < foreign.add(HOLDER_SIZE)),
                "a pointer the allocator never issued was handed out"
            );
            fast_free(p.cast());
        }

        // Nor may realloc read through the foreign pointer as a span.
        let r = fast_realloc(user.cast(), 32 * 1024);
        assert!(r.is_null());
        fast_free(foreign.cast());
    }
}

#[test]
fn free_misaligned_pointer_is_dropped_not_fatal() {
    unsafe {
        // Inside the range where the program's objects live, but NOT 16-byte
        // aligned: every real FastAlloc user pointer is 16-aligned by
        // construction (fast_aligned_alloc clamps alignment to >= 16), so a
        // misaligned value is forged or shifted.
        fast_free(0x0000_7f00_0000_1008usize as *mut core::ffi::c_void);
        fast_free(0x0000_5555_5555_555dusize as *mut core::ffi::c_void);
        fast_free_sized(0x0000_7f00_0000_1008usize as *mut core::ffi::c_void, 16);
        let r = fast_realloc(0x0000_7f00_0000_1008usize as *mut core::ffi::c_void, 64);
        assert!(r.is_null());

        let live = fast_malloc(48);
        assert!(!live.is_null());
        fast_free_sized(live, 48); // matching-hint fast path still works
    }
}

// Every pointer the allocator hands out must satisfy the user-pointer
// plausibility predicate across small, large, and aligned allocation paths.
#[test]
fn all_returns_pass_full_plausibility() {
    unsafe {
        let sizes = [
            1usize,
            8,
            16,
            24,
            64,
            100,
            256,
            1024,
            4096,
            8192,
            8193,
            16 * 1024,
            256 * 1024,
            1024 * 1024,
        ];
        for &size in &sizes {
            let p = fast_malloc(size);
            assert!(!p.is_null(), "size={size}");
            assert!(fastalloc::plausibility::is_plausible_user_ptr(p));
            fast_free_sized(p, size);
        }
        for &align in &[16usize, 32, 64, 4096] {
            let p = fast_aligned_alloc(align, 128);
            assert!(!p.is_null());
            assert!(fastalloc::plausibility::is_plausible_user_ptr(p));
            assert_eq!((p as usize) % align, 0);
            fast_free(p);
        }
    }
}

#[test]
fn malloc_zero_returns_unique_non_null() {
    unsafe {
        // Documented policy (glibc-compatible): unique non-null pointer.
        let a = fast_malloc(0);
        let b = fast_malloc(0);
        assert!(!a.is_null());
        assert!(!b.is_null());
        assert_ne!(a, b); // unique per allocation
                          // The pointer must be usable as a 1-byte allocation.
        *(a as *mut u8) = 7;
        assert_eq!(*(a as *mut u8), 7);
        fast_free(a);
        fast_free(b);
    }
}

#[test]
fn calloc_zero_size_returns_non_null() {
    unsafe {
        let a = fast_calloc(0, 16);
        let b = fast_calloc(16, 0);
        assert!(!a.is_null());
        assert!(!b.is_null());
        fast_free(a);
        fast_free(b);
    }
}

#[test]
fn calloc_zeroes_memory() {
    unsafe {
        let p = fast_calloc(1024, 1) as *mut u8;
        assert!(!p.is_null());
        for i in 0..1024 {
            assert_eq!(*p.add(i), 0, "byte {i} not zeroed");
        }
        fast_free(p.cast());
    }
}

#[test]
fn calloc_overflow_guard() {
    unsafe {
        // num * size would overflow usize -> must return null.
        let max = usize::MAX;
        assert!(fast_calloc(max / 2 + 1, 2).is_null());
        assert!(fast_calloc(2, max / 2 + 1).is_null());
        assert!(fast_calloc(max, max).is_null());
    }
}

#[test]
fn realloc_null_acts_as_malloc() {
    unsafe {
        let p = fast_realloc(core::ptr::null_mut(), 128);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 1, 128);
        fast_free(p);
    }
}

#[test]
fn realloc_zero_acts_as_free() {
    unsafe {
        let p = fast_malloc(128);
        assert!(!p.is_null());
        // C11 semantics: frees, returns null.
        assert!(fast_realloc(p, 0).is_null());
        // p was freed: allocating the same class again must work.
        let q = fast_malloc(128);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn alignment_16_for_all_sizes() {
    const SIZES: &[usize] = &[
        1,
        2,
        3,
        5,
        7,
        8,
        15,
        16,
        17,
        24,
        31,
        32,
        33,
        48,
        63,
        64,
        65,
        100,
        127,
        128,
        129,
        255,
        256,
        257,
        511,
        512,
        1000,
        1024,
        1025,
        4095,
        4096,
        4097,
        8175,
        8176,
        8177,
        8192,
        8193,
        16384,
        65536,
        1024 * 1024,
        4 * 1024 * 1024 + 137,
    ];
    unsafe {
        for &s in SIZES {
            let p = fast_malloc(s);
            assert!(!p.is_null(), "size {s}");
            assert_eq!((p as usize) % 16, 0, "size {s} not 16-byte aligned");
            fast_free(p);
        }
    }
}

#[test]
fn every_byte_of_requested_image_is_writable() {
    // Touch every byte of the requested size for boundary sizes: off-by-one
    // in size-class math would corrupt the next block's metadata.
    unsafe {
        for s in 1..=512usize {
            let p = fast_malloc(s) as *mut u8;
            assert!(!p.is_null(), "size {s}");
            for i in 0..s {
                *p.add(i) = (i & 0xFF) as u8;
            }
            for i in 0..s {
                assert_eq!(*p.add(i), (i & 0xFF) as u8, "size {s} byte {i} corrupted");
            }
            fast_free(p.cast());
        }
    }
}

#[test]
fn unique_pointers() {
    unsafe {
        let mut ptrs = Vec::new();
        let mut unique = HashSet::new();
        for _ in 0..1000 {
            let p = fast_malloc(64);
            assert!(!p.is_null());
            ptrs.push(p);
            unique.insert(p);
        }
        assert_eq!(ptrs.len(), unique.len()); // no duplicates handed out
        for p in ptrs {
            fast_free(p);
        }
    }
}

#[test]
fn free_sized_matches_free() {
    unsafe {
        // fast_free_sized must produce the same state as fast_free.
        let a = fast_malloc(100);
        assert!(!a.is_null());
        fast_free_sized(a, 100);

        let b = fast_malloc(300);
        assert!(!b.is_null());
        fast_free_sized(b, 300);

        let c = fast_malloc(5000);
        assert!(!c.is_null());
        fast_free_sized(c, 5000);

        // Allocator still healthy afterwards:
        let d = fast_malloc(100);
        assert!(!d.is_null());
        fast_free(d);
    }
}

#[test]
fn free_sized_null_is_noop() {
    unsafe {
        fast_free_sized(core::ptr::null_mut(), 64);
    }
}

#[test]
fn free_sized_wrong_hint_falls_back_safely() {
    unsafe {
        // A size hint that routes to "large" while the block is small must
        // not corrupt anything: the implementation falls back to the general
        // path.
        let p = fast_malloc(64);
        assert!(!p.is_null());
        fast_free_sized(p, 64 * 1024); // deliberately wrong hint
                                       // Allocator healthy?
        let q = fast_malloc(64);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn realloc_grows_and_shrinks_data() {
    unsafe {
        let mut p = fast_malloc(64) as *mut u8;
        assert!(!p.is_null());
        for i in 0..64 {
            *p.add(i) = i as u8;
        }

        p = fast_realloc(p.cast(), 256) as *mut u8;
        assert!(!p.is_null());
        for i in 0..64 {
            assert_eq!(*p.add(i), i as u8);
        }
        for i in 64..256 {
            *p.add(i) = 0xCD;
        }

        p = fast_realloc(p.cast(), 32) as *mut u8; // shrink
        assert!(!p.is_null());
        for i in 0..32 {
            assert_eq!(*p.add(i), i as u8);
        }

        fast_free(p.cast());
    }
}

#[test]
fn realloc_failure_preserves_original() {
    unsafe {
        // OOM on realloc: original block must stay valid and unfreed.
        let p = fast_malloc(64);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0x5A, 64);

        fastalloc::testing::set_oom_countdown(1);
        // large growth needs a new span
        let q = fast_realloc(p, 64 * 1024 * 1024);
        fastalloc::testing::set_oom_countdown(0);
        assert!(q.is_null());

        // Original intact?
        assert_eq!(*(p as *mut u8).add(0), 0x5A);
        assert_eq!(*(p as *mut u8).add(63), 0x5A);
        fast_free(p); // and still freeable
    }
}

#[test]
fn stats_basics() {
    unsafe {
        let before = fast_alloc_stats();

        let p = fast_malloc(64);
        assert!(!p.is_null());
        // (The C++ asserts +1 exactly: its suite runs sequentially. The
        // Rust test binary runs tests in parallel, so the process-global
        // counters may move by other tests' work in between; exact deltas
        // are asserted in the serialized test_stats_balance binary.)
        let mid = fast_alloc_stats();
        assert!(mid.small_allocs > before.small_allocs);

        fast_free(p);
        let after = fast_alloc_stats();
        assert!(after.small_frees > before.small_frees);
        // (Under debug-mode the registry is exact, but this binary's tests
        // run in parallel: other tests hold live blocks between the two
        // snapshots. The exact net-zero balance is asserted in the
        // serialized test_stats_balance binary.)
        let _ = FastAllocStats::default();
    }
}

// Every returned pointer lies inside the allocator's recorded mapping
// range; the range bounds themselves are rejected by free/realloc and no
// frees are counted for them (C++ RangeBoundsAreRejectedAndEveryBlockLies
// Inside, skipped under the debug registry exactly like the C++ GTEST_SKIP).
// The exact counters assertion needs a process where no other test runs,
// so the body re-executes itself (like the C++ runs serially in gtest).
#[cfg(not(feature = "debug-mode"))]
const RANGE_CHILD: &str = "FASTALLOC_TEST_RANGE_CHILD";

#[test]
#[cfg(not(feature = "debug-mode"))]
fn range_bounds_rejected_and_blocks_lie_inside() {
    if std::env::var(RANGE_CHILD).is_ok() {
        range_bounds_body();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new(exe)
        .env(RANGE_CHILD, "1")
        .args([
            "--exact",
            "range_bounds_rejected_and_blocks_lie_inside",
            "--nocapture",
        ])
        .status()
        .unwrap();
    assert!(status.success(), "child (range bounds) failed");
}

#[cfg(not(feature = "debug-mode"))]
fn range_bounds_body() {
    use fastalloc::plausibility::{
        heap_address_ceiling, heap_address_floor, is_plausible_heap_ptr, is_plausible_user_ptr,
    };
    use fastalloc::{fast_free, fast_free_sized, fast_malloc, fast_realloc};

    unsafe {
        let small = fast_malloc(48);
        let big = fast_malloc(3usize << 20);
        let over_aligned = fastalloc::fast_aligned_alloc(4096, 1000);
        assert!(!small.is_null());
        assert!(!big.is_null());
        assert!(!over_aligned.is_null());

        let floor = heap_address_floor();
        let ceiling = heap_address_ceiling();
        assert!(ceiling > floor);
        assert_eq!(floor % 4096, 0, "floor not page-aligned");
        assert_eq!(ceiling % 4096, 0, "ceiling not page-aligned");
        for p in [small, big, over_aligned] {
            let v = p as usize;
            assert!(v >= floor, "{p:p} below floor");
            assert!(v < ceiling, "{p:p} at/above ceiling");
            assert!(is_plausible_user_ptr(p), "{p:p} not plausible");
        }
        // The bounds belong to the allocator's memory, but no user pointer
        // can sit there: the lowest mapping begins with a header and the
        // highest one ends with a block.
        assert!(is_plausible_heap_ptr(floor as *const core::ffi::c_void));
        for bound in [floor, ceiling] {
            assert!(
                !is_plausible_user_ptr(bound as *const core::ffi::c_void),
                "bound {bound:#x} is a plausible user pointer"
            );
        }

        // The bounds are not blocks: free / free_sized / realloc reject them
        // with EINVAL, and no free is counted.
        let bounds = [floor, ceiling];
        let mut resized = [core::ptr::null_mut(); 2];
        let before = fastalloc::fast_alloc_stats();
        for (i, &bound) in bounds.iter().enumerate() {
            let bound = bound as *mut core::ffi::c_void;
            fast_free(bound);
            fast_free_sized(bound, 48);
            resized[i] = fast_realloc(bound, 128);
            assert!(resized[i].is_null(), "realloc accepted the bound");
            #[cfg(unix)]
            {
                *libc::__errno_location() = 0;
                assert!(
                    fast_realloc(bound, 128).is_null(),
                    "second realloc accepted the bound"
                );
                assert_eq!(*libc::__errno_location(), libc::EINVAL, "bound {bound:p}");
            }
        }
        let after = fastalloc::fast_alloc_stats();
        assert_eq!(after.small_frees, before.small_frees);
        assert_eq!(after.large_frees, before.large_frees);

        fast_free(small);
        fast_free(big);
        fast_free(over_aligned);
    }
}
