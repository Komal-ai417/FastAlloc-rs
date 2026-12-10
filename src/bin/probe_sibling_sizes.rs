//! Port of `scripts/probe_sibling_sizes.cpp` — growth to an impossible
//! size is refused whichever path the block takes, and the block survives.
//!
//! A small block grown beyond the slab range and a large block grown at all
//! end in the same request for a new span. Sizes near SIZE_MAX and just
//! below the wrap points of the header and page-rounding sums have to yield
//! nullptr, on realloc and on every other entry point, with the block
//! passed to realloc still valid.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{fast_calloc, fast_free, fast_malloc, fast_realloc};

// The C library's errno location: these probes assert ENOMEM/EINVAL through
// it, and the library sets it through the same location on every platform
// (see set_errno in fast_alloc.rs).
#[cfg(unix)]
fn c_errno() -> *mut core::ffi::c_int {
    unsafe { libc::__errno_location() }
}

#[cfg(windows)]
fn c_errno() -> *mut core::ffi::c_int {
    extern "system" {
        fn _errno() -> *mut core::ffi::c_int;
    }
    unsafe { _errno() }
}

unsafe fn refused(p: *mut c_void, err: i32) -> bool {
    p.is_null() && err == libc::ENOMEM
}

fn main() {
    let max = usize::MAX;
    let mut failures = 0u32;
    unsafe {
        // A small block grown to impossible sizes: the generic path asks
        // for a new block of that size.
        let p = fast_malloc(100);
        if p.is_null() {
            println!("SETUP-FAIL: cannot allocate 100 bytes");
            std::process::exit(1);
        }
        for n in [max, max - 1, max - 4096, max - 8176, max - 8177] {
            *c_errno() = 0;
            let r = fast_realloc(p, n);
            if !refused(r, *c_errno()) {
                println!(
                    "FAIL: realloc(small, SIZE_MAX-{}) returned {r:p} with errno {}",
                    max - n,
                    *c_errno()
                );
                failures += 1;
                if !r.is_null() && r != p {
                    fast_free(r);
                }
                break;
            }
        }
        fast_free(p);

        // A large block grown to impossible sizes: the growth path and,
        // when that fails, the copy path.
        for n in [
            max,
            max - 4095,
            max - 4096,
            max - 4110,
            max - 4111,
            max - 5000,
            max - (1 << 30),
        ] {
            let big = fast_malloc(1 << 20);
            if big.is_null() {
                println!("SETUP-FAIL: cannot allocate 1MiB");
                std::process::exit(1);
            }
            *c_errno() = 0;
            let r = fast_realloc(big, n);
            if !refused(r, *c_errno()) {
                println!(
                    "FAIL: realloc(large, SIZE_MAX-{}) returned {r:p} with errno {}",
                    max - n,
                    *c_errno()
                );
                failures += 1;
                if !r.is_null() && r != big {
                    fast_free(r);
                }
                if r.is_null() {
                    fast_free(big);
                }
                continue;
            }
            fast_free(big);
        }

        // The other entry points.
        for n in [max, max - 1, max - 4111] {
            *c_errno() = 0;
            let m = fast_malloc(n);
            if !refused(m, *c_errno()) {
                println!(
                    "FAIL: fast_malloc(SIZE_MAX-{}) returned {m:p} with errno {}",
                    max - n,
                    *c_errno()
                );
                failures += 1;
            }
            *c_errno() = 0;
            let c = fast_calloc(max, max);
            if !refused(c, *c_errno()) {
                println!(
                    "FAIL: fast_calloc(SIZE_MAX, SIZE_MAX) returned {c:p} with errno {}",
                    *c_errno()
                );
                failures += 1;
            }
            *c_errno() = 0;
            let z = fast_realloc(core::ptr::null_mut(), n);
            if !refused(z, *c_errno()) {
                println!(
                    "FAIL: realloc(nullptr, SIZE_MAX-{}) returned {z:p} with errno {}",
                    max - n,
                    *c_errno()
                );
                failures += 1;
            }
        }
    }

    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILED failures={failures}");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
