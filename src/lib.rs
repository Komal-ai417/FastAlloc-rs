//! # FastAlloc-rs
//!
//! A high-performance, thread-safe memory allocator — a faithful Rust port
//! of the C++ [FastAlloc](https://github.com/Komal-ai417/FastAlloc) project.
//!
//! FastAlloc is an ultra-low-latency allocator designed as a drop-in
//! replacement for standard `malloc` and `free`. It combines native
//! thread-local caching with targeted lock-free structures and bounded
//! OS-memory caching:
//!
//! - **Wait-free fast path**: thread-local per-size-class caches let the
//!   vast majority of allocations bypass locks completely.
//! - **Adaptive slab sizing**: slabs scale from 64 KB to 2 MB by class.
//! - **Lock-free memory handoff**: cross-thread frees go through isolated
//!   MPSC pending queues (`compare_exchange_weak`), eliminating lock
//!   contention when threads deallocate cross-thread.
//! - **Aggressive memory unmapping**: empty slabs return to the OS via a
//!   capped page-span cache (2 MB per bin / 64 MB global,
//!   `FASTALLOC_PAGE_CACHE_MB`).
//! - **Exponential spinlock backoff** with hardware pause hints.
//! - **Memory-safety instrumentation** behind the `debug-mode` cargo
//!   feature: front canaries, rear red zones, freed-block poisoning
//!   (use-after-free detection), slab/large-header magic validation, an
//!   exact allocation registry with double-free/invalid-free detection,
//!   leak reporting, a full statistics API and level-gated logging — all
//!   compiled out of release builds.
//! - **Deterministic OOM behaviour**: allocation failure returns null
//!   cleanly; the allocator stays usable.
//!
//! ## The two APIs
//!
//! **C-style functions** (mirror of the C++ `FastAlloc::` namespace):
//!
//! ```ignore
//! use fastalloc::{fast_malloc, fast_free};
//!
//! unsafe {
//!     let my_data = fast_malloc(128);
//!     // ... use the memory ...
//!     fast_free(my_data);
//! }
//! ```
//!
//! **Rust `GlobalAlloc`** (equivalent of the C++ `new`/`delete` override):
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: fastalloc::FastAlloc = fastalloc::FastAlloc;
//! // every Box/Vec/String now allocates through FastAlloc
//! ```
//!
//! ## Semantics (identical to the C++ original)
//!
//! - `fast_malloc(0)` returns a unique non-null pointer (1 byte usable).
//! - `fast_calloc` zero-initializes; overflow of `num * size` returns null.
//! - `fast_realloc(p, 0)` frees `p` and returns null (C11 semantics);
//!   `fast_realloc(null, n)` acts as `fast_malloc(n)`.
//! - Every pointer is aligned to at least 16 bytes;
//!   `fast_aligned_alloc` provides alignments up to 4096 (power of two).
//! - Allocation failure returns null and sets `errno` to `ENOMEM` (POSIX);
//!   `fast_realloc`/`fast_aligned_alloc` set `EINVAL` for invalid inputs,
//!   leaving the block untouched. Previously allocated memory stays valid.
//! - Freeing a pointer that is not a live block of this allocator is
//!   dropped safely (one report per kind to stderr, tagged
//!   `[fastalloc-invariant]`); under the `debug-mode` feature the same
//!   inputs abort the process.
//!
//! ## Feature flags
//!
//! | Cargo feature | C++ equivalent |
//! |----------------------|-----------------------|
//! | `debug-mode` (implies `logging`) | `FASTALLOC_DEBUG` |
//! | `logging`            | `FASTALLOC_LOGGING` |
//! | `winva-emulation` (Linux test tool) | `FASTALLOC_WINVA_EMULATION` |
//!
//! ## Module map (C++ -> Rust)
//!
//! | C++ | Rust |
//! |---------------------|--------------------|
//! | `src/fast_alloc_config.h` | `src/config.rs` |
//! | `src/os_memory.{h,cpp}`   | `src/os_memory.rs` |
//! | `src/slab.{h,cpp}`        | `src/slab.rs` |
//! | `src/page_cache_limit.h`  | `src/page_cache_limit.rs` |
//! | `src/debug_aid.{h,cpp}`   | `src/debug_aid.rs` |
//! | `src/global_heap.{h,cpp}` | `src/global_heap.rs` |
//! | `src/tls_cache.{h,cpp}`   | `src/tls_cache.rs` |
//! | `src/fast_alloc.cpp`      | `src/fast_alloc.rs` |
//! | `FAST_ALLOC_OVERRIDE_NEW`| `src/global_alloc.rs` (GlobalAlloc) |

