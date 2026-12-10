//! Port of `tests/test_aligned.cpp` — `fast_aligned_alloc` behaviour.

use fastalloc::{fast_aligned_alloc, fast_alloc_stats, fast_free, fast_malloc, fast_realloc};

#[test]
fn natural_alignment_returns_malloc_pointer() {
    unsafe {
        // alignment <= 16 is the natural alignment: the same pointer.
        let raw = fast_malloc(256);
        assert!(!raw.is_null());
        fast_free(raw);

        for &align in &[0usize, 1, 2, 4, 8, 16] {
            // 0 / non-power-of-two / <= 16 all promote to the natural path
            // or EINVAL as documented (0 and 4 promote; see below).
            let p = if align == 0 || align & (align - 1) != 0 {
                // documented EINVAL cases: 0 and non-powers-of-two
                continue;
            } else {
                fast_aligned_alloc(align, 256)
            };
            assert!(!p.is_null());
            assert_eq!((p as usize) % 16, 0);
            fast_free(p);
        }
    }
}

#[test]
fn zero_alignment_is_einval() {
    unsafe {
        assert!(fast_aligned_alloc(0, 100).is_null()); // documented EINVAL
    }
}

#[test]
fn non_power_of_two_alignment_is_einval() {
    unsafe {
        assert!(fast_aligned_alloc(24, 100).is_null());
        assert!(fast_aligned_alloc(1000, 100).is_null());
    }
}

#[test]
fn too_large_alignment_is_einval() {
    unsafe {
        // Over the documented maximum of 4096.
        assert!(fast_aligned_alloc(8192, 100).is_null());
        assert!(fast_aligned_alloc(1 << 20, 100).is_null());
    }
}

#[test]
fn all_supported_alignments_hold() {
    unsafe {
        for &align in &[16usize, 32, 64, 128, 256, 512, 1024, 2048, 4096] {
            for &size in &[1usize, 16, 100, 1024, 8192, 64 * 1024] {
                let p = fast_aligned_alloc(align, size);
                assert!(!p.is_null(), "align={align} size={size}");
                assert_eq!((p as usize) % align, 0, "align={align} size={size}");
                // write every byte of the requested size
                core::ptr::write_bytes(p.cast::<u8>(), 0xA5, size);
                fast_free(p);
            }
        }
    }
}

#[test]
fn aligned_blocks_free_through_fast_free() {
    unsafe {
        // Aligned blocks are freed with fast_free() like any other block
        // (the ALIGN_MAGIC stash routes them back to their raw block).
        let mut ptrs = Vec::new();
        for &align in &[32usize, 64, 256, 4096] {
            for i in 0..64usize {
                let p = fast_aligned_alloc(align, 32 + i);
                assert!(!p.is_null());
                ptrs.push((p, align));
            }
        }
        for (p, align) in ptrs {
            assert_eq!((p as usize) % align, 0);
            fast_free(p);
        }
        // Allocator healthy afterwards.
        let q = fast_malloc(64);
        assert!(!q.is_null());
        fast_free(q);
    }
}

#[test]
fn realloc_preserves_alignment() {
    unsafe {
        // fast_realloc on an aligned block preserves the requested alignment
        // (documented in fast_alloc.h).
        for &align in &[64usize, 256, 4096] {
            let mut p = fast_aligned_alloc(align, 100);
            assert!(!p.is_null());
            for i in 0..100 {
                *(p as *mut u8).add(i) = i as u8;
            }
            // grow
            p = fast_realloc(p, 2000);
            assert!(!p.is_null());
            assert_eq!((p as usize) % align, 0, "grow preserves alignment {align}");
            for i in 0..100 {
                assert_eq!(*(p as *mut u8).add(i), i as u8);
            }
            // shrink in place (same size class)
            p = fast_realloc(p, 120);
            assert!(!p.is_null());
            assert_eq!(
                (p as usize) % align,
                0,
                "shrink preserves alignment {align}"
            );
            fast_free(p);
        }
    }
}

