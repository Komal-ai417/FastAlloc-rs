//! Quick smoke test for the ported allocator (development aid; mirrors the
//! README usage example).

use fastalloc::{
    fast_aligned_alloc, fast_alloc_stats, fast_calloc, fast_free, fast_malloc, fast_realloc,
};

fn main() {
    unsafe {
        // Basic
        let p = fast_malloc(128);
        assert!(!p.is_null());
        core::ptr::write_bytes(p.cast::<u8>(), 0xAB, 128);
        fast_free(p);

        // Zero size
        let z = fast_malloc(0);
        assert!(!z.is_null());
        *(z as *mut u8) = 7;
        assert_eq!(*(z as *mut u8), 7);
        fast_free(z);

        // Calloc zeroed
        let c = fast_calloc(1024, 1) as *mut u8;
        assert!(!c.is_null());
        for i in 0..1024 {
            assert_eq!(*c.add(i), 0);
        }
        fast_free(c.cast());

        // Realloc grow + shrink with data preservation
        let mut p = fast_malloc(64) as *mut u8;
        for i in 0..64 {
            *p.add(i) = i as u8;
        }
        p = fast_realloc(p.cast(), 256) as *mut u8;
        assert!(!p.is_null());
        for i in 0..64 {
            assert_eq!(*p.add(i), i as u8);
        }
        p = fast_realloc(p.cast(), 32) as *mut u8;
        assert!(!p.is_null());
        for i in 0..32 {
            assert_eq!(*p.add(i), i as u8);
        }
        fast_free(p.cast());

        // Large (> 8KB)
        let big = fast_malloc(4 * 1024 * 1024) as *mut u8;
        assert!(!big.is_null());
        *big = b'X';
        *big.add(4 * 1024 * 1024 - 1) = b'Y';
        assert_eq!(*big, b'X');
        assert_eq!(*big.add(4 * 1024 * 1024 - 1), b'Y');
        fast_free(big.cast());

        // Aligned
        for &align in &[16usize, 32, 64, 256, 4096] {
            let a = fast_aligned_alloc(align, 1000);
            assert!(!a.is_null());
            assert_eq!((a as usize) % align, 0);
            fast_free(a);
        }

        // Foreign / invalid pointers are dropped safely
        fast_free(core::ptr::null_mut());
        fast_free(0x10 as *mut core::ffi::c_void);
        fast_free(0xd90b6085fe368400usize as *mut core::ffi::c_void);

        // Stats move
        let s = fast_alloc_stats();
        println!(
            "smoke ok: small_allocs={}, large_allocs={}",
            s.small_allocs, s.large_allocs
        );
    }

    // Threads: each thread allocates and frees
    let mut handles = Vec::new();
    for t in 0..8 {
        handles.push(std::thread::spawn(move || {
            unsafe {
                let mut v = Vec::new();
                for i in 0..10_000usize {
                    let p = fast_malloc(32 + (i % 512));
                    assert!(!p.is_null());
                    v.push(p);
                }
                for p in v {
                    fast_free(p);
                }
            }
            t
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    println!("threads ok");
}