// The port mirrors the C++ translation-unit shape: records are built
// field-by-field, loops index static arrays by class/arena number, sizes are
// page-rounded with mask arithmetic, and pointers compare by value. Those
// idioms are deliberate, so clippy's idiom suggestions for them are allowed
// wholesale (everything else is clean).
#![allow(
    clippy::missing_safety_doc,
    clippy::field_reassign_with_default,
    clippy::needless_range_loop,
    clippy::manual_range_contains,
    clippy::ptr_eq,
    clippy::manual_memcpy,
    clippy::manual_clamp,
    clippy::let_unit_value,
    clippy::if_same_then_else,
    clippy::unnecessary_cast,
    clippy::doc_lazy_continuation
)]

mod config;
mod debug_aid;
mod fast_alloc;
mod global_alloc;
mod global_heap;
mod os_memory;
mod page_cache_limit;
mod slab;
mod tls_cache;

pub use fast_alloc::{
    fast_aligned_alloc, fast_alloc_audit_pointers, fast_alloc_dump_leaks, fast_alloc_log_get_level,
    fast_alloc_log_set_level, fast_alloc_purge, fast_alloc_purge_thread_cache, fast_alloc_stats,
    fast_calloc, fast_free, fast_free_sized, fast_malloc, fast_realloc, FastAllocStats,
};
pub use global_alloc::FastAlloc;

/// Test-only hooks into FastAlloc internals (mirror of the C++
/// `tests/test_hooks.h`). Definitions live in the library
/// (`global_heap.rs` / `os_memory.rs`); they are compiled into every build
/// and cost nothing unless a test calls them.
pub mod testing {
    // OOM injection: the next `n` OS page allocations fail (simulates mmap /
    // VirtualAlloc exhaustion on the slow path only - the fast path is
    // unaffected).
    pub use crate::global_heap::fastalloc_test_get_oom_countdown as get_oom_countdown;
    pub use crate::global_heap::fastalloc_test_set_oom_countdown as set_oom_countdown;

    // Global page-span cache introspection & control.
    pub use crate::global_heap::fastalloc_test_page_cache_bytes as page_cache_bytes;
    pub use crate::global_heap::fastalloc_test_purge_page_cache as purge_page_cache;

    // Pages kept readable in front of spans already returned to the OS.
    pub use crate::global_heap::fastalloc_test_kept_page_limit as kept_page_limit;
    pub use crate::global_heap::fastalloc_test_kept_pages as kept_pages;

    // The FASTALLOC_PAGE_CACHE_MB parse (pure function of the setting's
    // text; unit-testable on every platform).
    pub use crate::page_cache_limit::page_cache_limit_bytes as page_cache_limit_bytes_for_test;
}

/// Memory-safety instrumentation (port of the public surface of
/// debug_aid.h). The violation machinery only fires under the `debug-mode`
/// feature, but the handler hook is available in every build.
pub mod instrumentation {
    #[cfg(feature = "debug-mode")]
    pub use crate::debug_aid::{registry as alloc_registry, AllocRecord};
    pub use crate::debug_aid::{set_violation_handler, Violation, ViolationHandler, ViolationInfo};
}

/// Address-plausibility predicates (the inline helpers of
/// fast_alloc_config.h, exposed for tests and diagnostics).
pub mod plausibility {
    pub use crate::config::{
        forget_heap_mapping, heap_address_ceiling, heap_address_floor, is_plausible_heap_ptr,
        is_plausible_user_ptr, is_recorded_user_ptr, note_heap_mapping,
    };
}

/// Size-class math and configuration constants (tests mirror the C++
/// test_size_classes.cpp against these).
pub mod classes {
    #[cfg(feature = "debug-mode")]
    pub use crate::config::RED_ZONE_RESERVE;
    pub use crate::config::{
        class_index_to_size, large_size_to_class, max_small_request, request_to_class,
        size_to_class_index, usable_size, CACHE_LIMITS, LARGE_CLASS_BASE, MAX_ALIGNMENT,
        MAX_SLAB_SIZE, NUM_LARGE_CLASSES, NUM_SIZE_CLASSES,
    };
}

/// Slab-level introspection for the audit tests (port of the C++
/// `tests/test_slab_helpers.h`). The library's internal block/slab headers
/// are exposed read-only: which slab a block belongs to, and blocks of one
/// class that fill whole slabs. The bookkeeping of the tests themselves
/// (Vec/HashSet/HashMap in a test binary) comes from the C-library heap,
/// which the allocator under test leaves alone.
pub mod slab_testing {
    use core::ffi::c_void;

    pub use crate::config::USER_OFFSET;
    pub use crate::slab::{FreeBlock, Slab};

    /// The header of the block that carries `user`
    /// (C++ `fastalloc_test::BlockOf`).
    pub fn block_of(user: *const c_void) -> *const FreeBlock {
        unsafe { (user as *const u8).sub(USER_OFFSET) as *const FreeBlock }
    }

    /// Mutable variant for the misuse-simulation tests that deliberately
    /// corrupt a header.
    pub fn block_of_mut(user: *mut c_void) -> *mut FreeBlock {
        block_of(user) as *mut FreeBlock
    }
}