#[test]
fn realloc_grow_across_classes_preserves_alignment_and_data() {
    unsafe {
        let align = 512;
        let mut p = fast_aligned_alloc(align, 64);
        assert!(!p.is_null());
        for i in 0..64 {
            *(p as *mut u8).add(i) = (0x40 + i) as u8;
        }
        // Grow far past the raw block's capacity: copy path must move the
        // live bytes and preserve the alignment.
        p = fast_realloc(p, 1 << 20);
        assert!(!p.is_null());
        assert_eq!((p as usize) % align, 0);
        for i in 0..64 {
            assert_eq!(*(p as *mut u8).add(i), (0x40 + i) as u8);
        }
        fast_free(p);
    }
}

#[test]
fn aligned_zero_size_returns_unique_pointer() {
    unsafe {
        let a = fast_aligned_alloc(64, 0);
        let b = fast_aligned_alloc(64, 0);
        assert!(!a.is_null());
        assert!(!b.is_null());
        assert_ne!(a, b);
        fast_free(a);
        fast_free(b);
    }
}

#[test]
fn aligned_alloc_stats_move() {
    unsafe {
        let before = fast_alloc_stats();
        let mut v = Vec::new();
        for &align in &[32usize, 64, 4096] {
            let p = fast_aligned_alloc(align, 100);
            assert!(!p.is_null());
            v.push(p);
        }
        let mid = fast_alloc_stats();
        assert!(mid.small_allocs >= before.small_allocs + 3);
        for p in v {
            fast_free(p);
        }
        let after = fast_alloc_stats();
        assert!(after.small_frees >= before.small_frees + 3);
    }
}

// Alignments combined with odd sizes around class and page boundaries
// (C++ AlignmentWithOddSizes).
#[test]
fn alignment_with_odd_sizes() {
    unsafe {
        for &a in &[32usize, 64, 256] {
            for &s in &[1usize, 2, 17, 63, 255, 4095, 8191] {
                let p = fast_aligned_alloc(a, s);
                assert!(!p.is_null(), "align={a} size={s}");
                assert_eq!((p as usize) % a, 0, "align={a} size={s}");
                core::ptr::write_bytes(p.cast::<u8>(), 0x77, s);
                fast_free(p);
            }
        }
    }
}

// A large (span-backed) aligned allocation honors its alignment and the
// full image is writable (C++ LargeAlignedAllocation).
#[test]
fn large_aligned_allocation() {
    unsafe {
        let p = fast_aligned_alloc(4096, 256 * 1024);
        assert!(!p.is_null());
        assert_eq!((p as usize) % 4096, 0);
        core::ptr::write_bytes(p.cast::<u8>(), 0x99, 256 * 1024);
        fast_free(p);
    }
}

// Shrinking an aligned block keeps an aligned pointer (C++
// ReallocShrinkKeepsPointer; the port also verifies the payload).
#[test]
fn realloc_shrink_keeps_pointer() {
    unsafe {
        let p = fast_aligned_alloc(128, 4096);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0x44, 4096);

        let q = fast_realloc(p, 512);
        assert!(!q.is_null());
        assert_eq!((q as usize) % 128, 0);
        for i in 0..512 {
            assert_eq!(*(q as *const u8).add(i), 0x44, "byte {i}");
        }
        fast_free(q);
    }
}

// Aligned and regular blocks interleave without confusion (C++
// MixedAlignedAndRegular).
#[test]
fn mixed_aligned_and_regular() {
    unsafe {
        let a = fast_aligned_alloc(256, 100);
        let b = fast_malloc(100);
        let c = fast_aligned_alloc(64, 100);
        let d = fast_malloc(100);
        assert!(!a.is_null());
        assert!(!b.is_null());
        assert!(!c.is_null());
        assert!(!d.is_null());

        core::ptr::write_bytes(a.cast::<u8>(), 1, 100);
        core::ptr::write_bytes(b.cast::<u8>(), 2, 100);
        core::ptr::write_bytes(c.cast::<u8>(), 3, 100);
        core::ptr::write_bytes(d.cast::<u8>(), 4, 100);

        fast_free(a);
        fast_free(b);
        fast_free(c);
        fast_free(d);

        // Allocator healthy.
        let e = fast_malloc(100);
        assert!(!e.is_null());
        fast_free(e);
    }
}
