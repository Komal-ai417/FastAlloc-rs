//! Port of `tests/test_size_classes.cpp` — the size-class math and its
//! interaction with the allocator's block recycling.

use fastalloc::classes::{
    class_index_to_size, large_size_to_class, max_small_request, request_to_class,
    size_to_class_index, usable_size, CACHE_LIMITS, LARGE_CLASS_BASE, MAX_ALIGNMENT, MAX_SLAB_SIZE,
    NUM_LARGE_CLASSES, NUM_SIZE_CLASSES,
};
use fastalloc::{fast_free, fast_free_sized, fast_malloc};

#[test]
fn class_count_and_sizes() {
    // 16, 32, ..., 8192 = 512 classes.
    assert_eq!(NUM_SIZE_CLASSES, 512);
    assert_eq!(MAX_SLAB_SIZE, 8192);
    assert_eq!(class_index_to_size(0), 16);
    assert_eq!(class_index_to_size(1), 32);
    assert_eq!(class_index_to_size(511), 8192);
    for i in 0..NUM_SIZE_CLASSES {
        assert_eq!(class_index_to_size(i), (i + 1) * 16);
    }
}

#[test]
fn size_to_class_boundaries() {
    // Every size maps to the class whose block covers request + header.
    assert_eq!(size_to_class_index(0), 0);
    assert_eq!(size_to_class_index(1), 0);
    assert_eq!(size_to_class_index(16), 0);
    assert_eq!(size_to_class_index(17), 1);
    assert_eq!(size_to_class_index(32), 1);
    assert_eq!(size_to_class_index(33), 2);

    // request_to_class(size) = size_to_class_index(size + 16 [+ 8 red-zone
    // reserve under debug-mode]): the class whose block covers request +
    // header.
    #[cfg(not(feature = "debug-mode"))]
    {
        assert_eq!(request_to_class(0), (16 - 1) >> 4); // 0 + 16 -> 16-byte block
        assert_eq!(request_to_class(1), (17 - 1) >> 4); // -> 32-byte block
        assert_eq!(request_to_class(16), (32 - 1) >> 4);
        assert_eq!(request_to_class(15), (31 - 1) >> 4);
    }
    #[cfg(feature = "debug-mode")]
    {
        const RZR: usize = 8; // RED_ZONE_RESERVE
        assert_eq!(request_to_class(0), (16 + RZR - 1) >> 4);
        assert_eq!(request_to_class(1), (17 + RZR - 1) >> 4);
        assert_eq!(request_to_class(16), (32 + RZR - 1) >> 4);
        assert_eq!(request_to_class(15), (31 + RZR - 1) >> 4);
    }

    // The maximum small request maps to the last class.
    assert_eq!(request_to_class(max_small_request()), NUM_SIZE_CLASSES - 1);
}

#[test]
fn usable_size_never_below_request() {
    // For every representable request, the class's usable size covers it.
    for size in 0..=max_small_request() {
        let cls = request_to_class(size);
        assert!(cls < NUM_SIZE_CLASSES);
        assert!(
            usable_size(cls) >= size,
            "size={size} usable={}",
            usable_size(cls)
        );
    }
}

#[test]
fn max_small_request_boundary() {
    // Requests above the maximum small request go to the large path (the
    // debug build reserves RED_ZONE_RESERVE extra tail bytes).
    if cfg!(feature = "debug-mode") {
        assert_eq!(max_small_request(), MAX_SLAB_SIZE - 16 - 8);
    } else {
        assert_eq!(max_small_request(), MAX_SLAB_SIZE - 16);
    }
}

#[test]
fn cache_limits_are_descending_by_size() {
    // Small classes cache more blocks; large classes fewer.
    assert_eq!(CACHE_LIMITS[0], 16384);
    let c32 = size_to_class_index(32);
    let c256 = size_to_class_index(256);
    let c1024 = size_to_class_index(1024);
    let c4096 = size_to_class_index(4096);
    let c8192 = size_to_class_index(8192);
    assert_eq!(CACHE_LIMITS[c32], 16384);
    assert_eq!(CACHE_LIMITS[c256], 8192);
    assert_eq!(CACHE_LIMITS[c1024], 4096);
    assert_eq!(CACHE_LIMITS[c4096], 1024);
    assert_eq!(CACHE_LIMITS[c8192], 512);
    for i in 1..NUM_SIZE_CLASSES {
        assert!(
            CACHE_LIMITS[i] <= CACHE_LIMITS[i - 1],
            "limit rose at class {i}"
        );
    }
}

#[test]
fn large_classes_are_log2_spans() {
    // Classes 0..=63; sizes <= 4096 in class 0, then log2 growth.
    assert_eq!(NUM_LARGE_CLASSES, 64);
    assert_eq!(LARGE_CLASS_BASE, 12);
    assert_eq!(large_size_to_class(4096), 0);
    assert_eq!(large_size_to_class(4097), 1);
    assert_eq!(large_size_to_class(8192), 1);
    assert_eq!(large_size_to_class(8193), 2);
    assert_eq!(large_size_to_class(1 << 20), 8); // 1MB: log2(1MB/4KB) = 8
                                                 // Log growth continues to the representable maximum: 2^45 -> MSB 44
                                                 // -> 44 - 12 + 1 = 33 (the C++ has the same arithmetic; the clamp is
                                                 // defensive only).
    assert_eq!(large_size_to_class(1 << 45), 33);
    assert_eq!(large_size_to_class(1 << 63), 51);
}

#[test]
fn same_size_returns_through_the_same_class() {
    unsafe {
        // Two blocks of the same size handed back to back recycle through
        // the same bin: after freeing, the next same-size request gets the
        // same block back (LIFO bins).
        let p = fast_malloc(100);
        assert!(!p.is_null());
        fast_free(p);
        let q = fast_malloc(100);
        assert!(!q.is_null());
        assert_eq!(
            p,
            q,
            "a freed block of class {} did not recycle",
            request_to_class(100)
        );
        fast_free(q);
    }
}

#[test]
fn boundary_sizes_all_work() {
    unsafe {
        // Sizes around every class boundary allocate, hold data, and free.
        for &base in &[15usize, 16, 17, 31, 32, 33, 8175, 8176, 8177] {
            let p = fast_malloc(base);
            assert!(!p.is_null());
            core::ptr::write_bytes(p.cast::<u8>(), 0x7E, base);
            assert_eq!(*(p as *mut u8).add(base - 1), 0x7E);
            fast_free_sized(p, base); // matching hint: fast path
        }
    }
}

#[test]
fn max_alignment_constant() {
    assert_eq!(MAX_ALIGNMENT, 4096);
}
