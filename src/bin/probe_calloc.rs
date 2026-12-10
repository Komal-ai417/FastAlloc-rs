//! Port of `scripts/probe_calloc.cpp` — requests near SIZE_MAX are refused
//! by every allocation entry point.
//!
//! The large path of fast_malloc adds the header to the request and rounds
//! the sum up to a page; near SIZE_MAX either sum can wrap. The guard
//! refuses a request whose rounded size cannot be represented; the
//! remaining sizes reach the operating system with an impossible size and
//! fail there. Every size around the guard boundary has to yield nullptr
//! and ENOMEM, a fast_calloc whose product overflows has to be refused the
//! same way, and the zero-operand forms still have to return two distinct
//! usable pointers.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{fast_calloc, fast_free, fast_malloc};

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
        // Sizes around the guard boundary: the last one that passes the
        // guard (SIZE_MAX - 4111) and its neighbours on both sides.
        for d in [
            0usize, 1, 15, 16, 17, 4094, 4095, 4096, 4110, 4111, 4112, 4127, 5000,
        ] {
            *c_errno() = 0;
            let p = fast_malloc(max - d);
            if !refused(p, *c_errno()) {
                println!(
                    "FAIL: fast_malloc(SIZE_MAX-{d}) returned {p:p} with errno {}",
                    *c_errno()
                );
                failures += 1;
                if !p.is_null() {
                    fast_free(p);
                }
            }
        }

        // Products that overflow or cannot be represented.
        let products: [(usize, usize); 4] =
            [(3, (max / 3) + 1), (1, max), (max, max), (2, (max / 2) + 1)];
        for (a, b) in products {
            *c_errno() = 0;
            let p = fast_calloc(a, b);
            if !refused(p, *c_errno()) {
                println!(
                    "FAIL: fast_calloc({a}, {b}) returned {p:p} with errno {}",
                    *c_errno()
                );
                failures += 1;
                if !p.is_null() {
                    fast_free(p);
                }
            }
        }

        // Zero-operand forms: two distinct pointers that can be freed.
        *c_errno() = 0;
        let z1 = fast_calloc(0, 512) as *mut u8;
        let z2 = fast_calloc(512, 0) as *mut u8;
        if z1.is_null() || z2.is_null() || z1 == z2 {
            println!(
                "FAIL: calloc(0,512)={} calloc(512,0)={} (two distinct pointers expected)",
                z1 as *const c_void as usize, z2 as *const c_void as usize
            );
            failures += 1;
        }
        if !z1.is_null() {
            fast_free(z1 as *mut c_void);
        }
        if !z2.is_null() {
            fast_free(z2 as *mut c_void);
        }
    }

    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILED failures={failures}");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
