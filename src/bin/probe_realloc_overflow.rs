//! Port of `scripts/probe_realloc_overflow.cpp` — a large block cannot be
//! grown to a size near SIZE_MAX.
//!
//! The growth path adds the block header to the requested size; for a
//! request in [SIZE_MAX - 15, SIZE_MAX] that sum wraps. A wrapped value
//! must never pass for a span the block already covers: the call has to
//! fail with nullptr and ENOMEM, the block has to stay valid with its
//! contents intact, and an ordinary growth afterwards has to succeed and
//! keep the contents.
//!
//! Exits 0 with PROBE-DONE, or 2 with PROBE-FAILED (the C++ ctest
//! contract).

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

unsafe fn contents_intact(p: *const c_void, n: usize) -> bool {
    let c = p as *const u8;
    for i in 0..n {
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

        for over in [
            max,
            max - 1,
            max - 8,
            max - 15,
            max - 16,
            max - 17,
            max - 4096,
        ] {
            *c_errno() = 0;
            let r = fast_realloc(p as *mut c_void, over);
            if !r.is_null() {
                println!(
                    "FAIL: realloc(1MiB, SIZE_MAX-{}) returned {r:p} ({} the old pointer)",
                    max - over,
                    if r == p as *mut c_void { "==" } else { "!=" }
                );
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
                    max - over,
                    *c_errno()
                );
                failures += 1;
            }
            if !contents_intact(p as *const c_void, K_OLD_SIZE) {
                println!(
                    "FAIL: realloc(1MiB, SIZE_MAX-{}) altered the block",
                    max - over
                );
                failures += 1;
                break;
            }
        }

        if old_live {
            // Control: an ordinary growth succeeds and keeps the contents.
            *c_errno() = 0;
            let grown = fast_realloc(p as *mut c_void, K_OLD_SIZE * 2);
            if grown.is_null() {
                println!(
                    "FAIL: control growth to 2MiB returned nullptr (errno {})",
                    *c_errno()
                );
                failures += 1;
            } else {
                if !contents_intact(grown as *const c_void, K_OLD_SIZE) {
                    println!("FAIL: control growth to 2MiB altered the contents");
                    failures += 1;
                }
                fast_free(grown);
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
