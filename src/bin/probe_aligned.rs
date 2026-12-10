//! Port of `scripts/probe_aligned.cpp` — an over-aligned allocation cannot
//! be made for a size near SIZE_MAX.
//!
//! fast_aligned_alloc(alignment, size) asks the allocator for
//! size + alignment + a 32-byte stash; near SIZE_MAX that sum can wrap to
//! a small value. Such a request has to be refused with nullptr and ENOMEM
//! instead of returning a block whose stash lies outside it. A realloc of
//! an aligned block to such a size has to fail the same way and leave the
//! block untouched. Alignments the allocator does not support are refused
//! with EINVAL before any memory is requested.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{fast_aligned_alloc, fast_free, fast_realloc};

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

fn main() {
    let max = usize::MAX;
    let mut failures = 0u32;
    unsafe {
        // Sizes around the wrap of size + alignment + 32 (alignment = 4096).
        for sz in [
            max,
            max - 1,
            max - 32,
            max - 33,
            max - 4096,
            max - 4127,
            max - 4128,
            max - 4129,
        ] {
            *c_errno() = 0;
            let p = fast_aligned_alloc(4096, sz);
            if !p.is_null() {
                println!(
                    "FAIL: aligned_alloc(4096, SIZE_MAX-{}) returned {p:p}",
                    max - sz
                );
                failures += 1;
                fast_free(p);
            } else if *c_errno() != libc::ENOMEM {
                println!(
                    "FAIL: aligned_alloc(4096, SIZE_MAX-{}) failed with errno {}, not ENOMEM",
                    max - sz,
                    *c_errno()
                );
                failures += 1;
            }
        }

        // Control: an ordinary over-aligned allocation is aligned and
        // writable.
        let ok = fast_aligned_alloc(4096, 1000) as *mut u8;
        if ok.is_null() {
            println!("FAIL: control aligned_alloc(4096, 1000) returned nullptr");
            failures += 1;
        } else {
            if ok as usize % 4096 != 0 {
                println!(
                    "FAIL: control aligned_alloc(4096, 1000) returned {ok:p}, not 4096-aligned"
                );
                failures += 1;
            }
            for i in 0..1000usize {
                *ok.add(i) = i as u8;
            }
            fast_free(ok as *mut c_void);
        }

        // Growing an aligned block to a size near SIZE_MAX fails and keeps
        // it.
        let a = fast_aligned_alloc(128, 4096) as *mut u8;
        if a.is_null() {
            println!("SETUP-FAIL: cannot allocate an aligned 4096-byte block");
            std::process::exit(1);
        }
        for i in 0..4096usize {
            *a.add(i) = (i * 7) as u8;
        }
        *c_errno() = 0;
        let r = fast_realloc(a as *mut c_void, max - 100);
        if !r.is_null() {
            println!("FAIL: realloc(aligned 4096, SIZE_MAX-100) returned {r:p}");
            failures += 1;
            if r != a as *mut c_void {
                fast_free(r);
            }
        } else {
            if *c_errno() != libc::ENOMEM {
                println!(
                    "FAIL: realloc(aligned 4096, SIZE_MAX-100) failed with errno {}, not ENOMEM",
                    *c_errno()
                );
                failures += 1;
            }
            let mut altered = false;
            for i in 0..4096usize {
                if *a.add(i) != (i * 7) as u8 {
                    println!("FAIL: realloc(aligned 4096, SIZE_MAX-100) altered the block");
                    failures += 1;
                    altered = true;
                    break;
                }
            }
            let _ = altered;
            fast_free(a as *mut c_void);
        }

        // Alignments outside the supported range are refused with EINVAL.
        for alignment in [0usize, 3, 48, 8192] {
            *c_errno() = 0;
            let p = fast_aligned_alloc(alignment, 64);
            if !p.is_null() {
                println!("FAIL: aligned_alloc({alignment}, 64) returned {p:p}");
                failures += 1;
                fast_free(p);
            } else if *c_errno() != libc::EINVAL {
                println!(
                    "FAIL: aligned_alloc({alignment}, 64) failed with errno {}, not EINVAL",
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
