//! Port of `scripts/probe_boundary.cpp` — a realloc to a size near SIZE_MAX
//! is refused on both sides of the two wrap points of the growth path.
//!
//! The growth path of a large block adds the header to the requested size
//! (wrap point one) and rounds the sum up to a page (wrap point two). A
//! wrapped value could be mistaken for a span the block already covers, so
//! that the old pointer is handed back as a success for an impossible
//! size. Every size in [SIZE_MAX - 4110, SIZE_MAX] and the first sizes
//! below that range must yield nullptr and ENOMEM, leave the block valid
//! with its contents intact, and leave the allocator usable; fast_malloc
//! must refuse the same sizes.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED.

use core::ffi::c_void;
use fastalloc::{fast_free, fast_malloc, fast_realloc};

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

const K_OLD_SIZE: usize = 1 << 20;

fn pattern_at(i: usize) -> u8 {
    (i.wrapping_mul(31)) as u8
}

unsafe fn contents_intact(p: *const c_void) -> bool {
    let c = p as *const u8;
    for i in 0..K_OLD_SIZE {
        if *c.add(i) != pattern_at(i) {
            return false;
        }
    }
    true
}

fn main() {
    let max = usize::MAX;
    let mut failures = 0u32;
    unsafe {
        let mut old_live = true;

        let p = fast_malloc(K_OLD_SIZE) as *mut u8;
        if p.is_null() {
            println!("SETUP-FAIL: cannot allocate 1MiB");
            std::process::exit(1);
        }
        for i in 0..K_OLD_SIZE {
            *p.add(i) = pattern_at(i);
        }

        let sizes = [
            max,
            max - 1,
            max - 15,
            max - 16,
            max - 17,
            max - 100,
            max - 4095,
            max - 4096,
            max - 4109,
            max - 4110, // wrap point two
            max - 4111,
            max - 4112,
            max - 5000,
            max - (1 << 20), // below it
        ];
        for n in sizes {
            *c_errno() = 0;
            let r = fast_realloc(p as *mut c_void, n);
            if !r.is_null() {
                println!("FAIL: realloc(1MiB, SIZE_MAX-{}) returned {r:p}", max - n);
                failures += 1;
                if r != p as *mut c_void {
                    fast_free(r);
                }
                old_live = false;
                break;
            }
            if *c_errno() != libc::ENOMEM {
                println!(
                    "FAIL: realloc(1MiB, SIZE_MAX-{}) failed with errno {}, not ENOMEM",
                    max - n,
                    *c_errno()
                );
                failures += 1;
            }
            if !contents_intact(p as *const c_void) {
                println!(
                    "FAIL: realloc(1MiB, SIZE_MAX-{}) altered the block",
                    max - n
                );
                failures += 1;
                break;
            }
        }

        if old_live {
            fast_free(p as *mut c_void);
        } else {
            failures += 1; // the block's fate is unknown: never a clean result
        }

        for n in sizes {
            *c_errno() = 0;
            let m = fast_malloc(n);
            if !m.is_null() {
                println!("FAIL: fast_malloc(SIZE_MAX-{}) returned {m:p}", max - n);
                failures += 1;
                fast_free(m);
            }
        }

        // The allocator still serves an ordinary request.
        let after = fast_malloc(1000);
        if after.is_null() {
            println!("FAIL: fast_malloc(1000) failed afterwards");
            failures += 1;
        }
        fast_free(after);
    }

    if failures == 0 {
        println!("PROBE-DONE");
    } else {
        println!("PROBE-FAILED failures={failures}");
    }
    std::process::exit(if failures > 0 { 2 } else { 0 });
}
