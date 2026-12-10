//! The Rust `GlobalAlloc` implementation — the FastAlloc-rs equivalent of
//! the C++ global `new`/`delete` override (`FAST_ALLOC_OVERRIDE_NEW`).
//!
//! Install it to route every standard Rust allocation (`Box`, `Vec`,
//! `String`, ...) through FastAlloc:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: fastalloc::FastAlloc = fastalloc::FastAlloc;
//! ```
//!
//! Mapping to the C++ API:
//! - `alloc` -> `fast_malloc` (alignments above 16 bytes: `fast_aligned_alloc`,
//!   the same maximum of 4096)
//! - `alloc_zeroed` -> `fast_calloc` (aligned path: alloc + zero fill)
//! - `dealloc` -> `fast_free` (discriminates aligned blocks via the
//!   ALIGN_MAGIC stash, exactly like the C++)
//! - `realloc` -> `fast_realloc` (preserves over-alignment, as documented in
//!   fast_alloc.h)
//!
//! An alignment the allocator does not support (> 4096, never produced by
//! `Layout` in practice) makes `alloc` return null, which the Rust runtime
//! reports as an allocation failure — the same contract as the C++
//! `NewRetryAlignedMalloc` refusal.

// The doc example is an installation snippet, not an executable doctest.
#![allow(clippy::doc_lazy_continuation, clippy::missing_safety_doc)]

use core::alloc::{GlobalAlloc, Layout};
use core::ffi::c_void;

use crate::fast_alloc;

pub struct FastAlloc;

unsafe impl GlobalAlloc for FastAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > 16 {
            fast_alloc::fast_aligned_alloc(layout.align(), layout.size()) as *mut u8
        } else {
            fast_alloc::fast_malloc(layout.size()) as *mut u8
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.align() > 16 {
            let p = self.alloc(layout);
            if !p.is_null() {
                core::ptr::write_bytes(p, 0, layout.size());
            }
            p
        } else {
            fast_alloc::fast_calloc(layout.size(), 1) as *mut u8
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        fast_alloc::fast_free(ptr as *mut c_void);
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, _layout: Layout, new_size: usize) -> *mut u8 {
        // fast_realloc preserves the requested alignment of an over-aligned
        // block (documented C++ behaviour), so the layout parameter is not
        // needed here.
        fast_alloc::fast_realloc(ptr as *mut c_void, new_size) as *mut u8
    }
}
